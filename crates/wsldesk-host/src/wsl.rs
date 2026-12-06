use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use wsldesk_core::config::WslConfig;
use wsldesk_core::rpc::{
    MAX_FRAME_BYTES, RpcNotification, RpcRequest, RpcResponse, decode_line, encode_line,
};

use crate::wsl_stderr::StderrDecoder;

pub const DEPLOY_DIRECTORY: &str = ".local/share/wsl-desktop-space";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WslTarget {
    pub distro: String,
    pub user: Option<String>,
}

impl From<&WslConfig> for WslTarget {
    fn from(config: &WslConfig) -> Self {
        Self {
            distro: config.distro.clone(),
            user: config.user.clone(),
        }
    }
}

impl WslTarget {
    pub fn build_exec_args(&self, argv: &[&str]) -> Vec<String> {
        let mut args = vec!["--distribution".into(), self.distro.clone()];
        if let Some(user) = &self.user {
            args.extend(["--user".into(), user.clone()]);
        }
        args.extend(["--cd".into(), "~".into(), "--exec".into()]);
        args.extend(argv.iter().map(|arg| (*arg).into()));
        args
    }

    pub fn build_agent_args(&self) -> Vec<String> {
        let agent_path = format!("{DEPLOY_DIRECTORY}/wsldesk_agent.py");
        self.build_exec_args(&["python3", &agent_path, "--stdio"])
    }

    pub fn exec_command(&self, argv: &[&str]) -> Command {
        wsl_command(self.build_exec_args(argv))
    }

    pub fn agent_command(&self) -> Command {
        wsl_command(self.build_agent_args())
    }
}

fn wsl_command(args: Vec<String>) -> Command {
    let mut command = Command::new("wsl.exe");
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AgentMessage {
    Response(RpcResponse),
    Notification(RpcNotification),
}

/// Blocking stdio primitives. Callers own stderr draining and must keep all
/// blocking operations off the Win32 message-pump thread.
pub struct WslStdioBridge {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    line: Vec<u8>,
}

impl WslStdioBridge {
    pub fn connect(distro: &str) -> io::Result<Self> {
        Self::connect_target(&WslTarget {
            distro: distro.into(),
            user: None,
        })
    }

    pub fn connect_target(target: &WslTarget) -> io::Result<Self> {
        let mut child = spawn_piped(target.agent_command())?;
        let stdin = child.stdin.take().expect("stdin configured as piped");
        let stdout = child.stdout.take().expect("stdout configured as piped");
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            line: Vec::new(),
        })
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn send<P: Serialize>(&mut self, request: &RpcRequest<P>) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "WSL stdin closed"))?;
        let line = encode_line(request).map_err(invalid_data)?;
        stdin.write_all(line.as_bytes())?;
        stdin.flush()
    }

    pub fn receive(&mut self) -> io::Result<Option<AgentMessage>> {
        if !read_frame(&mut self.stdout, &mut self.line)? {
            return Ok(None);
        }
        decode_agent_frame(&self.line).map(Some)
    }

    pub fn close_input(&mut self) {
        drop(self.stdin.take());
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Use only after the shutdown request and EOF grace period have elapsed.
    pub fn terminate(&mut self) -> io::Result<ExitStatus> {
        self.close_input();
        kill_if_running(&mut self.child)?;
        self.child.wait()
    }
}

pub(crate) fn decode_agent_frame(line: &[u8]) -> io::Result<AgentMessage> {
    decode_line(std::str::from_utf8(line).map_err(invalid_data)?).map_err(invalid_data)
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn read_frame(reader: &mut (impl BufRead + ?Sized), line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return if line.is_empty() {
                Ok(false)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stdout closed mid-frame",
                ))
            };
        }
        let newline = bytes.iter().position(|&byte| byte == b'\n');
        let len = newline.map_or(bytes.len(), |index| index + 1);
        let remaining = MAX_FRAME_BYTES - line.len();
        if len > remaining || (len == remaining && newline.is_none()) {
            return Err(invalid_data("stdout frame exceeds 128 KiB"));
        }
        line.extend_from_slice(&bytes[..len]);
        reader.consume(len);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

