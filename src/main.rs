//! TrayTidy: hide chosen apps' icons from the Windows 10 notification area.
//!
//! We read explorer's tray toolbar (TB_GETBUTTON) to find which program owns each icon,
//! then ask explorer through its normal icon API (Shell_NotifyIcon, NIM_MODIFY + NIS_HIDDEN)
//! to hide the ones the user picked. Explorer then re-lays the tray out, so no gap is left.
//! Hidden icons stay hidden while the program runs; "Exit" puts them back. The choice is saved in %APPDATA%\TrayTidy\hidden.txt.
#![windows_subsystem = "windows"]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

mod presets;
mod reliability;
use presets::{Mode, Presets, Rules};
use reliability::{restore_and_forget, save_before_apply};

const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW_ICON: u32 = WM_APP + 3; // sent by a second launch of the exe
const ID_AUTOSTART: usize = 1;
const ID_EXIT: usize = 2;
const ID_HIDE_SELF: usize = 3;
const ID_NEW_BLACKLIST: usize = 4;
const ID_NEW_WHITELIST: usize = 5;
const ID_DEFAULT_PRESET: usize = 6;
const ID_ICON_BASE: usize = 100;
const ID_PRESET_BASE: usize = 0x8000;
const TIMER_ID: usize = 1;
const SCAN_EVERY_MS: u32 = 2000;
const ICON_SIZE: i32 = 32;
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_NAME: &str = "TrayTidy";

const TB_HIDEBUTTON: u32 = 0x0404;
const TB_GETBUTTON: u32 = 0x0417;
const TB_BUTTONCOUNT: u32 = 0x0418;
const TB_GETBUTTONTEXTW: u32 = 0x044B;
const TBSTATE_HIDDEN: u8 = 0x08;
const TRAYDATA_GUID_OFFSET: u64 = 1092; // measured on Windows 10 22H2

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static OWN_ICON_SHOWN: AtomicBool = AtomicBool::new(true);
static OWN_ICON_ADDED: AtomicBool = AtomicBool::new(false);
static CUR_ICON: AtomicIsize = AtomicIsize::new(0);
static HIDDEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new(); // exe names the user wants hidden
static PRESETS: OnceLock<Mutex<Presets>> = OnceLock::new();
#[derive(Clone, Copy)]
struct HiddenIcon {
    owner: isize,
    uid: u32,
    via_toolbar: bool,
}
static HIDDEN_BY_US: OnceLock<Mutex<HashMap<(isize, i32), HiddenIcon>>> = OnceLock::new();
static MENU_KEYS: OnceLock<Mutex<Vec<String>>> = OnceLock::new(); // exe name per menu item

fn hidden() -> &'static Mutex<HashSet<String>> {
    HIDDEN.get_or_init(|| Mutex::new(HashSet::new()))
}
fn hidden_by_us() -> &'static Mutex<HashMap<(isize, i32), HiddenIcon>> {
    HIDDEN_BY_US.get_or_init(|| Mutex::new(HashMap::new()))
}
fn menu_keys() -> &'static Mutex<Vec<String>> {
    MENU_KEYS.get_or_init(|| Mutex::new(Vec::new()))
}

fn preset_path() -> Option<std::path::PathBuf> {
    Some(config_path()?.with_file_name("presets.json"))
}

fn presets() -> &'static Mutex<Presets> {
    PRESETS.get_or_init(|| Mutex::new(Presets::default()))
}

fn current_rules() -> Rules {
    presets().lock().unwrap().active_rules().cloned().unwrap_or_else(|| Rules {
        mode: Mode::Blacklist,
        keys: hidden().lock().unwrap().clone(),
    })
}

fn update_presets(change: impl FnOnce(&mut Presets)) -> bool {
    let Some(path) = preset_path() else { return false };
    let mut current = presets().lock().unwrap();
    let mut updated = current.clone();
    change(&mut updated);
    if updated.save(&path).is_err() {
        return false;
    }
    *current = updated;
    true
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

// ---------------------------------------------------------------- saved list

fn config_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    Some(std::path::PathBuf::from(base).join("TrayTidy").join("hidden.txt"))
}

