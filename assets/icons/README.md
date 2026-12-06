# Tray Icon Assets

Four multi-resolution `.ico` files (`16`, `20`, `24`, `32`, and `48` px, 32-bit RGBA) are embedded into `wsldesk.exe` to indicate the resident host state in the Windows system tray.

| File | Host State | Visual Indicator |
| --- | --- | --- |
| `idle.ico` | Idle, manual, or stopped | Desktop outline with a hollow status ring |
| `starting.ico` | Starting, capturing, or recovering | Desktop outline with a progress arc |
| `running.ico` | Active on Linux desktop or running in background | Desktop outline with a solid status dot |
| `error.ico` | Environment check blocked or recovery stopped | Desktop outline with an exclamation badge |
