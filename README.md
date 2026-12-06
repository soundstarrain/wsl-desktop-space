# WSL Desktop Space (`wsldesk`)

English | [简体中文](README.zh-CN.md)

**WSL Desktop Space** is a lightweight Windows 11 system-tray application that creates and dedicates a native Windows virtual desktop to a full WSL 2 Linux desktop environment (KDE Plasma on Wayland over WSLg).

Swipe with four fingers on your touchpad or press `Ctrl+Win+Left/Right` to switch seamlessly between Windows and Linux — getting a near dual-boot desktop experience without rebooting.

## Highlights

- **Native Windows Virtual Desktop Switching** — Works directly with Windows 11 four-finger touchpad gestures, `Ctrl+Win+Left/Right`, and Task View (`Win+Tab`).
- **True Lazy Loading & Low Footprint** — Runs as a pure native Win32 tray host with zero idle CPU usage, ~5–6 MB private working set, and zero WSL startup until you actually switch into the Linux desktop.
- **Full-Screen Borderless KDE Plasma** — Runs a nested KWin Wayland compositor inside WSLg with 1:1 physical pixels, HiDPI fractional scaling (`kscreen`), hardware D3D12 OpenGL/EGL acceleration, PulseAudio sound, and Fcitx 5 input method support.
- **Native Windows & Linux Keyboard Harmony** — Routes `Alt+Tab` and `Win` (`Super`) to KDE Plasma when active while preserving Windows shortcuts (`Win+Tab`, `Win+Shift+S`, `Win+L`, `Ctrl+Win+Left/Right`), unconditional **`Win+D`** to jump straight back to your Windows desktop from any state, and **`Ctrl+Alt+Shift+Esc`** emergency escape.
- **Bidirectional Text & Image Clipboard** — Native Win32 clipboard bridge synced directly to Plasma's Wayland clipboard (`ext_data_control_manager_v1`), supporting UTF-8 text and lossless image round-trips (including Windows 32-bit zero-alpha screenshots) while skipping password-manager entries.
- **Smart Desktop Exclusivity** — Keeps your Linux virtual desktop clean by quietly returning stray Windows popups to your previous Windows desktop, while letting pinned windows and whitelisted overlays (such as Snipping Tool or PowerToys) appear on top.
- **Self-Healing Lifecycle** — Gracefully recovers from Explorer restarts, sleep/resume, KWin crashes, and unexpected host exits without leaving orphaned virtual desktops or background Linux processes.

## Requirements

- **OS**: Windows 11 22H2 / 23H2 (`10.0.22621` / `10.0.22631`; tested on `10.0.22631.6199`)
- **WSL**: WSL 2 with WSLg enabled (`wsl --update`)
- **Linux Distro**: Ubuntu 24.04 / 26.04 with `systemd=true`, a non-root desktop user with `linger` enabled, and KDE Plasma (`kwin-wayland`, `plasma-workspace`, `kscreen`, `xwayland`, `dbus-user-session`)
- **Build Toolchain** (when building from source): Rust `1.99+` (`x86_64-pc-windows-msvc`)

## Quick Start

### 1. Build `wsldesk.exe`

```powershell
cargo build -p wsldesk-host --bin wsldesk --release
```

Verify your Windows environment:

```powershell
.\target\release\wsldesk.exe --detect-env | Out-Host
```

### 2. Prepare Your Ubuntu WSL Distribution

Run the interactive setup wizard (every system change asks for explicit `[y/N]` confirmation):

```powershell
.\target\release\wsldesk.exe --wizard
```

Or preview the plan without making changes:

```powershell
wsl.exe -d Ubuntu-26.04 --exec bash linux/setup/setup_plasma_ubuntu.sh --dry-run
```

> If your WSL distribution logs in as `root` by default, the wizard helps you select or create a non-root desktop user (for example `wsldesk`) and enable `systemd` lingering without breaking your existing root workflow.

### 3. Configure (Optional)

Generate a starter configuration file at `%APPDATA%\wsl-desktop-space\config.toml`:

```powershell
$dir = Join-Path $env:APPDATA 'wsl-desktop-space'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
.\target\release\wsldesk.exe --print-default-config | Set-Content -Encoding UTF8 (Join-Path $dir 'config.toml')
```

If your distro's default user is `root`, point `[wsl]` to your non-root desktop user:

```toml
[wsl]
distro = "Ubuntu-26.04"
user = "wsldesk"
profile = "plasma_wayland"
```

### 4. Launch

```powershell
.\target\release\wsldesk.exe
```

`wsldesk.exe` starts quietly in the system tray and creates a dedicated **Linux** virtual desktop. Switch into it with a four-finger swipe, `Ctrl+Win+Right`, or `wsldesk.exe --toggle`.

## Keyboard Shortcuts (on the Linux Desktop)

| Shortcut | Action |
| --- | --- |
| Four-finger swipe / `Ctrl+Win+Left` / `Ctrl+Win+Right` | Switch between Windows and Linux virtual desktops |
| `Win+D` | Immediately return to your Windows desktop from any state |
| `Alt+Tab` / `Alt+Shift+Tab` | Switch windows inside KDE Plasma |
| `Win` / `Win+E` / `Win+Arrows` | Plasma launcher and KDE window shortcuts (`Super`) |
| `Win+Tab` / `Win+Shift+S` / `Win+L` | Pass through to Windows (Task View, Snipping Tool, Lock) |
| `Ctrl+Alt+Shift+Esc` | Emergency escape: release keyboard hook and return to Windows |

When you leave the Linux desktop, the keyboard hook is automatically uninstalled so Windows shortcuts work 100% natively.

## CLI Commands

| Option | Description |
| --- | --- |
| *(no arguments)* | Start the resident system-tray host |
| `--config <PATH>` | Use a custom TOML configuration file |
| `--toggle` | Switch between Windows and the Linux virtual desktop |
| `--start` / `--stop` / `--restart` | Start, stop, or restart the Linux desktop session |
| `--wizard` | Open the interactive WSL Ubuntu setup wizard |
| `--exit` | Stop the session, clean up the managed desktop, and exit |
| `--detect-env` | Show Windows build, virtual desktop support, monitor DPI, and bundle hash |
| `--print-default-config` | Print the default `config.toml` |
| `--check-config [PATH]` | Validate a configuration file |

## Documentation

- [Getting Started](docs/getting-started.md) — Detailed setup, non-root WSL accounts, and daily workflow
- [Configuration Reference](docs/configuration.md) — All `config.toml` options and defaults
- [Architecture Overview](docs/architecture.md) — How the Windows host and Linux session work together
- [Troubleshooting](docs/troubleshooting.md) — Common issues, diagnostics, and log collection
- [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security Policy](SECURITY.md)

## License

Released under the [MIT License](LICENSE).
