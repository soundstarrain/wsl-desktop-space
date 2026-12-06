# Getting Started

This guide walks through setting up **WSL Desktop Space** (`wsldesk.exe`) on Windows 11 with an Ubuntu WSL 2 distribution running KDE Plasma.

## 1. Check Prerequisites

1. **Windows 11 22H2 or 23H2** (`10.0.22621` / `10.0.22631`).
2. **WSL 2 with WSLg** installed and up to date:
   ```powershell
   wsl --update
   wsl --version
   ```
3. An **Ubuntu 24.04 or 26.04** WSL 2 distribution (`wsl --list --verbose`).

## 2. Build or Obtain `wsldesk.exe`

Build the release binary from source using Rust `1.99+` (MSVC toolchain):

```powershell
cargo build -p wsldesk-host --bin wsldesk --release
```

The resulting executable is `target\release\wsldesk.exe`. Check your Windows build, virtual desktop adapter, and primary monitor DPI:

```powershell
.\target\release\wsldesk.exe --detect-env | Out-Host
```

Expected output includes `Virtual desktop adapter: Windows 11 22H2/23H2 (build 22621/22631) (COM ready)`.

## 3. Prepare Your Ubuntu Environment

KDE Plasma on Wayland requires:

- `[boot] systemd=true` in `/etc/wsl.conf`
- A **non-root** Linux desktop user with systemd lingering enabled (`loginctl enable-linger <user>`)
- KDE Plasma packages (`plasma-desktop`, `plasma-workspace`, `kwin-wayland`, `xwayland`, `kscreen`, `dbus-user-session`, `libxfixes3`)
- Optional Fcitx 5 packages (`fcitx5`, `fcitx5-chinese-addons`, `fonts-noto-cjk`) for CJK input

Run the interactive setup wizard from PowerShell:

```powershell
.\target\release\wsldesk.exe --wizard
```

Or run the script directly inside WSL:

```powershell
wsl.exe -d Ubuntu-26.04 --exec bash linux/setup/setup_plasma_ubuntu.sh
```

Every change — creating a non-root user, editing `/etc/wsl.conf`, enabling `linger`, installing `apt` packages, and configuring Fcitx 5 in `~/.config/kwinrc` — asks for explicit `[y/N]` confirmation. Use `--dry-run` to review the plan without changing anything.

If you just enabled `systemd=true`, save any open WSL work and restart WSL once from Windows:

```powershell
wsl --shutdown
```

You can inspect your WSL environment at any time with the read-only probe script:

```powershell
wsl.exe -d Ubuntu-26.04 -u <your-desktop-user> --exec bash scripts/check-wsl-env.sh
```

## 4. Configure `%APPDATA%\wsl-desktop-space\config.toml`

Create a default configuration file:

```powershell
$dir = Join-Path $env:APPDATA 'wsl-desktop-space'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
.\target\release\wsldesk.exe --print-default-config | Set-Content -Encoding UTF8 (Join-Path $dir 'config.toml')
```

Edit `[wsl]` to match your distribution name. If your distro logs in as `root` by default and you prefer to keep that default for terminal sessions, set `user` to your non-root desktop user:

```toml
[wsl]
distro = "Ubuntu-26.04"
user = "wsldesk"
profile = "plasma_wayland"
```

Validate your configuration:

```powershell
.\target\release\wsldesk.exe --check-config | Out-Host
```

## 5. Daily Usage

Launch the tray host:

```powershell
.\target\release\wsldesk.exe
```

- **Lazy startup**: By default (`startup_mode = "lazy_on_switch"`), `wsldesk.exe` stays idle in the tray with zero WSL wakeup until you switch to the **Linux** virtual desktop.
- **Switch desktops**: Swipe left/right with four fingers on your touchpad, press `Ctrl+Win+Left/Right`, click the tray icon menu, or run `wsldesk.exe --toggle`.
- **Return to Windows anytime**: Press **`Win+D`** from any state on the Linux desktop (even while loading or on an error screen) to jump straight back to your main Windows desktop without stopping your Linux session.
- **Emergency escape**: Press **`Ctrl+Alt+Shift+Esc`** to immediately unhook keyboard forwarding and return to Windows.
- **Stop or exit**: Right-click the tray icon or run `wsldesk.exe --stop` / `wsldesk.exe --exit`.
