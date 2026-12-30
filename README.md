# monohub

Unified minimalist **Neutral Studio** launcher, 1-click SHA-256 auto-updater, Dark/Light theme sync, and single-tray consolidator for the **mono** Windows 11 Rust utility suite.

[![Download](https://img.shields.io/badge/Download-monohub_.exe-EDEDED?style=flat-square&labelColor=121212)](https://github.com/panicattack123123/monohub/releases/latest)
[![Website](https://img.shields.io/badge/Website-mono_suite-191919?style=flat-square&labelColor=121212)](https://panicattack123123.github.io/mono/)
[![Platform](https://img.shields.io/badge/Platform-Windows_11-191919?style=flat-square&labelColor=121212)](https://panicattack123123.github.io/mono/)
[![License](https://img.shields.io/badge/License-MIT-191919?style=flat-square&labelColor=121212)](LICENSE)

<img src="assets/screenshot.png" alt="monohub Neutral Studio popover" width="368" />

## Download

Grab the portable single-file `.exe` (~4.0 MB, no installer) from [Releases](https://github.com/panicattack123123/monohub/releases/latest) — `monohub` installs, launches, and updates all 8 `mono` utilities in 1 click and updates itself inside the app (see [UPDATING.md](UPDATING.md)).

## Features

- **1-Click Install & Update**: Fetches the latest releases for all 8 `mono` utilities (`monobar`, `monomix`, `monotrack`, `monoled`, `monovpn`, `monocap`, `monopress`, `monodrop`) directly from GitHub Releases over native Win32 `WinINet` with live download progress bars, SHA-256 & PE binary validation, and safe stop-swap-restart updates.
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
