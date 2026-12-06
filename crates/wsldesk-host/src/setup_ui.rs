use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use wsldesk_vdesk::VDeskError;

use crate::deploy::{BundleDeployer, DeployError, DeployOutcome};
use crate::wsl::{DEPLOY_DIRECTORY, WslTarget};

const WIZARD_PATH: &str = "setup/setup_plasma_ubuntu.sh";
const EMBEDDED_WIZARD: &str = include_str!("../../../linux/setup/setup_plasma_ubuntu.sh");

const TERMINAL_RUNNER: &str = r#"
import base64
import subprocess
import sys

try:
    mode, script, *args = sys.argv[1:]
    if mode == 'embedded':
        script = base64.b64decode(script).decode('utf-8')
        command = ['bash', '-c', script, 'setup_plasma_ubuntu.sh', *args]
    else:
        command = ['bash', script, *args]
    status = subprocess.call(command)
except (OSError, ValueError, KeyboardInterrupt) as error:
    print(f'Setup wizard failed to run: {error}', file=sys.stderr)
    status = 1
if status:
    print(f'Setup wizard exited with status {status}.', file=sys.stderr)
try:
    input('Press Enter to close...')
except (EOFError, KeyboardInterrupt):
    pass
sys.exit(status)
"#;

#[derive(Debug)]
pub enum SetupUiError {
    SwitchDesktop(VDeskError),
    Deploy(DeployError),
    Launch(io::Error),
}

impl fmt::Display for SetupUiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SwitchDesktop(error) => write!(formatter, "switch to Windows desktop: {error}"),
            Self::Deploy(error) => write!(formatter, "sync the WSL setup bundle: {error}"),
            Self::Launch(error) => write!(formatter, "open the setup terminal: {error}"),
        }
    }
}

impl Error for SetupUiError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SwitchDesktop(error) => Some(error),
            Self::Deploy(error) => Some(error),
            Self::Launch(error) => Some(error),
        }
    }
}

/// A setup request with the Windows desktop already selected. Send this to a worker.
#[derive(Debug)]
pub struct PreparedWizard {
    target: WslTarget,
}

/// Call from the STA. The callback selects or confirms the Windows fallback desktop
/// using the caller's desktop policy.
pub fn prepare_wizard(
    target: WslTarget,
    switch_to_fallback: impl FnOnce() -> Result<(), VDeskError>,
) -> Result<PreparedWizard, SetupUiError> {
    switch_to_fallback().map_err(SetupUiError::SwitchDesktop)?;
    Ok(PreparedWizard { target })
}

impl PreparedWizard {
    /// Call from a worker. Sync the bundled assets, then start a visible terminal
    /// without waiting for the user's interactive setup to finish.
    pub fn launch(self, deployer: &BundleDeployer) -> Result<(), SetupUiError> {
        self.launch_with(|target| deployer.sync(target), spawn_terminal)
    }

    fn launch_with(
        self,
        sync: impl FnOnce(&WslTarget) -> Result<DeployOutcome, DeployError>,
        spawn: impl FnOnce(&[String]) -> io::Result<()>,
    ) -> Result<(), SetupUiError> {
        let embedded = match sync(&self.target) {
            Ok(_) => false,
            Err(DeployError::RootEuid) => true,
            Err(error) => return Err(SetupUiError::Deploy(error)),
        };
        spawn(&wizard_args(self.target, embedded)).map_err(SetupUiError::Launch)
    }
}

fn wizard_args(mut target: WslTarget, embedded: bool) -> Vec<String> {
    let desktop_user = target.user.clone();
    let (mode, script) = if embedded {
        // Run the script in memory as root with the terminal still connected to stdin.
        target.user = Some("root".into());
        ("embedded", encode_base64(EMBEDDED_WIZARD.as_bytes()))
    } else {
        ("deployed", format!("{DEPLOY_DIRECTORY}/{WIZARD_PATH}"))
    };
    // Windows Terminal parses separators even in quoted argv and rebuilds the
    // child command line. Use an argument without separators or Windows quotes.
    let runner = format!(
        "exec(__import__('base64').b64decode('{}'))",
        encode_base64(TERMINAL_RUNNER.as_bytes())
    );
    let mut args = target.build_exec_args(&["python3", "-I", "-c", &runner, mode, &script]);
    if let Some(user) = desktop_user {
        args.extend(["--desktop-user".into(), user]);
    }
    args
}

fn encode_base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let digits = [
            first >> 2,
            ((first & 0x03) << 4) | (second >> 4),
            ((second & 0x0f) << 2) | (third >> 6),
            third & 0x3f,
        ];
        for &digit in &digits[..=chunk.len()] {
            encoded.push(char::from(ALPHABET[usize::from(digit)]));
        }
        encoded.extend(std::iter::repeat_n('=', 3 - chunk.len()));
    }
    encoded
}

fn find_windows_terminal() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let alias = std::env::var_os("LOCALAPPDATA")
        .map(|path| PathBuf::from(path).join(r"Microsoft\WindowsApps\wt.exe"));
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("wt.exe"))
        .chain(alias)
        // App execution aliases are reparse points.
        .find(|path| path.symlink_metadata().is_ok_and(|item| !item.is_dir()))
}

fn terminal_command(wt: Option<&Path>, wsl_args: &[String]) -> Command {
    let mut command = match wt {
        Some(path) => {
            let mut command = Command::new(path);
            command.args(["--window", "new", "new-tab", "--title", "wsldesk Setup"]);
            command
        }
        None => Command::new("conhost.exe"),
    };
    command.arg("wsl.exe").args(wsl_args);
    command
}