fn load_config() {
    if let Some(text) = config_path().and_then(|p| std::fs::read_to_string(p).ok()) {
        let mut set = hidden().lock().unwrap();
        for line in text.lines() {
            let name = line.trim().trim_start_matches('\u{feff}').to_lowercase();
            if !name.is_empty() {
                set.insert(name);
            }
        }
    }
}

fn save_config(keys: &HashSet<String>) -> std::io::Result<()> {
    let path = config_path().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "APPDATA is not available")
    })?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut names: Vec<&str> = keys.iter().map(String::as_str).collect();
    names.sort_unstable();
    // Write beside the old file, then replace it. A failed write or replace
    // leaves the old choices intact and must not change the running rules.
    let pending = path.with_extension("tmp");
    let result = std::fs::write(&pending, names.join("\n"))
        .and_then(|()| std::fs::rename(&pending, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(&pending);
    }
    result
}

/// A marker file remembers that our own icon was hidden, so it stays hidden after a restart.
fn own_icon_flag() -> Option<std::path::PathBuf> {
    Some(config_path()?.with_file_name("own_icon_hidden"))
}

fn set_own_icon_hidden(hidden: bool) {
    let Some(path) = own_icon_flag() else { return };
    if hidden {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, "");
    } else {
        let _ = std::fs::remove_file(path);
    }
}

fn own_icon_hidden() -> bool {
    own_icon_flag().map(|p| p.exists()).unwrap_or(false)
}

// ---------------------------------------------------------------- explorer tray toolbar

struct TrayButton {
    toolbar: HWND,
    id: i32,
    hidden: bool,
    exe: String,
    uid: u32,
    owner: HWND,
    guid: Option<GUID>, // icons registered with NIF_GUID must be addressed by it
    label: String,
}

impl TrayButton {
    /// Key of this icon alone, used when a program has several icons (e.g. Steam).
    fn key_one(&self) -> String {
        format!("{}|{}", self.exe, self.uid)
    }
}

fn send(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> Option<isize> {
    let mut out: usize = 0;
    let r = unsafe { SendMessageTimeoutW(hwnd, msg, wp, lp, SMTO_ABORTIFHUNG, 1000, &mut out) };
    if r == 0 {
        None
    } else {
        Some(out as isize)
    }
}

fn tray_toolbars() -> Vec<HWND> {
    let mut out = Vec::new();
    unsafe {
        let tray = FindWindowW(wide("Shell_TrayWnd").as_ptr(), null());
        if !tray.is_null() {
            let notify = FindWindowExW(tray, null_mut(), wide("TrayNotifyWnd").as_ptr(), null());
            if !notify.is_null() {
                let pager = FindWindowExW(notify, null_mut(), wide("SysPager").as_ptr(), null());
                if !pager.is_null() {
                    let mut prev: HWND = null_mut();
                    loop {
                        let tb = FindWindowExW(pager, prev, wide("ToolbarWindow32").as_ptr(), null());
                        if tb.is_null() {
                            break;
                        }
                        out.push(tb);
                        prev = tb;
                    }
                }
            }
        }
        // icons that are moved into the "^" flyout live in another window
        let overflow = FindWindowW(wide("NotifyIconOverflowWindow").as_ptr(), null());
        if !overflow.is_null() {
            let tb = FindWindowExW(overflow, null_mut(), wide("ToolbarWindow32").as_ptr(), null());
            if !tb.is_null() {
                out.push(tb);
            }
        }
    }
    out
}

fn exe_of_window(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit('\\').next().map(|s| s.to_lowercase())
    }
}

fn own_exe() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.file_name()?.to_string_lossy().to_lowercase())
}

fn read_remote(proc: HANDLE, addr: *const c_void, out: &mut [u8]) -> bool {
    unsafe { ReadProcessMemory(proc, addr, out.as_mut_ptr() as *mut c_void, out.len(), null_mut()) != 0 }
}

