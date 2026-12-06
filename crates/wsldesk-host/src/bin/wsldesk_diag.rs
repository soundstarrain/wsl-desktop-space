use std::error::Error;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use wsldesk_vdesk::WindowHandle;

#[cfg(windows)]
#[path = "diag/windows.rs"]
mod native;

type DiagResult<T = ()> = Result<T, Box<dyn Error>>;

const DEFAULT_DESKTOP_NAME: &str = "WSLDesk Diag";

#[derive(Parser)]
#[command(
    name = "wsldesk-diag",
    version,
    about = "Windows virtual desktop and window diagnostic helper"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create, name, switch to and clean up a disposable virtual desktop.
    VirtualDesktop {
        #[arg(long, value_parser = parse_hwnd, conflicts_with = "auto_msrdc")]
        move_hwnd: Option<WindowHandle>,
        #[arg(long)]
        auto_msrdc: bool,
        #[arg(long)]
        no_switch: bool,
    },
    /// Inspect the visible top-level windows of msrdc.exe.
    InspectWindows {
        /// Include RAIL_WINDOW instances from other executables.
        #[arg(long)]
        include_rail: bool,
    },
    /// Move a window to the named desktop and fill the primary monitor.
    HostWindow {
        #[arg(long, value_parser = parse_hwnd)]
        hwnd: WindowHandle,
        #[arg(long, default_value = DEFAULT_DESKTOP_NAME)]
        desktop_name: String,
        #[arg(long, default_value_t = 10)]
        hold_secs: u64,
        #[arg(long)]
        restore: bool,
    },
    /// Run the foreground-scoped keyboard hook for a bounded time.
    KeyboardHook {
        #[arg(long, value_parser = parse_hwnd)]
        hwnd: WindowHandle,
        #[arg(long, default_value_t = 25)]
        timeout_secs: u64,
        /// In the target foreground window, send Alt+Tab, Win and the emergency chord.
        #[arg(long)]
        synthetic_test: bool,
        #[arg(long, default_value = "f19", value_parser = ["f19", "f14"])]
        alt_tab_key: String,
        /// Virtual desktop to return to after emergency escape.
        #[arg(long, value_name = "GUID")]
        fallback_desktop: Option<String>,
    },
}

fn parse_hwnd(value: &str) -> Result<WindowHandle, String> {
    let number = match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => usize::from_str_radix(hex, 16),
        None => value.parse::<usize>(),
    };
    match number {
        Ok(value) if value != 0 => Ok(WindowHandle(value as isize)),
        _ => Err("expected a nonzero decimal or 0x-prefixed hexadecimal HWND".into()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(error) = run(cli) {
        eprintln!("wsldesk-diag: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn run(cli: Cli) -> DiagResult {
    native::run(cli.command)
}

#[cfg(not(windows))]
fn run(cli: Cli) -> DiagResult {
    let _ = cli.command;
    Err("wsldesk-diag requires an interactive Windows session".into())
}
