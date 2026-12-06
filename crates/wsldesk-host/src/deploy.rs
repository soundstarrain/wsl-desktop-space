use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::bundle::{ASSETS, bundle_sha256};
use crate::wsl::{DEPLOY_DIRECTORY, PipeEvent, PipedProcess, WslTarget};

const SYNC_TIMEOUT: Duration = Duration::from_secs(20);

type CommandBuilder = dyn Fn(&WslTarget, &[&str]) -> Command + Send + Sync;

/// Run sync on a worker thread before connecting when agent auto-sync is enabled.
pub struct BundleDeployer {
    command: Box<CommandBuilder>,
}

pub type Deployer = BundleDeployer;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeployOutcome {
    UpToDate,
    Installed,
}

#[derive(Debug)]
pub enum DeployError {
    RootEuid,
    TimedOut {
        stderr_tail: Vec<String>,
    },
    Io {
        operation: &'static str,
        source: io::Error,
        stderr_tail: Vec<String>,
    },
    Receiver {
        message: String,
        stderr_tail: Vec<String>,
    },
}

impl DeployError {
    fn io(operation: &'static str, source: io::Error) -> Self {
        Self::Io {
            operation,
            source,
            stderr_tail: Vec::new(),
        }
    }

    fn receiver(message: impl Into<String>) -> Self {
        Self::Receiver {
            message: message.into(),
            stderr_tail: Vec::new(),
        }
    }

    fn with_tail(mut self, tail: Vec<String>) -> Self {
        match &mut self {
            Self::RootEuid => {}
            Self::TimedOut { stderr_tail }
            | Self::Io { stderr_tail, .. }
            | Self::Receiver { stderr_tail, .. } => *stderr_tail = tail,
        }
        self
    }
}

impl fmt::Display for DeployError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootEuid => formatter.write_str(
                "WSL bundle deployment requires a non-root account (EUID 0 detected). Set wsl.user to the desktop account.",
            ),
            Self::TimedOut { .. } => formatter.write_str("WSL bundle sync timed out after 20 seconds"),
            Self::Io { operation, source, .. } => write!(formatter, "{operation}: {source}"),
            Self::Receiver { message, .. } => write!(formatter, "WSL bundle receiver: {message}"),
        }
    }
}

impl Error for DeployError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl Default for BundleDeployer {
    fn default() -> Self {
        Self::new()
    }
}

impl BundleDeployer {
    pub fn new() -> Self {
        Self::with_command(WslTarget::exec_command)
    }

    /// Receives the target and the receiver argv, beginning with python3.
    pub fn with_command(
        command: impl Fn(&WslTarget, &[&str]) -> Command + Send + Sync + 'static,
    ) -> Self {
        Self {
            command: Box::new(command),
        }
    }

    pub fn build_args(target: &WslTarget) -> Vec<String> {
        target.build_exec_args(&receiver_args())
    }

    pub fn sync(&self, target: &WslTarget) -> Result<DeployOutcome, DeployError> {
        let deadline = Instant::now() + SYNC_TIMEOUT;
        let command = (self.command)(target, &receiver_args());
        let mut process = PipedProcess::spawn(command, thread::current(), write_bundle)
            .map_err(|error| DeployError::io("start WSL bundle receiver", error))?;
        let result = exchange(&mut process, deadline);
        let cleanup = process.finish(result.is_err());
        result
            .and_then(|outcome| {
                cleanup.map_err(|error| DeployError::io("reap WSL bundle receiver", error))?;
                Ok(outcome)
            })
            .map_err(|error| error.with_tail(process.stderr_tail()))
    }
}

fn receiver_args() -> Vec<&'static str> {
    let mut args = vec![
        "python3",
        "-I",
        "-c",
        RECEIVER,
        DEPLOY_DIRECTORY,
        bundle_sha256(),
    ];
    args.extend(ASSETS.iter().map(|asset| asset.path));
    args
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ReceiverStatus {
    Upload,
    UpToDate,
    Installed,
    RootEuid,
    Error { message: String },
}