/// All buttons of explorer's tray toolbars, with the owning program of each.
fn scan() -> Vec<TrayButton> {
    let mut result = Vec::new();
    for tb in tray_toolbars() {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(tb, &mut pid);
            let proc = OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE, 0, pid);
            if proc.is_null() {
                continue;
            }
            let buf = VirtualAllocEx(proc, null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            if buf.is_null() {
                CloseHandle(proc);
                continue;
            }
            let count = send(tb, TB_BUTTONCOUNT, 0, 0).unwrap_or(0).max(0) as usize;
            for i in 0..count {
                if send(tb, TB_GETBUTTON, i, buf as isize).unwrap_or(0) == 0 {
                    continue;
                }
                // x64 TBBUTTON: iBitmap i32, idCommand i32, fsState u8, fsStyle u8, pad[6], dwData u64, iString i64
                let mut b = [0u8; 32];
                if !read_remote(proc, buf, &mut b) {
                    continue;
                }
                let id = i32::from_le_bytes(b[4..8].try_into().unwrap());
                let state = b[8];
                let data = u64::from_le_bytes(b[16..24].try_into().unwrap());
                if data == 0 {
                    continue;
                }
                // explorer's TRAYDATA starts with the HWND that owns the icon
                let mut t = [0u8; 12];
                if !read_remote(proc, data as *const c_void, &mut t) {
                    continue;
                }
                let owner = u64::from_le_bytes(t[0..8].try_into().unwrap()) as usize as HWND;
                let uid = u32::from_le_bytes(t[8..12].try_into().unwrap());
                // explorer keeps the icon's GUID (NIF_GUID) at a fixed offset of its record; all zeros = none
                let mut g = [0u8; 16];
                let guid = if read_remote(proc, (data + TRAYDATA_GUID_OFFSET) as *const c_void, &mut g) && g != [0u8; 16] {
                    Some(std::ptr::read_unaligned(g.as_ptr() as *const GUID))
                } else {
                    None
                };
                // programs running as SYSTEM (NVIDIA) cannot be opened, so fall back to the path explorer stored
                let exe = match exe_of_window(owner) {
                    Some(e) => e,
                    None => {
                        let mut p = [0u8; 520];
                        if !read_remote(proc, (data + 48) as *const c_void, &mut p) {
                            continue;
                        }
                        let w: Vec<u16> = p.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
                        match String::from_utf16_lossy(&w).rsplit('\\').next() {
                            Some(name) if name.to_lowercase().ends_with(".exe") => name.to_lowercase(),
                            _ => continue,
                        }
                    }
                };
                if exe == "explorer.exe" || own_exe().as_deref() == Some(exe.as_str()) {
                    continue; // system icons (volume, network, clock, input indicator) and ourselves
                }
                let mut label = String::new();
                if let Some(n) = send(tb, TB_GETBUTTONTEXTW, id as usize, buf as isize) {
                    let n = (n.max(0) as usize).min(120);
                    if n > 0 {
                        let mut raw = vec![0u8; n * 2];
                        if read_remote(proc, buf, &mut raw) {
                            let w: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                            label = String::from_utf16_lossy(&w).replace(['\r', '\n'], " ");
                        }
                    }
                }
                result.push(TrayButton { toolbar: tb, id, hidden: state & TBSTATE_HIDDEN != 0, exe, uid, owner, guid, label });
            }
            VirtualFreeEx(proc, buf, 0, MEM_RELEASE);
            CloseHandle(proc);
        }
    }
    result
}

/// Asks explorer (through its normal icon API) to hide or show someone else's icon: NIM_MODIFY + NIS_HIDDEN.
fn set_state_hidden(b: &TrayButton, hide: bool) -> bool {
    let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = b.owner;
    nid.uID = b.uid;
    nid.uFlags = NIF_STATE;
    if let Some(g) = b.guid {
        nid.uFlags |= NIF_GUID;
        nid.guidItem = g;
    }
    nid.dwState = if hide { NIS_HIDDEN } else { 0 };
    nid.dwStateMask = NIS_HIDDEN;
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) != 0 }
}

/// Fallback for icons explorer refuses to hide through its icon API (some system and elevated programs):
/// the toolbar button is hidden directly. That works, but explorer keeps the empty slot.
fn set_button_hidden(b: &TrayButton, hide: bool) -> bool {
    send(b.toolbar, TB_HIDEBUTTON, b.id as usize, hide as isize).is_some_and(|result| result != 0)
}

