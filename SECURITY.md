# Security Policy

## Security & Privacy Model

WSL Desktop Space operates strictly locally on your machine:

- **No network telemetry or external services**: All communication between `wsldesk.exe` and the WSL agent runs over local process `stdin`/`stdout` pipes.
- **Local privilege boundaries**:
  - `wsldesk.exe` runs as a standard unprivileged Windows user (never requests UAC elevation).
  - The embedded agent refuses to deploy into or run as Linux `root` (`euid == 0`).
  - Interactive setup operations (`sudo`, `apt-get`, `/etc/wsl.conf`, `~/.config/kwinrc`) require explicit per-step `[y/N]` user confirmation.
  - Per-session inner Xwayland displays are protected by random 128-bit `MIT-MAGIC-COOKIE-1` Xauthority files (`0600`).
- **Clipboard privacy**:
  - Clipboard contents are never logged.
  - Entries marked by password managers or sensitive clipboard hints (`x-kde-passwordManagerHint`, `x-keepassxc`, `ExcludeClipboardContentFromMonitorProcessing`, `CanIncludeInClipboardHistory = 0`, etc.) are automatically skipped.
  - Image transcoding enforces strict size and pixel limits (`24 MiB` compressed input, `16 MP` dimensions, `72 MiB` decoded buffer) to defend against decompression bombs.

## Reporting a Vulnerability

If you discover a security issue (such as command injection in WSL argument handling, symlink traversal during bundle deployment, unintended clipboard leakage, or keyboard hook key-leakage), please **do not** open a public issue with exploit details.

Instead, report it privately via GitHub Security Advisories on this repository with:

- A clear description of the issue and affected component/version
- Reproduction steps or a minimal proof of concept
- Any suggested mitigation, if known
