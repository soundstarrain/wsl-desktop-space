# Troubleshooting

## 1. "Unsupported Windows Build" or Virtual Desktop COM Unavailable

Run:

```powershell
.\target\release\wsldesk.exe --detect-env | Out-Host
```

`v0.1.0` supports **Windows 11 22H2 / 23H2** (`10.0.22621` / `10.0.22631`). Newer major builds (such as 24H2 / 25H2) use different internal Explorer COM interfaces and will be diagnosed cleanly instead of crashing.

## 2. WSL Distribution Logs In as `root` by Default

KDE Plasma and `systemd --user` cannot run as `root`, and `wsldesk.exe` refuses to deploy its agent into `/root`.

You have two clean options:

1. **Keep `root` as your terminal default** and specify a non-root desktop account in `%APPDATA%\wsl-desktop-space\config.toml`:
   ```toml
   [wsl]
   distro = "Ubuntu-26.04"
   user = "wsldesk"
   ```
2. **Or switch the distro default user** in `/etc/wsl.conf` via `wsldesk.exe --wizard` and run `wsl --shutdown`.

## 3. Missing `/run/user/<uid>` or `systemd` User Manager

Verify inside WSL as your non-root desktop user:

```bash
bash scripts/check-wsl-env.sh
```

Ensure:
- `/etc/wsl.conf` contains `[boot]` and `systemd=true` (followed by `wsl --shutdown` from Windows).
- Lingering is enabled for your desktop user:
  ```bash
  sudo loginctl enable-linger "$USER"
  ```

## 4. Keyboard Feels Stuck or You Need to Exit Linux Immediately

- Press **`Win+D`** — works from **any state** on the Linux desktop to immediately jump back to your main Windows desktop.
- Press **`Ctrl+Alt+Shift+Esc`** — emergency escape that immediately releases all held keys, suspends keyboard takeover, and returns to Windows.
- Or run `wsldesk.exe --toggle` / `wsldesk.exe --stop` from any Windows terminal.

## 5. Blurry Text in Legacy X11 Apps or Slow Menu Animations

- `wsldesk` automatically sets session defaults `XwaylandClientsScale=true` (so X11/Electron apps render at native HiDPI instead of blurry system upscaling) and `AnimationDurationFactor=0.5` without modifying your `~/.config/kwinrc`.
- For Electron or Chromium-based apps inside Plasma, enabling native Wayland (`--ozone-platform-hint=auto`) yields the sharpest rendering and lowest latency.
- Ensure `display.scale = "auto"` so Plasma matches your Windows DPI scale (`kscreen-doctor -o`).

## 6. Fcitx 5 Chinese Input Not Triggering

1. Confirm `fcitx5` and `fcitx5-chinese-addons` are installed (`scripts/check-wsl-env.sh`).
2. Confirm `~/.config/kwinrc` contains:
   ```ini
   [Wayland]
   InputMethod[$e]=/usr/share/applications/org.fcitx.Fcitx5.desktop
   ```
   (The setup wizard configures this for you upon confirmation.)
3. Open **Fcitx 5 Configuration** inside Plasma to add your preferred input method (e.g., Pinyin). Your profile is persisted directly in `~/.config/fcitx5`.

## 7. Collecting Logs for Bug Reports

Daily rolling logs are stored at:

```text
%LOCALAPPDATA%\wsl-desktop-space\logs\wsldesk.log.*
```

You can open the log directory directly from the tray menu (**Open logs**) or from the error overlay. Clipboard contents are never written to logs.