fn spawn_piped(mut command: Command) -> io::Result<Child> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

fn kill_if_running(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_none()
        && let Err(error) = child.kill()
        && child.try_wait()?.is_none()
    {
        return Err(error);
    }
    Ok(())
}

pub(crate) enum PipeEvent<R> {
    Frame(R),
    StdoutClosed,
    ReadFailed(io::Error),
    WriteFailed(io::Error),
}

/// Owns the child and the three blocking pipes. Workers unpark the controller
/// when a frame, EOF, or write error is available.
pub(crate) struct PipedProcess<W, R = Vec<u8>> {
    child: Option<Child>,
    input: Option<SyncSender<W>>,
    output: Option<Receiver<PipeEvent<R>>>,
    writer: Option<PipeThread>,
    reader: Option<PipeThread>,
    drainer: Option<PipeThread>,
    stderr: Arc<Mutex<StderrDecoder>>,
}

impl<W: Send + 'static> PipedProcess<W> {
    pub(crate) fn spawn(
        command: Command,
        wake: Thread,
        write: impl Fn(&mut dyn Write, W) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn_with_reader(command, wake, 16, write, |reader| {
            let mut line = Vec::new();
            Ok(read_frame(reader, &mut line)?.then_some(line))
        })
    }
}

impl<W: Send + 'static, R: Send + 'static> PipedProcess<W, R> {
    pub(crate) fn spawn_with_reader(
        command: Command,
        wake: Thread,
        queue_capacity: usize,
        write: impl Fn(&mut dyn Write, W) -> io::Result<()> + Send + 'static,
        read: impl Fn(&mut dyn BufRead) -> io::Result<Option<R>> + Send + 'static,
    ) -> io::Result<Self> {
        let mut child = spawn_piped(command)?;
        let stdin = child.stdin.take().expect("stdin configured as piped");
        let stdout = child.stdout.take().expect("stdout configured as piped");
        let stderr = child.stderr.take().expect("stderr configured as piped");
        let (input, writes) = mpsc::sync_channel(queue_capacity);
        let (events, output) = mpsc::sync_channel(queue_capacity);

        let mut process = Self {
            child: Some(child),
            input: Some(input),
            output: Some(output),
            writer: None,
            reader: None,
            drainer: None,
            stderr: Arc::default(),
        };
        let write_events = events.clone();
        let write_wake = wake.clone();
        process.writer = Some(PipeThread::spawn("wsl-stdin", stdin, move |mut pipe| {
            for item in writes {
                if let Err(error) = write(&mut pipe, item).and_then(|()| pipe.flush()) {
                    let _ = write_events.send(PipeEvent::WriteFailed(error));
                    write_wake.unpark();
                    break;
                }
            }
        })?);
        process.reader = Some(PipeThread::spawn("wsl-stdout", stdout, move |pipe| {
            let mut reader = BufReader::new(pipe);
            loop {
                let event = match read(&mut reader) {
                    Ok(Some(frame)) => PipeEvent::Frame(frame),
                    Ok(None) => PipeEvent::StdoutClosed,
                    Err(error) => PipeEvent::ReadFailed(error),
                };
                let terminal = !matches!(event, PipeEvent::Frame(_));
                if events.send(event).is_err() {
                    break;
                }
                wake.unpark();
                if terminal {
                    break;
                }
            }
        })?);
        let tail = Arc::clone(&process.stderr);
        process.drainer = Some(PipeThread::spawn("wsl-stderr", stderr, move |mut pipe| {
            let mut buffer = [0; 8192];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(len) => tail.lock().unwrap().push(&buffer[..len]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            tail.lock().unwrap().finish();
        })?);
        Ok(process)
    }

    pub(crate) fn send(&self, item: W) -> Result<(), TrySendError<W>> {
        match &self.input {
            Some(input) => input.try_send(item),
            None => Err(TrySendError::Disconnected(item)),
        }
    }

    pub(crate) fn next_event(&self) -> Option<PipeEvent<R>> {
        self.output.as_ref()?.try_recv().ok()
    }
}

impl<W, R> PipedProcess<W, R> {
    pub(crate) fn finish_input(&mut self) {
        drop(self.input.take());
    }