fn exchange(
    process: &mut PipedProcess<()>,
    deadline: Instant,
) -> Result<DeployOutcome, DeployError> {
    let mut uploading = false;
    let mut write_error = None;
    let outcome = loop {
        let remaining = remaining_time(deadline)?;
        match process.next_event() {
            Some(PipeEvent::Frame(line)) => {
                let status = serde_json::from_slice(&line)
                    .map_err(|_| DeployError::receiver("invalid JSON status on stdout"))?;
                match status {
                    ReceiverStatus::Upload if !uploading => {
                        process
                            .send(())
                            .map_err(|_| DeployError::receiver("upload pipe closed"))?;
                        uploading = true;
                    }
                    ReceiverStatus::UpToDate if !uploading => break DeployOutcome::UpToDate,
                    ReceiverStatus::Installed if uploading => break DeployOutcome::Installed,
                    ReceiverStatus::RootEuid => return Err(DeployError::RootEuid),
                    ReceiverStatus::Error { message } => {
                        return Err(DeployError::receiver(message));
                    }
                    _ => {
                        return Err(DeployError::receiver(
                            "unexpected status during bundle sync",
                        ));
                    }
                }
            }
            Some(PipeEvent::WriteFailed(error)) => {
                write_error = Some(error);
                process.close_input();
            }
            Some(PipeEvent::StdoutClosed) => {
                return Err(match write_error {
                    Some(error) => DeployError::io("upload WSL bundle", error),
                    None => DeployError::receiver("closed stdout before committing the bundle"),
                });
            }
            Some(PipeEvent::ReadFailed(error)) => {
                return Err(DeployError::io("read WSL bundle status", error));
            }
            None => thread::park_timeout(remaining),
        }
    };
    process.close_input();
    loop {
        let remaining = remaining_time(deadline)?;
        let status = process
            .try_wait()
            .map_err(|error| DeployError::io("wait for WSL bundle receiver", error))?;
        if let Some(status) = status {
            return if status.success() {
                Ok(outcome)
            } else {
                Err(DeployError::receiver(format!("exited with {status}")))
            };
        }
        thread::park_timeout(remaining.min(Duration::from_millis(10)));
    }
}

fn remaining_time(deadline: Instant) -> Result<Duration, DeployError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(DeployError::TimedOut {
            stderr_tail: Vec::new(),
        })
    } else {
        Ok(remaining)
    }
}

fn write_bundle(pipe: &mut dyn Write, (): ()) -> io::Result<()> {
    #[derive(Serialize)]
    struct File<'a> {
        path: &'a str,
        contents: &'a str,
    }
    // Buffer serde's small writes so large assets do not issue a syscall per token.
    let mut pipe = io::BufWriter::new(pipe);
    for asset in ASSETS {
        serde_json::to_writer(
            &mut pipe,
            &File {
                path: asset.path,
                contents: asset.contents,
            },
        )?;
        pipe.write_all(b"\n")?;
    }
    pipe.write_all(b"{\"commit\":true}\n")?;
    pipe.flush()
}

const RECEIVER: &str = r#"
import hashlib
import json
import os
import stat
import sys
import tempfile
from contextlib import nullcontext
from pathlib import Path, PurePosixPath


def status(value, **fields):
    frame = json.dumps({"status": value, **fields}, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(frame + b"\n")
    sys.stdout.buffer.flush()


def lock_bundle(parent):
    if os.name != "posix":
        return nullcontext()
    import fcntl
    path = parent / ".wsl-desktop-space.lock"
    lock = os.fdopen(os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600), "r+b")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
    except OSError:
        lock.close()
        raise
    return lock


def relative_path(raw):
    path = PurePosixPath(raw)
    if (path.is_absolute() or not path.parts or ".." in path.parts
            or str(path) != raw or any(c in raw for c in "\\:\0")):
        raise ValueError("invalid POSIX asset path")
    return path


def asset_path(root, relative, create=False):
    directory = root
    for part in relative.parts[:-1]:
        directory /= part
        if directory.is_symlink():
            raise ValueError("bundle asset parent is a symlink")
        if create:
            directory.mkdir(exist_ok=True)
    return directory / relative.name