fn windows_terminal_supports(wsl_args: &[String]) -> bool {
    wsl_args.iter().all(|arg| {
        !(arg.is_empty()
            || arg.contains([';', '"', '\r', '\n', '\t'])
            || (arg.contains(' ') && arg.ends_with('\\')))
    })
}

fn spawn_terminal(wsl_args: &[String]) -> io::Result<()> {
    if windows_terminal_supports(wsl_args)
        && let Some(path) = find_windows_terminal()
    {
        match terminal_command(Some(&path), wsl_args).spawn() {
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::debug!(%error, "Windows Terminal failed to open the setup wizard")
            }
        }
    }
    terminal_command(None, wsl_args).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::OsStr;

    use super::*;

    fn target() -> WslTarget {
        WslTarget {
            distro: "Ubuntu-26.04 Test".into(),
            user: Some("desk-user".into()),
        }
    }

    #[test]
    fn switches_desktop_before_bundle_sync_and_terminal_spawn() {
        let calls = RefCell::new(Vec::new());
        prepare_wizard(target(), || {
            calls.borrow_mut().push("switch");
            Ok(())
        })
        .unwrap()
        .launch_with(
            |actual| {
                assert_eq!(actual, &target());
                calls.borrow_mut().push("sync");
                Ok(DeployOutcome::Installed)
            },
            |args| {
                calls.borrow_mut().push("spawn");
                assert_eq!(
                    &args[11..],
                    [
                        "deployed",
                        ".local/share/wsl-desktop-space/setup/setup_plasma_ubuntu.sh",
                        "--desktop-user",
                        "desk-user",
                    ]
                );
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls.into_inner(), ["switch", "sync", "spawn"]);
    }

    #[test]
    fn stops_after_a_failed_desktop_switch_or_bundle_sync() {
        assert!(matches!(
            prepare_wizard(target(), || Err(VDeskError::Disconnected)),
            Err(SetupUiError::SwitchDesktop(VDeskError::Disconnected))
        ));
        let result = prepare_wizard(target(), || Ok(())).unwrap().launch_with(
            |_| {
                Err(DeployError::Receiver {
                    message: "receiver failure".into(),
                    stderr_tail: Vec::new(),
                })
            },
            |_| panic!("terminal must not spawn after a bundle error"),
        );
        assert!(matches!(result, Err(SetupUiError::Deploy(_))));
    }

    #[test]
    fn builds_windows_terminal_and_console_host_argv() {
        let args = wizard_args(target(), false);
        assert!(windows_terminal_supports(&args));
        assert_eq!(
            &args[..10],
            [
                "--distribution",
                "Ubuntu-26.04 Test",
                "--user",
                "desk-user",
                "--cd",
                "~",
                "--exec",
                "python3",
                "-I",
                "-c",
            ]
        );
        let wt_path = Path::new("terminal path/wt.exe");
        let wt = terminal_command(Some(wt_path), &args);
        assert_eq!(wt.get_program(), wt_path.as_os_str());
        let wt_args: Vec<_> = wt.get_args().collect();
        assert_eq!(
            &wt_args[..6],
            [
                "--window",
                "new",
                "new-tab",
                "--title",
                "wsldesk Setup",
                "wsl.exe",
            ]
        );
        let console = terminal_command(None, &args);
        assert_eq!(console.get_program(), "conhost.exe");
        assert_eq!(console.get_args().collect::<Vec<_>>(), &wt_args[5..]);
        assert_eq!(
            wt_args[6..],
            args.iter().map(OsStr::new).collect::<Vec<_>>()
        );

        let mut unusual_distro = target();
        unusual_distro.distro = "Test; new-tab".into();
        let args = wizard_args(unusual_distro, false);
        assert!(!windows_terminal_supports(&args));
        assert_eq!(
            terminal_command(None, &args).get_args().nth(2),
            Some(OsStr::new("Test; new-tab"))
        );
    }

    #[test]
    fn base64_encoding_uses_the_standard_alphabet_and_padding() {
        for (bytes, expected) in [
            (b"".as_slice(), ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff, 0x00], "+/8A"),
        ] {
            assert_eq!(encode_base64(bytes), expected);
        }
    }

    #[test]
    fn root_euid_bootstraps_embedded_wizard_without_a_deployment_path() {
        let mut root_default = target();
        root_default.user = None;
        prepare_wizard(root_default, || Ok(()))
            .unwrap()
            .launch_with(
                |target| {
                    assert_eq!(target.user, None);
                    Err(DeployError::RootEuid)
                },
                |args| {
                    assert_eq!(
                        &args[..4],
                        ["--distribution", "Ubuntu-26.04 Test", "--user", "root"]
                    );
                    assert_eq!(args[11], "embedded");
                    assert!(windows_terminal_supports(args));
                    assert_eq!(args[12], encode_base64(EMBEDDED_WIZARD.as_bytes()));
                    assert_eq!(args.len(), 13);
                    for terminal in [
                        Some(Path::new(
                            r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal\wt.exe",
                        )),
                        None,
                    ] {
                        let command = terminal_command(terminal, args);
                        // Include the executable, one separator and up to two
                        // quotes per argument, and the terminating NUL.
                        let command_line_units = std::iter::once(command.get_program())
                            .chain(command.get_args())
                            .map(|arg| arg.to_str().unwrap().encode_utf16().count() + 3)
                            .sum::<usize>()
                            + 1;
                        assert!(
                            command_line_units < 24_000,
                            "{command_line_units} UTF-16 units"
                        );
                    }
                    assert!(TERMINAL_RUNNER.contains("Press Enter to close..."));
                    Ok(())
                },
            )
            .unwrap();
    }
}
