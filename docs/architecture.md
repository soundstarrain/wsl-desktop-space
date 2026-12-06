# Architecture Overview

**WSL Desktop Space** pairs a lightweight native Windows 11 resident host (`wsldesk.exe`, written in Rust) with an embedded Python 3 session supervisor running inside your WSL 2 Linux distribution.

## High-Level Design

```text
Windows 11 (wsldesk.exe — native Win32, single STA + background worker threads)
 ├── Virtual Desktop COM Adapter     Manages dedicated "Linux" virtual desktop (GUID-owned)
 ├── System Tray & GDI Splash        Low-memory status UI (PerMonitorV2, ~5–6 MB idle)
 ├── Window Capture & Exclusivity    Binds the nested KWin RAIL window; bounces stray Win32 popups
 ├── Scoped Keyboard Hook            Active only on Linux desktop (Win+D, Alt+Tab, Win/Super, escape)
 ├── Win32 Clipboard Listener        WM_CLIPBOARDUPDATE <-> binary stdio pipe (UTF-8 & BMP/PNG)
 └── WSL Supervisor & RPC Client     JSON-RPC 2.0 over stdin/stdout + atomic bundle sync
           │
           ▼  (local wsl.exe stdin/stdout pipes — no network sockets)
WSL 2 / Ubuntu (wsldesk_agent.py — asyncio single event loop, non-root user)
 ├── systemd-run --user --scope      Transient cgroup boundary for clean process/setsid reaping
 ├── Private dbus-daemon             Isolated session bus (zero outer systemd env pollution)
 ├── kwin_wayland (--x11-display :0) Nested Wayland compositor projected as a single WSLg window
 │    ├── --xwayland-fd (abstract)   Dedicated inner Xwayland (:1+) with MIT-MAGIC-COOKIE-1 auth
 │    └── fcitx5                     Privileged Wayland input method sharing ~/.config/fcitx5
 ├── /usr/bin/plasma_session         Full KDE Plasma desktop in host namespace (sudo & D3D12 work)
 ├── X11 Window Controller           Strips Weston frame hints, sets fullscreen & guards title token
 └── Wayland Clipboard Endpoint      Direct ext_data_control_manager_v1 <-> Windows clipboard bridge
```

## Key Design Decisions

### 1. Native Win32 Host with Zero Heavy Runtime
The Windows host uses a single STA (Single-Threaded Apartment) thread for COM, Win32 windows, hooks, tray icon, and GDI splash rendering, paired with standard OS worker threads for blocking WSL I/O, heartbeats, clipboard piping, and atomic `state.json` persistence. Because `GetMessageW` blocks while idle, CPU usage stays at `0%` and private memory stays around `5–6 MB`.

### 2. Strict Virtual Desktop Ownership
Every managed desktop's GUID is persisted atomically in `%LOCALAPPDATA%\wsl-desktop-space\state.json`. On restart or exit, `wsldesk.exe` only reuses or deletes a desktop matching its recorded GUID and verifies that no third-party windows remain on it. User-created virtual desktops are never touched.

### 3. Single Nested Window & Host-Namespace Plasma
WSLg projects each outer Wayland/X11 window into Windows as an `msrdc.exe` `RAIL_WINDOW`. By launching `kwin_wayland --x11-display :0` with a pre-opened abstract `--xwayland-fd` socket and a private session D-Bus, every Linux application (Konsole, Dolphin, browsers, IDEs, X11 tools) renders inside KWin's single full-screen surface. Only KWin interacts with outer WSLg `:0`, while `plasma_session` and all desktop apps stay in the normal Linux user namespace so `sudo` and D3D12 GPU acceleration work natively.

### 4. Scoped Configuration Overlay Without Polluting `~/.config`
To enable session-local shortcut bindings (`Alt+F19`, `wsldesk:f24_to_super`), disable nested systemd boot conflicts (`startkderc`), and default to crisp Xwayland client scaling (`XwaylandClientsScale=true`), the agent stages a temporary overlay directory. Only `kwin_wayland` uses this overlay as `XDG_CONFIG_HOME` (with a symlink back to `~/.config/fcitx5` so input method profiles persist), while `plasma_session` and all user applications read and write directly to your real `~/.config`.

### 5. Direct Win32 ↔ Wayland Clipboard Bridge
Rather than relying on WSLg's Xwayland selection translation (which drops Windows `CF_DIB` images), `wsldesk.exe` listens natively to `WM_CLIPBOARDUPDATE` when a session is active and streams text and image frames over a dedicated `wsl.exe` binary stdio pipe to `clipboard_stdio.py`, which connects directly to KWin's `ext_data_control_manager_v1` protocol. Pure standard-library `BMP/CF_DIB <-> PNG` conversion handles 32-bit zero-alpha Windows screenshots transparently while skipping password-manager hints on both sides.

### 6. Scoped Keyboard Arbitration
`WH_KEYBOARD_LL` is installed only while the Linux virtual desktop is active and is immediately uninstalled whenever you switch back to Windows. On the Linux desktop, `Win+D` unconditionally returns to your main Windows desktop from any state; when Plasma is active and focused, `Alt+Tab` maps to `F19` (avoiding Linux `evdev`'s `F20` mic-mute collision) and `Win` maps to `F24 -> Super_L` with delayed `F24 Down` so Windows chords (`Win+Tab`, `Win+Shift+S`, `Win+L`) replay cleanly without accidentally triggering the Plasma launcher.
