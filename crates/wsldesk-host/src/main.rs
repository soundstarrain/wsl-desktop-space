#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgGroup, Parser};
use wsldesk_core::config::{Config, config_path, render_default_toml};
use wsldesk_host::bundle::bundle_sha256;
use wsldesk_host::single_instance::{RemoteCommand, send_command};
use wsldesk_vdesk::{BuildAdapter, OsBuildVersion, VDeskError};
use wsldesk_win32::display::query_primary_monitor;

#[derive(Parser)]
#[command(
    name = "wsldesk",
    version,
    about = "Windows virtual desktop host for WSL"
)]
#[command(group(ArgGroup::new("operation").args([
    "print_default_config", "check_config", "detect_env",
    "toggle", "start", "stop", "restart", "wizard", "exit",
])))]
struct Cli {
    /// Print the default config as TOML.
    #[arg(long)]
    print_default_config: bool,
    /// Validate PATH or the default per-user config.
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
    check_config: Option<Option<PathBuf>>,
    /// Report the Windows build, virtual desktop adapter, display and agent bundle.
    #[arg(long)]
    detect_env: bool,
    /// Use this configuration file for the resident host.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Switch between Windows and the managed Linux virtual desktop.
    #[arg(long)]
    toggle: bool,
    /// Start the session and switch to the Linux desktop.
    #[arg(long)]
    start: bool,
    /// Stop the Linux session.
    #[arg(long)]
    stop: bool,
    /// Restart the Linux session.
    #[arg(long)]
    restart: bool,
    /// Open the interactive WSL setup wizard.
    #[arg(long)]
    wizard: bool,
    /// Stop the resident host and clean up its desktop.
    #[arg(long)]
    exit: bool,
}

impl Cli {
    fn remote_command(&self) -> Option<RemoteCommand> {
        [
            (self.toggle, RemoteCommand::Toggle),
            (self.start, RemoteCommand::Start),
            (self.stop, RemoteCommand::Stop),
            (self.restart, RemoteCommand::Restart),
            (self.wizard, RemoteCommand::Wizard),
            (self.exit, RemoteCommand::Exit),
        ]
        .into_iter()
        .find_map(|(enabled, command)| enabled.then_some(command))
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            attach_cli_console();
            let code = error.exit_code();
            let _ = error.print();
            return ExitCode::from(code as u8);
        }
    };
    if cli.print_default_config
        || cli.check_config.is_some()
        || cli.detect_env
        || cli.remote_command().is_some()
    {
        attach_cli_console();
    }
    if let Err(error) = run(cli) {
        attach_cli_console();
        eprintln!("wsldesk: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

type CliResult = Result<(), Box<dyn Error + Send + Sync>>;

fn run(cli: Cli) -> CliResult {
    if cli.print_default_config {
        print!("{}", render_default_toml()?);
    } else if let Some(path) = cli.check_config {
        let path = match path.or(cli.config) {
            Some(path) => path,
            None => config_path()?,
        };
        let config = Config::load(&path)?;
        println!(
            "Valid config (schema {}): {}",
            config.schema_version,
            path.display()
        );
    } else if cli.detect_env {
        detect_environment()?;
    } else if let Some(command) = cli.remote_command() {
        send_command(command)?;
    } else {
        run_resident(cli.config)?;
    }
    Ok(())
}

#[cfg(windows)]
fn run_resident(config_override: Option<PathBuf>) -> CliResult {
    use wsldesk_core::config::{ConfigError, logs_dir, state_path};
    use wsldesk_host::single_instance::SingleInstanceGuard;

    let _instance = match SingleInstanceGuard::acquire() {
        Ok(guard) => guard,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(send_command(RemoteCommand::Toggle)?);
        }
        Err(error) => return Err(error.into()),
    };
    let require_config = config_override.is_some();
    let path = match config_override {
        Some(path) => std::path::absolute(path)?,
        None => config_path()?,
    };
    let config = match Config::load(&path) {
        Ok(config) => config,
        Err(ConfigError::Read { source, .. })
            if !require_config && source.kind() == io::ErrorKind::NotFound =>
        {
            Config::default()
        }
        Err(error) => return Err(error.into()),
    };
    let logs = logs_dir()?;
    let _logging = wsldesk_host::logging::install(&logs)?;
    wsldesk_host::runtime::run(config, path, logs, state_path()?)?;
    Ok(())
}

#[cfg(not(windows))]
fn run_resident(_config_override: Option<PathBuf>) -> CliResult {
    Err(io::Error::new(io::ErrorKind::Unsupported, "the tray host requires Windows").into())
}

#[cfg(all(windows, not(debug_assertions)))]
fn attach_cli_console() {
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };

    // SAFETY: The Win32 functions below use scalar handle IDs and the system
    // ABI. Process-owned standard handles remain borrowed and live. This
    // code runs on the CLI's main thread before any output or host workers.
    unsafe {
        let streams = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|id| {
            (
                id,
                GetStdHandle(id).ok().filter(|handle| !handle.is_invalid()),
            )
        });
        if (streams[1].1.is_none() || streams[2].1.is_none())
            && AttachConsole(ATTACH_PARENT_PROCESS).is_ok()
        {
            for (id, handle) in streams {
                if let Some(handle) = handle {
                    let _ = SetStdHandle(id, handle);
                }
            }
        }
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_cli_console() {}

fn detect_environment() -> CliResult {
    let version = OsBuildVersion::detect()?;
    println!("Windows build: {version}");
    match BuildAdapter::select(version) {
        Ok(adapter) => match adapter.com_diagnostics() {
            Ok(_) => println!("Virtual desktop adapter: {} (COM ready)", adapter.tier()),
            Err(VDeskError::AdapterPending { .. }) => {
                println!(
                    "Virtual desktop adapter: {} (not yet supported in this release)",
                    adapter.tier()
                );
            }
            Err(error) => println!(
                "Virtual desktop adapter: {} (COM unavailable: {error})",
                adapter.tier()
            ),
        },
        Err(error @ VDeskError::UnsupportedBuild { .. }) => {
            println!("Virtual desktop adapter: {error}")
        }
        Err(error) => return Err(error.into()),
    }
    let monitor = query_primary_monitor()?;
    println!(
        "Primary monitor: {}x{} @ {}% ({} DPI, PerMonitorV2)",
        monitor.physical_rect.width(),
        monitor.physical_rect.height(),
        monitor.dpi_scale * 100.0,
        monitor.dpi,
    );
    println!("Primary monitor DPI scale: {:.4}", monitor.dpi_scale);
    println!(
        "Primary logical work area: {}x{}",
        monitor.logical_work_rect.width(),
        monitor.logical_work_rect.height(),
    );
    println!("Agent bundle SHA-256: {}", bundle_sha256());
    Ok(())
}
