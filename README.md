# TrayTidy

Hides chosen apps' icons from the Windows 10 notification area (the small icons next to the clock).

TrayTidy finds which program owns each tray icon and asks explorer, through the normal icon API, to hide the ones you pick.
Explorer then re-lays the tray out, so there is no empty gap and no need for the "^" overflow arrow.
Hidden icons stay hidden while TrayTidy runs. Exit brings them all back.

## Download

Get `tray-tidy.exe` from [Releases](../../releases/latest). One small file, no installer, no runtime needed.

## Use

Run `tray-tidy.exe`. Click its icon (the dark "T"):

- **Hide selected icons**: tick the programs to hide. If a program has several icons (Steam), you can select the whole program or individual icons.
- **Templates**: choose **New blacklist** to hide selected icons, or **New whitelist** to keep only selected icons. Name the template, then edit its selection in the tray menu. **Default list** switches back to your original choices. TrayTidy remembers the active template at sign-in.
- **Start with Windows**: runs TrayTidy at sign-in and reapplies your saved choices as icons appear. On upgrade, an enabled startup entry is moved to a per-user Windows Task Scheduler task.
- **Hide this icon**: removes TrayTidy's own icon. It keeps running and keeps your icons hidden. Run `tray-tidy.exe` again to bring its icon back.
- **Exit**

The default list is saved in `%APPDATA%\TrayTidy\hidden.txt`, one program per line. A program with several icons can be written as `name.exe|id` to hide only one of them. Named templates and the active template are saved in `presets.json` in the same directory.

`tray-tidy.exe --list` writes the icons it sees to `%TEMP%\traytidy_list.txt`.

## Build

```powershell
cargo build --release
```

## Limits

- It reads explorer's internal tray data, so a big Windows update can break it.
- A program that re-adds its icon (for example after explorer restarts) is hidden again within a couple of seconds.
- Icons of Windows itself (volume, network, clock, input language) are not touched.
- Process Lasso's tray menu is not reachable while its icon is hidden.
