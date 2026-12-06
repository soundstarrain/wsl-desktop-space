# Contributing to WSL Desktop Space

Thank you for your interest in contributing to **WSL Desktop Space**!

## Development Prerequisites

- **Windows 11** (`22H2` / `23H2` for live virtual desktop testing)
- **Rust** `1.99+` (`x86_64-pc-windows-msvc`) with `rustfmt` and `clippy`
- **Python 3.10+** (Windows and/or WSL for running Linux agent tests)
- **WSL 2 + WSLg** (optional for unit tests; required for live end-to-end session tests)

## Repository Layout

```text
wsl-desktop-space/
├── assets/          # Windows DPI manifest and multi-resolution tray icons
├── crates/
│   ├── wsldesk-core/   # Platform-independent config, state machine, JSON-RPC types
│   ├── wsldesk-vdesk/  # Windows 11 virtual desktop COM adapter
│   ├── wsldesk-win32/  # Win32 windowing, exclusivity, keyboard hook, clipboard, tray, splash
│   └── wsldesk-host/   # Resident host coordinator, WSL transport, bundle deployer, CLI
├── docs/            # User-facing documentation
├── linux/           # Embedded Python 3 session agent, profiles, clipboard bridge, XKB, setup
├── scripts/         # Standalone diagnostic helpers
└── .github/         # CI workflows and issue/PR templates
```

## Building and Running Tests

Run all checks from the repository root in PowerShell:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build -p wsldesk-host --bin wsldesk --release
python -m unittest discover -s linux/tests -v
```

Inside a WSL Ubuntu distribution (runs Linux-specific socket, `flock`, and shell checks):

```bash
bash -n linux/setup/setup_plasma_ubuntu.sh
bash -n scripts/check-wsl-env.sh
bash linux/setup/setup_plasma_ubuntu.sh --dry-run
python3 -m unittest discover -s linux/tests -v
```

## Code Standards

- **Safety**: `wsldesk-core` forbids `unsafe` code (`#![forbid(unsafe_code)]`). In other crates, every `unsafe` block must include a concise `// SAFETY:` comment explaining ABI, pointer lifetime, and thread ownership.
- **Line Endings & Encoding**: All source, script, config, and Markdown files (except `.ps1`/`.bat`/`.cmd`) must be UTF-8 with LF (`\n`) line endings, a trailing newline, and no BOM.
- **Embedded Linux Assets**: Runtime files under `linux/` are embedded into `wsldesk.exe` in `crates/wsldesk-host/src/bundle.rs` in bytewise ascending POSIX path order. If you add or rename a runtime module in `linux/`, update `ASSETS` in `bundle.rs` accordingly.
- **No Silent System Mutations**: Setup scripts and host actions must never silently run `sudo`, install packages, or overwrite user desktop configs without explicit user confirmation.
- **Commit Messages**: Prefer [Conventional Commits](https://www.conventionalcommits.org/) (for example, `feat(win32): ...`, `fix(clipboard): ...`, `docs: ...`).

## Pull Request Workflow

1. Fork the repository and create a feature branch from `main`.
2. Keep changes focused and add unit tests for new behavior or bug fixes.
3. Run the formatting, lint, Rust test, and Python test checks above.
4. Open a Pull Request using the repository PR template describing the motivation, changes, and verification steps.
