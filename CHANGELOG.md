# Changelog

All notable changes to **WSL Desktop Space** (`wsldesk`) will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-07

### Added

- **Dedicated Windows 11 Virtual Desktop Host** (`wsldesk.exe`):
  - Native Win32 system tray resident application with four multi-resolution status icons (`idle`, `starting`, `running`, `error`) and a double-buffered PerMonitorV2 GDI splash/status overlay.
  - True lazy-on-switch startup (zero WSL wakeup and ~5–6 MB idle private working set), plus `eager_on_boot` and `manual` launch modes.
  - Strict GUID-based virtual desktop ownership and atomic `state.json` persistence, ensuring user-created desktops are never adopted or deleted.
  - Single-instance control with `WM_COPYDATA` CLI commands (`--toggle`, `--start`, `--stop`, `--restart`, `--wizard`, `--exit`) and diagnostic commands (`--detect-env`, `--print-default-config`, `--check-config`).
- **Nested KDE Plasma Wayland Session over WSLg**:
  - Automatic atomic synchronization of the embedded Linux agent bundle into `~/.local/share/wsl-desktop-space/` with SHA-256 verification.
  - Isolated nested `kwin_wayland` + private D-Bus + host-namespace `plasma_session` using `--xwayland-fd` abstract sockets with per-session `MIT-MAGIC-COOKIE-1` authentication (with identity-mapped namespace fallback for older KWin builds) and `systemd-run --user --scope` lifecycle cleanup.
  - Native 1:1 physical pixel rendering, `kscreen-doctor` HiDPI fractional scaling (with live DPI change handling), D3D12 OpenGL/EGL acceleration, `XwaylandClientsScale=true` crisp X11 app scaling, and persistent `~/.config/fcitx5` IME support.
- **Keyboard Arbitration & Unconditional Return**:
  - Automatic `Alt+Tab` and `Win` (`Super`) forwarding to KDE Plasma while preserving Windows system shortcuts (`Win+Tab`, `Win+Shift+S`, `Win+L`, `Ctrl+Win+Left/Right`).
  - Unconditional `Win+D` from any state on the Linux desktop to return immediately to the main Windows desktop, plus `Ctrl+Alt+Shift+Esc` emergency escape.
  - Automatic hook uninstallation whenever you leave the Linux virtual desktop.
- **Native Bidirectional Text & Image Clipboard Bridge**:
  - Windows `WM_CLIPBOARDUPDATE` listener paired with a binary stdio pipe to inner KWin `ext_data_control_manager_v1`.
  - Pure standard-library `BMP/CF_DIB <-> PNG` conversion (including 32-bit zero-alpha screenshot repair), loop suppression, and automatic skipping of password-manager / sensitive clipboard entries.
- **Smart Desktop Exclusivity & Self-Healing**:
  - Automatically returns stray non-whitelisted Windows popups to the previous Windows desktop while keeping pinned windows and whitelisted overlays on top.
  - Automatic recovery across Explorer restarts, system sleep/resume, KWin crashes (bounded retries before showing the error overlay), and host restarts.
- **Interactive Ubuntu Setup Wizard & Environment Probe**:
  - Step-by-step `[y/N]` interactive setup script (`linux/setup/setup_plasma_ubuntu.sh`) supporting root-default WSL distributions, non-root user creation, `systemd` lingering, and Fcitx 5 configuration.
  - Read-only WSL environment diagnostic script (`scripts/check-wsl-env.sh`).