/// Hides icons of programs in `wanted`, and shows again the ones we hid earlier that are no longer wanted.
fn apply(rules: &Rules) {
    let mut ours = hidden_by_us().lock().unwrap();
    // Known closed windows no longer own a tray button. A failed scan of a
    // still-live toolbar is not evidence that its hidden icons disappeared.
    ours.retain(|key, icon| unsafe { IsWindow(key.0 as HWND) != 0 && IsWindow(icon.owner as HWND) != 0 });
    for b in scan() {
        let key = (b.toolbar as isize, b.id);
        if ours.get(&key).is_some_and(|icon| icon.owner != b.owner as isize || icon.uid != b.uid) {
            // Explorer reused a button ID; do not restore an unrelated icon.
            ours.remove(&key);
        }
        if rules.hides(&b.exe, &b.key_one()) {
            if !b.hidden {
                let via_toolbar = !set_state_hidden(&b, true);
                if !via_toolbar || set_button_hidden(&b, true) {
                    ours.insert(key, HiddenIcon { owner: b.owner as isize, uid: b.uid, via_toolbar });
                }
            }
        } else {
            restore_and_forget(&mut ours, &key, b.hidden, |icon| {
                if icon.via_toolbar {
                    set_button_hidden(&b, false)
                } else {
                    set_state_hidden(&b, false)
                }
            });
        }
    }
}

// ---------------------------------------------------------------- our own tray icon

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn make_icon(text: &str, bg: u32, fg: u32) -> HICON {
    unsafe {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, ICON_SIZE, ICON_SIZE);
        let old_bmp = SelectObject(dc, bmp);
        let brush = CreateSolidBrush(bg);
        let rc = RECT { left: 0, top: 0, right: ICON_SIZE, bottom: ICON_SIZE };
        FillRect(dc, &rc, brush);
        let face = wide("Segoe UI");
        let font = CreateFontW(-26, 0, 0, 0, FW_BOLD as i32, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, ANTIALIASED_QUALITY as u32, 0, face.as_ptr());
        let old_font = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, fg);
        let mut trc = rc;
        let t = wide(text);
        DrawTextW(dc, t.as_ptr(), -1, &mut trc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        SelectObject(dc, old_font);
        SelectObject(dc, old_bmp);
        let mask_bits = [0u8; (ICON_SIZE as usize / 8) * ICON_SIZE as usize];
        let mask = CreateBitmap(ICON_SIZE, ICON_SIZE, 1, 1, mask_bits.as_ptr() as *const _);
        let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: bmp };
        let icon = CreateIconIndirect(&info);
        DeleteObject(font);
        DeleteObject(brush);
        DeleteObject(mask);
        DeleteObject(bmp);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
        icon
    }
}

fn tray_data(hwnd: HWND, flags: u32) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = flags;
    nid.uCallbackMessage = WM_TRAY;
    nid
}

fn update_own_icon(hwnd: HWND, add: bool) {
    if !OWN_ICON_SHOWN.load(Relaxed) {
        return;
    }
    let icon = make_icon("T", rgb(60, 64, 80), rgb(255, 255, 255));
    let mut nid = tray_data(hwnd, NIF_ICON | NIF_MESSAGE | NIF_TIP);
    nid.hIcon = icon;
    let tip: Vec<u16> = "TrayTidy\nClick to choose icons".encode_utf16().collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    unsafe {
        let added = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid) != 0;
        OWN_ICON_ADDED.store(added, Relaxed);
        let old = CUR_ICON.swap(icon as isize, Relaxed);
        if old != 0 {
            DestroyIcon(old as HICON);
        }
    }
}

// ---------------------------------------------------------------- autostart

fn legacy_autostart_registered() -> bool {
    unsafe {
        let mut hk: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), 0, KEY_READ, &mut hk) != 0 {
            return false;
        }
        let found = RegQueryValueExW(hk, wide(RUN_NAME).as_ptr(), null(), null_mut(), null_mut(), null_mut()) == 0;
        RegCloseKey(hk);
        found
    }
}