def mode_for(relative):
    return 0o755 if relative.suffix == ".sh" else 0o644


def digest_tree(root, paths):
    digest = hashlib.sha256()
    for relative in paths:
        path = asset_path(root, relative)
        if path.is_symlink() or not path.is_file():
            raise ValueError("bundle asset is missing or is not a regular file")
        name = relative.as_posix().encode("utf-8")
        digest.update(len(name).to_bytes(8, "big"))
        digest.update(name)
        with path.open("rb") as file:
            info = os.fstat(file.fileno())
            if os.name == "posix" and stat.S_IMODE(info.st_mode) != mode_for(relative):
                raise ValueError("bundle asset permissions did not match")
            digest.update(info.st_size.to_bytes(8, "big"))
            while chunk := file.read(65536):
                digest.update(chunk)
    return digest.hexdigest()


def read_record():
    raw = sys.stdin.buffer.readline()
    if not raw.endswith(b"\n"):
        raise ValueError("bundle upload ended before its commit record")
    return json.loads(raw.decode("utf-8"))


def write_file(path, contents, mode):
    with path.open("xb") as file:
        os.chmod(path, mode)
        file.write(contents)
        file.flush()
        os.fsync(file.fileno())


def sync_directory(directory):
    if os.name == "posix":
        handle = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(handle)
        finally:
            os.close(handle)


def stage_and_publish(install, paths, expected):
    with tempfile.TemporaryDirectory(prefix=".wsl-desktop-space-", dir=install.parent) as tmp:
        stage = Path(tmp)
        for relative in paths:
            record = read_record()
            if (not isinstance(record, dict) or record.keys() != {"path", "contents"}
                    or record["path"] != relative.as_posix()
                    or not isinstance(record["contents"], str)):
                raise ValueError("bundle record does not match the asset whitelist")
            destination = asset_path(stage, relative, create=True)
            write_file(destination, record["contents"].encode("utf-8"), mode_for(relative))
        commit = read_record()
        if not isinstance(commit, dict) or commit.keys() != {"commit"} or commit["commit"] is not True:
            raise ValueError("missing bundle commit record")
        if digest_tree(stage, paths) != expected:
            raise ValueError("staged bundle SHA-256 did not match")

        marker = "version.sha256"
        write_file(stage / marker, expected.encode("ascii") + b"\n", 0o644)
        install.mkdir(exist_ok=True)
        destinations = [asset_path(install, path, create=True) for path in paths]
        directories = {install, install.parent}
        for relative, destination in zip(paths, destinations):
            os.replace(stage / relative, destination)
            directory = destination.parent
            while directory not in directories:
                directories.add(directory)
                directory = directory.parent
        for directory in directories:
            sync_directory(directory)
        os.replace(stage / marker, install / marker)
        sync_directory(install)


def main():
    if os.geteuid() == 0:
        status("root_euid")
        return
    directory, expected, *whitelist = sys.argv[1:]
    if not whitelist or sorted(set(whitelist)) != whitelist:
        raise ValueError("invalid asset whitelist")
    paths = [relative_path(raw) for raw in whitelist]
    install = Path.home() / relative_path(directory)
    install.parent.mkdir(parents=True, exist_ok=True)
    with lock_bundle(install.parent):
        if install.is_symlink():
            raise ValueError("bundle directory is a symlink")
        marker = install / "version.sha256"
        up_to_date = False
        if marker.is_file() and not marker.is_symlink():
            with marker.open("rb") as file:
                matches = file.read(66).strip() == expected.encode("ascii")
            if matches:
                try:
                    up_to_date = digest_tree(install, paths) == expected
                except (OSError, ValueError):
                    pass
        if up_to_date:
            status("up_to_date")
            return
        status("upload")
        stage_and_publish(install, paths, expected)
        status("installed")


try:
    main()
except (OSError, ValueError) as error:
    status("error", message=str(error))
    sys.exit(1)
"#;