    pub(crate) fn close_input(&mut self) {
        if let Some(writer) = &self.writer {
            writer.cancel();
        }
        self.finish_input();
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.as_mut().map_or(Ok(None), Child::try_wait)
    }

    pub(crate) fn stderr_tail(&self) -> Vec<String> {
        self.stderr.lock().unwrap().tail()
    }

    pub(crate) fn finish(&mut self, drain_stderr: bool) -> io::Result<ExitStatus> {
        self.close_input();
        drop(self.output.take());
        if let Some(reader) = &self.reader {
            reader.cancel();
        }
        if drain_stderr && let Some(drainer) = &self.drainer {
            // Stdout can reach EOF just before the final stderr diagnostics.
            let deadline = Instant::now() + Duration::from_millis(25);
            while !drainer.join.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
        }
        if let Some(drainer) = &self.drainer {
            drainer.cancel();
        }
        let mut pipes = [self.writer.take(), self.reader.take(), self.drainer.take()];
        #[cfg(windows)]
        join_pipes(&mut pipes);
        let child = self
            .child
            .as_mut()
            .expect("finish called with a live child handle");
        // On Unix, stopping the peer releases a pipe blocked in read or write.
        kill_if_running(child)?;
        join_pipes(&mut pipes);
        let status = child.wait()?;
        drop(self.child.take());
        Ok(status)
    }
}

impl<W, R> Drop for PipedProcess<W, R> {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.finish(false);
        }
    }
}

struct PipeThread {
    stop: Arc<AtomicBool>,
    join: JoinHandle<()>,
}

impl PipeThread {
    fn spawn<T: Send + 'static>(
        name: &str,
        stream: T,
        run: impl FnOnce(CancelPipe<T>) + Send + 'static,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let pipe = CancelPipe {
            stream,
            stop: Arc::clone(&stop),
        };
        let join = thread::Builder::new()
            .name(name.into())
            .spawn(move || run(pipe))?;
        Ok(Self { stop, join })
    }

    fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(windows)]
        cancel_sync_io(&self.join);
    }
}

fn join_pipes(pipes: &mut [Option<PipeThread>]) {
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        for pipe in pipes.iter_mut() {
            if pipe.as_ref().is_some_and(|pipe| pipe.join.is_finished()) {
                let _ = pipe.take().expect("pipe was just checked").join.join();
            }
        }
        if pipes.iter().all(Option::is_none) || Instant::now() >= deadline {
            break;
        }
        // Cancel again if the first call raced the entry to a synchronous read
        // or write. The stop flag prevents a canceled pipe from being reused.
        for pipe in pipes.iter().flatten() {
            pipe.cancel();
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(windows)]
fn cancel_sync_io(thread: &JoinHandle<()>) {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    // SAFETY: kernel32 exports CancelSynchronousIo with the system ABI,
    // taking a borrowed thread HANDLE and returning a Win32 BOOL. The call
    // below holds the JoinHandle for that pipe-owning thread.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CancelSynchronousIo(thread: RawHandle) -> i32;
    }

    // SAFETY: JoinHandle owns this Win32 thread HANDLE for the entire call.
    // The system ABI takes that HANDLE and returns a BOOL. Only the worker
    // owns and uses the pipe; this call requests cancellation on its thread.
    unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
}

struct CancelPipe<T> {
    stream: T,
    stop: Arc<AtomicBool>,
}

impl<T> CancelPipe<T> {
    fn check_open(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire) {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe canceled"))
        } else {
            Ok(())
        }
    }
}

impl<T: Read> Read for CancelPipe<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check_open()?;
        self.stream.read(buffer)
    }
}

impl<T: Write> Write for CancelPipe<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.check_open()?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_open()?;
        self.stream.flush()
    }
}