fn legacy_autostart_enabled() -> bool {
    if !legacy_autostart_registered() {
        return false;
    }
    let path = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
    let mut state = [0u8; 12];
    let mut size = state.len() as u32;
    unsafe {
        let result = RegGetValueW(HKEY_CURRENT_USER, path.as_ptr(), wide(RUN_NAME).as_ptr(),
            RRF_RT_REG_BINARY, null_mut(), state.as_mut_ptr().cast(), &mut size);
        result != ERROR_SUCCESS || size == 0 || state[0] & 1 == 0
    }
}

fn remove_legacy_autostart() -> bool {
    unsafe {
        let mut key = null_mut();
        let result = RegOpenKeyExW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), 0, KEY_SET_VALUE, &mut key);
        if result != ERROR_SUCCESS {
            return result == ERROR_FILE_NOT_FOUND;
        }
        let result = RegDeleteValueW(key, wide(RUN_NAME).as_ptr());
        RegCloseKey(key);
        result == ERROR_SUCCESS || result == ERROR_FILE_NOT_FOUND
    }
}

fn powershell(script: &str) -> Option<Command> {
    let powershell = std::path::PathBuf::from(std::env::var_os("SystemRoot")?)
        .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let mut command = Command::new(powershell);
    command.args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW);
    Some(command)
}

fn autostart_task(action: &str) -> Option<i32> {
    powershell(include_str!("autostart.ps1"))?
        .env("TRAYTIDY_AUTOSTART_ACTION", action)
        .env("TRAYTIDY_AUTOSTART_EXE", std::env::current_exe().ok()?)
        .status()
        .ok()?
        .code()
}

fn autostart_enabled() -> bool {
    legacy_autostart_enabled() || autostart_task("status") == Some(0)
}

fn set_autostart(on: bool) -> bool {
    let changed = if on {
        autostart_task("enable") == Some(0)
    } else {
        matches!(autostart_task("disable"), Some(0 | 2))
    };
    changed && remove_legacy_autostart()
}

// ---------------------------------------------------------------- menu and window

fn menu_label_text(exe: &str, tip: &str) -> String {
    let tip: String = tip.chars().take(40).collect();
    if tip.trim().is_empty() { exe.to_string() } else { format!("{exe}  -  {tip}") }
}

