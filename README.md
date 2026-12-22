# monohub

Unified minimalist Monochrome Glass launcher, updater, and suite manager for the **mono** Windows 11 utility suite.

![monohub screenshot](assets/screenshot.png)

## Features

- **1-Click Install & Update**: Fetches the latest releases for all 7 `mono` utilities (`monobar`, `monomix`, `monotrack`, `monoled`, `monovpn`, `monocap`, `monopress`) directly from GitHub Releases over native Win32 `WinINet` with live download progress bars, PE binary validation, and safe stop-swap-restart updates.
- **Live Suite Status & RAM Monitor**: Real-time Win32 process scanner showing running status, live memory usage (`MB`), and auto-discovered binaries (managed folder, active processes, `HKCU\...\Run` entries, or sibling directory).
- **Batch Controls**: `Install All`, `Update All`, `Launch All (tray)`, and `Stop All` right from one clean monochrome window or the system tray.
- **Unified Autostart & Hotkey Cheat-Sheet**: Toggle Windows startup (`HKCU\...\Run`) per utility and view all global `mono` hotkeys in one place.
- **Native Rust UX**: Frameless Windows 11 DWM rounded dark chrome (`mono-core`), bilingual English/Russian UI, silent self-update checker, single-instance guard, and `--minimized` tray startup.

## Build from Source

Requires Rust (`x86_64-pc-windows-gnu` recommended so `windres` embeds `monohub.ico` and `VERSIONINFO` via `build.rs`).

```powershell
cargo build --release
```

The compiled single-file binary will be at `target/release/monohub.exe`.

## Data Storage & Privacy

100% local with zero telemetry. Configuration is stored at `%LOCALAPPDATA%\monohub\config.json` and managed utilities default to `%LOCALAPPDATA%\mono\bin`.

## License

MIT
