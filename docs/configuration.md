# Configuration Reference

`wsldesk.exe` reads its configuration from:

```text
%APPDATA%\wsl-desktop-space\config.toml
```

You can also pass a custom path with `--config <PATH>`, print the full defaults with `--print-default-config`, and validate any file with `--check-config [PATH]`.

## Full Default Configuration

```toml
schema_version = 1

[wsl]
distro = "Ubuntu-26.04"
# user = "wsldesk"
profile = "plasma_wayland"
agent_auto_sync = true

[virtual_desktop]
name = "Linux"
position = "rightmost"
exclusivity = "smart_strict"
cleanup_on_exit = true
whitelist_processes = [
    "ScreenClippingHost.exe",
    "SnippingTool.exe",
    "PowerToys.PowerLauncher.exe",
    "Flow.Launcher.exe",
    "Everything.exe",
    "CredentialUIBroker.exe",
]

[lifecycle]
startup_mode = "lazy_on_switch"
auto_start_with_windows = false
keep_alive_in_background = true
auto_restart_on_crash = true
max_restarts_per_minute = 2
terminate_wsl_on_stop = false

[display]
monitor = "primary"
scale = "auto"
borderless_fullscreen = true

[input]
mode = "deep_takeover"
forward_alt_tab = true
forward_win_key = true
passthrough_windows_shortcuts = [
    "Win+Shift+S",
    "Win+L",
]
emergency_escape_shortcut = "Ctrl+Alt+Shift+Esc"

[clipboard]
bidirectional_sync = true
fallback_bridge = "auto"

[ime]
linux_ime = "fcitx5"
```

---

## Section Reference

### `[wsl]`

| Key | Default | Description |
| --- | --- | --- |
| `distro` | `"Ubuntu-26.04"` | Name of the WSL 2 distribution (`wsl --list --quiet`). |
| `user` | *(omitted)* | Optional non-root Linux username. Required if your distro's default login user is `root`. Cannot be `"root"`. |
| `profile` | `"plasma_wayland"` | Desktop profile (`"plasma_wayland"` is supported in `v0.1.0`; `"labwc_wayland"`, `"sway_wayland"`, and `"xwayland_xfce"` are planned for future releases). |
| `agent_auto_sync` | `true` | Automatically synchronize the embedded Linux agent scripts into `~/.local/share/wsl-desktop-space/` when the bundle hash changes. |

### `[virtual_desktop]`

| Key | Default | Description |
| --- | --- | --- |
| `name` | `"Linux"` | Display name assigned to the managed Windows virtual desktop. |
| `position` | `"rightmost"` | Desktop placement preference. |
| `exclusivity` | `"smart_strict"` | `"smart_strict"` returns non-whitelisted Windows app windows opened on the Linux desktop back to your previous Windows desktop; `"soft"` leaves them in place. |
| `cleanup_on_exit` | `true` | Remove the managed virtual desktop on clean exit when it is empty (never deletes user-created desktops or desktops still holding third-party windows). |
| `whitelist_processes` | *(list above)* | Process basenames allowed to appear above the Linux desktop in `smart_strict` mode (e.g., Snipping Tool, launchers, UAC/credential dialogs). |

### `[lifecycle]`

| Key | Default | Description |
| --- | --- | --- |
| `startup_mode` | `"lazy_on_switch"` | `"lazy_on_switch"` starts Linux only when you first enter the Linux desktop; `"eager_on_boot"` starts immediately when `wsldesk.exe` launches; `"manual"` starts only when explicitly triggered. |
| `auto_start_with_windows` | `false` | Reserved configuration flag for Windows sign-in autostart. |
| `keep_alive_in_background` | `true` | Keep your Linux desktop session running when you switch back to a Windows desktop. |
| `auto_restart_on_crash` | `true` | Automatically recover if the nested compositor exits unexpectedly. |
| `max_restarts_per_minute` | `2` | Maximum automatic crash restarts within a 60-second window before switching to the interactive error overlay. |
| `terminate_wsl_on_stop` | `false` | If `true`, runs `wsl --terminate <distro>` when stopping the session; keep `false` if you run background terminals or services in the same distro. |

### `[display]`

| Key | Default | Description |
| --- | --- | --- |
| `monitor` | `"primary"` | Target monitor (`"primary"` in `v0.1.0`; non-primary targets fall back to `"primary"` with a warning). |
| `scale` | `"auto"` | `"auto"` mirrors your Windows primary monitor DPI scale to KDE Plasma via `kscreen-doctor`; or specify a numeric scale factor (e.g., `1.5`). |
| `borderless_fullscreen` | `true` | Strip WSLg/Windows borders and snap the Linux host window 1:1 to the monitor's physical pixel rectangle. |

### `[input]`

| Key | Default | Description |
| --- | --- | --- |
| `mode` | `"deep_takeover"` | `"deep_takeover"` forwards `Alt+Tab` and `Win`; `"alt_tab_only"` forwards only `Alt+Tab`; `"passthrough"` disables forwarding (unconditional `Win+D` and emergency escape still work on the Linux desktop). |
| `forward_alt_tab` | `true` | Route `Alt+Tab` / `Alt+Shift+Tab` to KDE Plasma window switching. |
| `forward_win_key` | `true` | Route `Win` (`Super`) and chords like `Win+E` to KDE Plasma. |
| `passthrough_windows_shortcuts` | `["Win+Shift+S", "Win+L"]` | Shortcuts replayed directly to Windows instead of Linux (`Win+Tab` and `Ctrl+Win+Left/Right` are always handled natively for Windows desktop navigation; `Win+D` always returns to the main Windows desktop). |
| `emergency_escape_shortcut` | `"Ctrl+Alt+Shift+Esc"` | Immediately releases keyboard takeover and switches back to Windows. |

### `[clipboard]`

| Key | Default | Description |
| --- | --- | --- |
| `bidirectional_sync` | `true` | Enable bidirectional text and image synchronization between Windows and the nested Linux desktop. |
| `fallback_bridge` | `"auto"` | `"auto"` or `"always"` enables the bridge; `"off"` disables clipboard bridging. |

### `[ime]`

| Key | Default | Description |
| --- | --- | --- |
| `linux_ime` | `"fcitx5"` | Linux input method integration (`"fcitx5"`, `"ibus"`, or `"none"`). |