fn ask_preset_name() -> Option<String> {
    let output = powershell(
        "Add-Type -AssemblyName Microsoft.VisualBasic
        $name = [Microsoft.VisualBasic.Interaction]::InputBox('Name', 'New TrayTidy template')
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        [Console]::Write($name)",
    )?.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8(output.stdout).ok()?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

fn show_error(hwnd: HWND, message: &str) {
    unsafe {
        MessageBoxW(hwnd, wide(message).as_ptr(), wide("TrayTidy").as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn show_menu(hwnd: HWND) {
    // List programs and offer individual controls for apps with multiple icons.
    let buttons = scan();
    let rules = current_rules();
    let mut entries: Vec<(String, String)> = Vec::new(); // (saved key, label)
    for b in &buttons {
        let siblings = buttons.iter().filter(|o| o.exe == b.exe).count();
        if !entries.iter().any(|(key, _)| key == &b.exe) {
            let label = if siblings > 1 {
                format!("{} (all icons)", b.exe)
            } else {
                menu_label_text(&b.exe, &b.label)
            };
            entries.push((b.exe.clone(), label));
        }
        let icon_key = b.key_one();
        if (siblings > 1 || rules.keys.contains(&icon_key))
            && !entries.iter().any(|(key, _)| key == &icon_key)
        {
            entries.push((icon_key, menu_label_text(&b.exe, &b.label)));
        }
    }
    {
        // saved names that are not in the tray right now stay listed so they can be unchecked
        for name in &rules.keys {
            if !entries.iter().any(|(k, _)| k == name) {
                entries.push((name.clone(), name.clone()));
            }
        }
    }
    entries.sort();

    unsafe {
        let sub = CreatePopupMenu();
        let mut keys = menu_keys().lock().unwrap();
        keys.clear();
        for (i, (key, label)) in entries.iter().enumerate() {
            let flags = MF_STRING | if rules.keys.contains(key) { MF_CHECKED } else { 0 };
            AppendMenuW(sub, flags, ID_ICON_BASE + i, wide(&label.replace('&', "&&")).as_ptr());
            keys.push(key.clone());
        }
        if entries.is_empty() {
            AppendMenuW(sub, MF_STRING | MF_GRAYED, 0, wide("(no icons found)").as_ptr());
        }
        drop(keys);

        let templates = CreatePopupMenu();
        {
            let presets = presets().lock().unwrap();
            let checked = if presets.active_rules().is_none() { MF_CHECKED } else { 0 };
            AppendMenuW(templates, MF_STRING | checked, ID_DEFAULT_PRESET, wide("Default list").as_ptr());
            for (i, name) in presets.named.keys().enumerate() {
                let checked = if presets.active.as_ref() == Some(name) { MF_CHECKED } else { 0 };
                AppendMenuW(templates, MF_STRING | checked, ID_PRESET_BASE + i, wide(&name.replace('&', "&&")).as_ptr());
            }
        }
        AppendMenuW(templates, MF_SEPARATOR, 0, null());
        AppendMenuW(templates, MF_STRING, ID_NEW_BLACKLIST, wide("New blacklist...").as_ptr());
        AppendMenuW(templates, MF_STRING, ID_NEW_WHITELIST, wide("New whitelist...").as_ptr());

        let menu = CreatePopupMenu();
        let rule_label = match rules.mode {
            Mode::Blacklist => "Hide selected icons",
            Mode::Whitelist => "Keep selected icons",
        };
        AppendMenuW(menu, MF_POPUP, sub as usize, wide(rule_label).as_ptr());
        AppendMenuW(menu, MF_POPUP, templates as usize, wide("Templates").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let auto_flags = MF_STRING | if autostart_enabled() { MF_CHECKED } else { 0 };
        AppendMenuW(menu, auto_flags, ID_AUTOSTART, wide("Start with Windows").as_ptr());
        AppendMenuW(menu, MF_STRING, ID_HIDE_SELF, wide("Hide this icon (run the exe again to bring it back)").as_ptr());
        AppendMenuW(menu, MF_STRING, ID_EXIT, wide("Exit").as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu); // also destroys the submenu
    }
}

fn toggle_key(keys: &mut HashSet<String>, key: &str) {
    if !keys.remove(key) {
        keys.insert(key.to_string());
    }
}

fn toggle_exe(hwnd: HWND, key: &str) {
    let active = presets().lock().unwrap().active.clone();
    if let Some(name) = active {
        if !update_presets(|presets| {
            if let Some(rules) = presets.named.get_mut(&name) {
                toggle_key(&mut rules.keys, key);
            }
        }) {
            show_error(hwnd, "Could not save the template.");
        }
    } else {
        let saved = {
            let mut set = hidden().lock().unwrap();
            save_before_apply(&mut *set, |keys| toggle_key(keys, key), save_config)
        };
        if saved.is_err() {
            show_error(hwnd, "Could not save the default list. No changes were applied.");
            return;
        }
    }
    apply(&current_rules());
}

fn create_preset(hwnd: HWND, mode: Mode) {
    let Some(name) = ask_preset_name() else { return };
    let duplicate = presets().lock().unwrap().named.keys().any(|existing| {
        existing.to_lowercase() == name.to_lowercase()
    });
    if duplicate || name.chars().count() > 80 || name.chars().any(char::is_control) {
        show_error(hwnd, "Use a unique template name of up to 80 characters.");
        return;
    }
    if update_presets(|presets| {
        presets.named.insert(name.clone(), Rules { mode, keys: HashSet::new() });
        presets.active = Some(name);
    }) {
        apply(&current_rules());
    } else {
        show_error(hwnd, "Could not save the template.");
    }
}

fn select_preset(hwnd: HWND, name: Option<String>) {
    if update_presets(|presets| presets.active = name) {
        apply(&current_rules());
    } else {
        show_error(hwnd, "Could not save the active template.");
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            if !OWN_ICON_ADDED.load(Relaxed) {
                update_own_icon(hwnd, true);
            }
            apply(&current_rules());
            0
        }
        WM_TRAY => {
            let ev = lp as u32 & 0xFFFF;
            if ev == WM_LBUTTONUP || ev == WM_RBUTTONUP {
                show_menu(hwnd);
                update_own_icon(hwnd, false);
            }
            0
        }
        WM_COMMAND => {
            let id = wp & 0xFFFF;
            if id == ID_AUTOSTART {
                if !set_autostart(!autostart_enabled()) {
                    show_error(hwnd, "Could not change Start with Windows.");
                }
            } else if id == ID_HIDE_SELF {
                let nid = tray_data(hwnd, 0);
                Shell_NotifyIconW(NIM_DELETE, &nid);
                OWN_ICON_SHOWN.store(false, Relaxed);
                OWN_ICON_ADDED.store(false, Relaxed);
                set_own_icon_hidden(true);
            } else if id == ID_EXIT {
                apply(&Rules::default()); // give every icon back before leaving
                let restoration_pending = !hidden_by_us().lock().unwrap().is_empty();
                if restoration_pending {
                    show_error(hwnd, "Windows has not restored every icon. TrayTidy is still running. Try Exit again.");
                    return 0;
                }
                let nid = tray_data(hwnd, 0);
                Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
            } else if id == ID_NEW_BLACKLIST {
                create_preset(hwnd, Mode::Blacklist);
            } else if id == ID_NEW_WHITELIST {
                create_preset(hwnd, Mode::Whitelist);
            } else if id == ID_DEFAULT_PRESET {
                select_preset(hwnd, None);
            } else if id >= ID_PRESET_BASE {
                let name = presets().lock().unwrap().named.keys().nth(id - ID_PRESET_BASE).cloned();
                if let Some(name) = name {
                    select_preset(hwnd, Some(name));
                }
            } else if id >= ID_ICON_BASE {
                let exe = menu_keys().lock().unwrap().get(id - ID_ICON_BASE).cloned();
                if let Some(exe) = exe {
                    toggle_exe(hwnd, &exe);
                }
            }
            0
        }
        WM_SHOW_ICON => {
            if !OWN_ICON_SHOWN.swap(true, Relaxed) {
                set_own_icon_hidden(false);
                update_own_icon(hwnd, true);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Relaxed) => {
            hidden_by_us().lock().unwrap().clear(); // explorer restarted: buttons are new
            OWN_ICON_ADDED.store(false, Relaxed);
            update_own_icon(hwnd, true);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// `tray-tidy.exe --list` writes what it sees in the tray to %TEMP%\traytidy_list.txt and exits.
fn dump_list() {
    let mut text = String::new();
    for b in scan() {
        text.push_str(&format!("{}\tuid={}\tid={}\thidden={}\t{}\n", b.exe, b.uid, b.id, b.hidden, b.label));
    }
    if let Some(dir) = std::env::var_os("TEMP") {
        let _ = std::fs::write(std::path::PathBuf::from(dir).join("traytidy_list.txt"), text);
    }
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.iter().any(|a| a == "--list") {
        dump_list();
        return;
    }
    let from_autostart = args.iter().any(|a| a == "--autostart");
    unsafe {
        let mutex = CreateMutexW(null(), 0, wide("Local\\TrayTidy").as_ptr());
        if mutex.is_null() {
            return;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // already running: a second launch just brings the tray icon back
            let running = FindWindowW(wide("TrayTidyWindow").as_ptr(), null());
            if !from_autostart && !running.is_null() {
                PostMessageW(running, WM_SHOW_ICON, 0, 0);
            }
            return;
        }
        load_config();
        if let Some(path) = preset_path() {
            if let Ok(saved) = Presets::load(&path) {
                *presets().lock().unwrap() = saved;
            }
        }
        OWN_ICON_SHOWN.store(!own_icon_hidden(), Relaxed);

        let class = wide("TrayTidyWindow");
        let hinst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, null_mut(), null_mut(), hinst, null());
        if hwnd.is_null() {
            return;
        }
        MAIN_HWND.store(hwnd as isize, Relaxed);
        TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Relaxed);

        update_own_icon(hwnd, true);
        apply(&current_rules());
        SetTimer(hwnd, TIMER_ID, SCAN_EVERY_MS, None);
        if !from_autostart && legacy_autostart_enabled() {
            set_autostart(true);
        }

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
