# TrayTidy

Hides chosen apps' icons from the Windows 10 notification area (the small icons next to the clock).

Windows has no API for this, so TrayTidy talks to explorer's tray toolbar directly and hides the buttons you pick.
Hidden icons stay hidden while TrayTidy runs. Exit brings them all back.

## Use

Run `tray-tidy.exe`. Click its icon (the dark "T"):

- **Hide tray icons**: tick the programs to hide, untick to show again. If a program has several icons (Steam), each one is listed separately.
- **Start with Windows**
- **Exit**

The choice is saved in `%APPDATA%\TrayTidy\hidden.txt`, one program per line. A program with several icons can be written as `name.exe|id` to hide only one of them.

`tray-tidy.exe --list` writes the icons it sees to `%TEMP%\traytidy_list.txt`.

## Build

```powershell
cargo build --release
```

## Limits

- It relies on how Windows 10 builds the tray, so a big Windows update can break it.
- Icons of Windows itself (volume, network, clock, input language) are not touched.
- Process Lasso's tray menu is not reachable while its icon is hidden.
