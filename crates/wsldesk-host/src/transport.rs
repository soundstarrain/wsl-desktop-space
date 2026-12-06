use std::io;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, SendError, Sender, TrySendError};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wsldesk_core::rpc::{
    HelloResult, PROTOCOL_VERSION, PingResult, RpcId, RpcNotification, RpcRequest, RpcResponse,
    encode_line, error_code, event, method,
};

use crate::wsl::{AgentMessage, PipeEvent, PipedProcess, WslTarget, decode_agent_frame};

const HELLO_TIMEOUT: Duration = Duration::from_secs(20);
const PING_INTERVAL: Duration = Duration::from_secs(5);
const PING_TIMEOUT: Duration = Duration::from_millis(2500);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);
const EOF_GRACE: Duration = Duration::from_millis(2500);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_PENDING_REQUESTS: usize = 32;
const INTERNAL_ID_PREFIX: &str = "wsldesk-transport/";
const HELLO_ID: &str = "wsldesk-transport/hello";
const SHUTDOWN_ID: &str = "wsldesk-transport/shutdown";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerTag {
    pub session_gen: u64,
    pub display_rev: u64,
}

#[derive(Debug)]
pub struct WorkerCommand {
    pub tag: WorkerTag,
    pub kind: WorkerCommandKind,
}

#[derive(Debug)]
pub enum WorkerCommandKind {
    /// Starts a new generation and performs the hello handshake.
    Connect {
        target: WslTarget,
        session_id: String,
        agent_auto_sync: bool,
    },
    /// Use a non-null ID unique to this connection. String IDs starting with
    /// "wsldesk-transport/" are reserved for hello, heartbeat, and shutdown.
    Request(RpcRequest),
    PauseHeartbeat,
    ResumeHeartbeat,
    /// Sends the shutdown RPC, closes stdin, and allows time for agent cleanup.
    Shutdown,
    /// Closes the pipes and reaps the child immediately.
    Cancel,
}

#[derive(Debug)]
pub struct WorkerEvent {
    pub tag: WorkerTag,
    pub kind: WorkerEventKind,
}

#[derive(Debug)]
pub enum WorkerEventKind {
    Connected(HelloResult),
    Reply(RpcResponse),
    Notification(RpcNotification),
    RequestFailed { id: RpcId, error: RequestFailure },
    Failed(TransportFailure),
    Stopped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestFailure {
    NotReady,
    Busy,
    InvalidRequest(String),
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportFailureKind {
    Spawn,
    Stdin,
    Stdout,
    Eof,
    Handshake,
    VersionMismatch,
    Heartbeat,
    Cleanup,
}

#[derive(Debug)]
pub struct TransportFailure {
    pub kind: TransportFailureKind,
    pub message: String,
    pub stderr_tail: Vec<String>,
}

impl TransportFailure {
    fn new(kind: TransportFailureKind, message: impl ToString) -> Self {
        Self {
            kind,
            message: message.to_string(),
            stderr_tail: Vec::new(),
        }
    }
}

pub type WakeCallback = Box<dyn Fn() + Send + Sync>;

/// A supervisor and session-scoped pipe threads. The optional wake callback
/// runs after each queued event and should return promptly, for example after
/// posting WM_APP_WORKER_EVENT. Commands and events can be used on the STA.
pub struct TransportWorker {
    commands: WorkerSender,
    events: Receiver<WorkerEvent>,
    supervisor: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct WorkerSender {
    sender: Sender<SupervisorMessage>,
    thread: Thread,
}

enum SupervisorMessage {
    Command(WorkerCommand),
    Exit,
}

impl WorkerSender {
    pub fn send(&self, command: WorkerCommand) -> Result<(), SendError<WorkerCommand>> {
        match self.sender.send(SupervisorMessage::Command(command)) {
            Ok(()) => {
                self.thread.unpark();
                Ok(())
            }
            Err(SendError(SupervisorMessage::Command(command))) => Err(SendError(command)),
            Err(SendError(SupervisorMessage::Exit)) => unreachable!("sent a worker command"),
        }
    }
}

impl TransportWorker {
    pub fn spawn(wake: Option<WakeCallback>) -> io::Result<Self> {
        Self::spawn_with_command(WslTarget::agent_command, wake)
    }

    pub fn spawn_with_command(
        build: impl Fn(&WslTarget) -> Command + Send + 'static,
        wake: Option<WakeCallback>,
    ) -> io::Result<Self> {
        let (sender, commands) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        let supervisor = thread::Builder::new()
            .name("wsl-supervisor".into())
            .spawn(move || supervise(build, commands, Publisher { events, wake }))?;
        Ok(Self {
            commands: WorkerSender {
                sender,
                thread: supervisor.thread().clone(),
            },
            events: receiver,
            supervisor: Some(supervisor),
        })
    }

    pub fn commands(&self) -> WorkerSender {
        self.commands.clone()
    }

    pub fn send(&self, command: WorkerCommand) -> Result<(), SendError<WorkerCommand>> {
        self.commands.send(command)
    }

    pub fn events(&self) -> &Receiver<WorkerEvent> {
        &self.events
    }

    /// Cancels an active child and waits for the supervisor. Call from a
    /// background thread when the message pump must continue running.
    pub fn join(mut self) -> thread::Result<()> {
        self.request_exit();
        self.supervisor.take().map_or(Ok(()), JoinHandle::join)
    }

    fn request_exit(&self) {
        let _ = self.commands.sender.send(SupervisorMessage::Exit);
        self.commands.thread.unpark();
    }
}

impl Drop for TransportWorker {
    fn drop(&mut self) {
        if self.supervisor.is_some() {
            self.request_exit();
        }
    }
}

struct Publisher {
    events: Sender<WorkerEvent>,
    wake: Option<WakeCallback>,
}

impl Publisher {
    fn emit(&self, tag: WorkerTag, kind: WorkerEventKind) {
        if self.events.send(WorkerEvent { tag, kind }).is_ok()
            && let Some(wake) = &self.wake
        {
            wake();
        }
    }
}

fn supervise(
    build: impl Fn(&WslTarget) -> Command,
    commands: Receiver<SupervisorMessage>,
    events: Publisher,
) {
    let mut active: Option<Session> = None;
    let mut latest_generation = None;
    loop {
        let mut more_commands = true;
        for _ in 0..32 {
            let command = match commands.try_recv() {
                Ok(SupervisorMessage::Command(command)) => command,
                Ok(SupervisorMessage::Exit) | Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => {
                    more_commands = false;
                    break;
                }
            };
            let tag = command.tag;
            match command.kind {
                WorkerCommandKind::Connect {
                    target,
                    session_id,
                    agent_auto_sync,
                } => {
                    if latest_generation.is_some_and(|latest| latest >= tag.session_gen) {
                        continue;
                    }
                    latest_generation = Some(tag.session_gen);
                    end_session(&mut active, &events, None);
                    match Session::connect(tag, build(&target), session_id, agent_auto_sync) {
                        Ok(session) => active = Some(session),
                        Err(failure) => events.emit(tag, WorkerEventKind::Failed(failure)),
                    }
                }
                kind => {
                    if let Some(session) = &mut active
                        && session.tag.session_gen == tag.session_gen
                    {
                        session.tag.display_rev = session.tag.display_rev.max(tag.display_rev);
                        match session.command(WorkerCommand { tag, kind }, &events) {
                            Ok(true) => end_session(&mut active, &events, None),
                            Ok(false) => {}
                            Err(failure) => end_session(&mut active, &events, Some(failure)),
                        }
                    }
                }
            }
        }
        if let Some(session) = &mut active {
            match session.poll(&events) {
                Ok(Poll::More) => continue,
                Ok(Poll::Stopped) => end_session(&mut active, &events, None),
                Ok(Poll::Waiting(deadline)) if !more_commands => {
                    if let Some(deadline) = deadline {
                        thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                    } else {
                        thread::park();
                    }
                }
                Ok(Poll::Waiting(_)) => {}
                Err(failure) => end_session(&mut active, &events, Some(failure)),
            }
        } else if !more_commands {
            thread::park();
        }
    }
}

fn end_session(
    active: &mut Option<Session>,
    events: &Publisher,
    failure: Option<TransportFailure>,
) {
    if let Some(mut session) = active.take() {
        let cleanup = session.process.finish(failure.is_some());
        let failure = failure.or_else(|| {
            cleanup
                .err()
                .map(|error| TransportFailure::new(TransportFailureKind::Cleanup, error))
        });
        let kind = match failure {
            Some(mut failure) => {
                failure.stderr_tail = session.process.stderr_tail();
                WorkerEventKind::Failed(failure)
            }
            None => WorkerEventKind::Stopped,
        };
        events.emit(session.tag, kind);
    }
}

struct Session {
    tag: WorkerTag,
    process: PipedProcess<String>,
    phase: Phase,
    agent_auto_sync: bool,
    pending: Vec<Pending>,
    heartbeat: Heartbeat,
}

enum Phase {
    Hello {
        session_id: String,
        deadline: Instant,
    },
    Ready,
    Shutdown {
        deadline: Instant,
    },
    Draining {
        deadline: Instant,
    },
}

enum Poll {
    Waiting(Option<Instant>),
    More,
    Stopped,
}

struct Pending {
    id: RpcId,
    tag: WorkerTag,
    deadline: Instant,
}

impl Session {
    fn connect(
        tag: WorkerTag,
        command: Command,
        session_id: String,
        agent_auto_sync: bool,
    ) -> Result<Self, TransportFailure> {
        let deadline = Instant::now() + HELLO_TIMEOUT;
        if session_id.trim().is_empty() {
            return Err(TransportFailure::new(
                TransportFailureKind::Handshake,
                "hello requires a nonempty session_id",
            ));
        }
        let hello = RpcRequest::new(
            RpcId::String(HELLO_ID.into()),
            method::HELLO,
            json!({"protocol_version": PROTOCOL_VERSION, "session_id": session_id}),
        );
        let wire = encode_line(&hello)
            .map_err(|error| TransportFailure::new(TransportFailureKind::Handshake, error))?;
        let process = PipedProcess::spawn(command, thread::current(), |pipe, line: String| {
            pipe.write_all(line.as_bytes())
        })
        .map_err(|error| TransportFailure::new(TransportFailureKind::Spawn, error))?;
        process.send(wire).map_err(|_| stdin_closed())?;
        Ok(Self {
            tag,
            process,
            phase: Phase::Hello {
                session_id,
                deadline,
            },
            agent_auto_sync,
            pending: Vec::new(),
            heartbeat: Heartbeat::default(),
        })
    }

    fn command(
        &mut self,
        command: WorkerCommand,
        events: &Publisher,
    ) -> Result<bool, TransportFailure> {
        match command.kind {
            WorkerCommandKind::Cancel => return Ok(true),
            WorkerCommandKind::PauseHeartbeat => self.heartbeat.pause(),
            WorkerCommandKind::ResumeHeartbeat => self.heartbeat.resume(Instant::now()),
            WorkerCommandKind::Shutdown => self.shutdown()?,
            WorkerCommandKind::Request(request) => self.request(command.tag, request, events)?,
            WorkerCommandKind::Connect { .. } => unreachable!("connection handled by supervisor"),
        }
        Ok(false)
    }

    fn request(
        &mut self,
        tag: WorkerTag,
        request: RpcRequest,
        events: &Publisher,
    ) -> Result<(), TransportFailure> {
        let error = if !matches!(self.phase, Phase::Ready) {
            RequestFailure::NotReady
        } else if self.pending.len() >= MAX_PENDING_REQUESTS {
            RequestFailure::Busy
        } else if request.id == RpcId::Null
            || matches!(&request.id, RpcId::String(id) if id.starts_with(INTERNAL_ID_PREFIX))
            || self.pending.iter().any(|pending| pending.id == request.id)
        {
            RequestFailure::InvalidRequest("RPC ID must be unique and not reserved".into())
        } else if matches!(request.method.as_str(), method::HELLO | method::SHUTDOWN) {
            RequestFailure::InvalidRequest("use the worker Connect or Shutdown command".into())
        } else {
            match encode_line(&request) {
                Ok(wire) => match self.process.send(wire) {
                    Ok(()) => {
                        self.pending.push(Pending {
                            tag,
                            id: request.id,
                            deadline: Instant::now() + request_timeout(&request.method),
                        });
                        return Ok(());
                    }
                    Err(TrySendError::Full(_)) => RequestFailure::Busy,
                    Err(TrySendError::Disconnected(_)) => return Err(stdin_closed()),
                },
                Err(error) => RequestFailure::InvalidRequest(error.to_string()),
            }
        };
        events.emit(
            tag,
            WorkerEventKind::RequestFailed {
                id: request.id,
                error,
            },
        );
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), TransportFailure> {
        match self.phase {
            Phase::Ready => {
                self.heartbeat.pause();
                if self.send_internal(SHUTDOWN_ID, method::SHUTDOWN)? {
                    self.phase = Phase::Shutdown {
                        deadline: Instant::now() + SHUTDOWN_TIMEOUT,
                    };
                } else {
                    self.begin_drain();
                }
            }
            Phase::Hello { .. } => self.begin_drain(),
            Phase::Shutdown { .. } | Phase::Draining { .. } => {}
        }
        Ok(())
    }

    fn begin_drain(&mut self) {
        self.process.close_input();
        self.phase = Phase::Draining {
            deadline: Instant::now() + EOF_GRACE,
        };
    }

    fn poll(&mut self, events: &Publisher) -> Result<Poll, TransportFailure> {
        let mut more_output = true;
        for _ in 0..16 {
            let Some(pipe_event) = self.process.next_event() else {
                more_output = false;
                break;
            };
            match pipe_event {
                PipeEvent::Frame(line) => {
                    let message = decode_agent_frame(&line).map_err(|error| {
                        TransportFailure::new(TransportFailureKind::Stdout, error)
                    })?;
                    self.message(message, events)?;
                }
                PipeEvent::StdoutClosed if matches!(self.phase, Phase::Draining { .. }) => {}
                PipeEvent::StdoutClosed if matches!(self.phase, Phase::Shutdown { .. }) => {
                    self.begin_drain();
                }
                PipeEvent::StdoutClosed => {
                    return Err(TransportFailure::new(
                        TransportFailureKind::Eof,
                        "WSL agent stdout reached EOF",
                    ));
                }
                PipeEvent::ReadFailed(error) => {
                    return Err(TransportFailure::new(TransportFailureKind::Stdout, error));
                }
                PipeEvent::WriteFailed(_) if matches!(self.phase, Phase::Draining { .. }) => {}
                PipeEvent::WriteFailed(error) => {
                    return Err(TransportFailure::new(TransportFailureKind::Stdin, error));
                }
            }
        }
        let now = Instant::now();
        let mut deadline = match self.phase {
            Phase::Hello { deadline, .. } => {
                if now >= deadline {
                    return Err(TransportFailure::new(
                        TransportFailureKind::Handshake,
                        "WSL agent hello timed out after 20 seconds",
                    ));
                }
                Some(deadline)
            }
            Phase::Ready => self.heartbeat_tick(now)?,
            Phase::Shutdown { deadline } if now < deadline => Some(deadline),
            Phase::Shutdown { .. } => {
                self.begin_drain();
                Some(now)
            }
            Phase::Draining { deadline } => {
                let status = self
                    .process
                    .try_wait()
                    .map_err(|error| TransportFailure::new(TransportFailureKind::Cleanup, error))?;
                if status.is_some() || now >= deadline {
                    return Ok(Poll::Stopped);
                }
                Some(deadline.min(now + EXIT_POLL_INTERVAL))
            }
        };
        self.pending.retain(|pending| {
            if pending.deadline <= now {
                events.emit(
                    pending.tag,
                    WorkerEventKind::RequestFailed {
                        id: pending.id.clone(),
                        error: RequestFailure::TimedOut,
                    },
                );
                false
            } else {
                deadline = Some(deadline.map_or(pending.deadline, |at| at.min(pending.deadline)));
                true
            }
        });
        if more_output {
            Ok(Poll::More)
        } else {
            Ok(Poll::Waiting(deadline))
        }
    }

    fn message(
        &mut self,
        message: AgentMessage,
        events: &Publisher,
    ) -> Result<(), TransportFailure> {
        match message {
            AgentMessage::Response(reply) => self.reply(reply, events)?,
            AgentMessage::Notification(notification) if matches!(self.phase, Phase::Ready) => {
                if matches!(
                    notification.method.as_str(),
                    event::PHASE_PROGRESS
                        | event::COMPOSITOR_SPAWNED
                        | event::SESSION_READY
                        | event::CLIPBOARD_STATUS
                        | event::COMPOSITOR_EXITED
                ) {
                    let mut tag = self.tag;
                    if notification.method == event::SESSION_READY
                        && let Some(rev) = notification
                            .params
                            .as_ref()
                            .and_then(|params| params.get("display_revision"))
                            .and_then(Value::as_u64)
                    {
                        tag.display_rev = rev;
                    }
                    events.emit(tag, WorkerEventKind::Notification(notification));
                }
            }
            AgentMessage::Notification(_) => {}
        }
        Ok(())
    }

    fn reply(&mut self, reply: RpcResponse, events: &Publisher) -> Result<(), TransportFailure> {
        let id = match &reply {
            RpcResponse::Success { id, .. } | RpcResponse::Failure { id, .. } => id,
        };
        if let Phase::Hello { session_id, .. } = &self.phase
            && matches!(id, RpcId::String(id) if id == HELLO_ID)
        {
            let hello = check_hello(reply, session_id, self.agent_auto_sync)?;
            self.phase = Phase::Ready;
            if !self.heartbeat.paused {
                self.heartbeat.next = Some(Instant::now() + PING_INTERVAL);
            }
            events.emit(self.tag, WorkerEventKind::Connected(hello));
        } else if matches!(self.phase, Phase::Shutdown { .. })
            && matches!(id, RpcId::String(id) if id == SHUTDOWN_ID)
        {
            self.begin_drain();
        } else if self
            .heartbeat
            .outstanding
            .as_ref()
            .is_some_and(|(ping_id, _)| ping_id == id)
        {
            let alive = matches!(reply, RpcResponse::Success { result, .. }
                if serde_json::from_value::<PingResult>(result.clone()).is_ok_and(|ping| ping.alive));
            self.heartbeat.outstanding = None;
            if alive {
                self.heartbeat.failures = 0;
            } else {
                self.heartbeat.miss()?;
            }
        } else if let Some(index) = self.pending.iter().position(|pending| &pending.id == id) {
            let pending = self.pending.swap_remove(index);
            events.emit(pending.tag, WorkerEventKind::Reply(reply));
        }
        Ok(())
    }

    fn heartbeat_tick(&mut self, now: Instant) -> Result<Option<Instant>, TransportFailure> {
        if self
            .heartbeat
            .outstanding
            .as_ref()
            .is_some_and(|(_, deadline)| now >= *deadline)
        {
            self.heartbeat.outstanding = None;
            self.heartbeat.miss()?;
        }
        if self.heartbeat.next.is_some_and(|next| now >= next) {
            self.heartbeat.sequence += 1;
            let id = format!("{INTERNAL_ID_PREFIX}ping/{}", self.heartbeat.sequence);
            self.heartbeat.next = Some(now + PING_INTERVAL);
            if self.send_internal(&id, method::PING)? {
                self.heartbeat.outstanding = Some((RpcId::String(id), now + PING_TIMEOUT));
            } else {
                self.heartbeat.miss()?;
            }
        }
        Ok(self
            .heartbeat
            .outstanding
            .as_ref()
            .map(|(_, deadline)| *deadline)
            .or(self.heartbeat.next))
    }

    fn send_internal(&self, id: &str, method: &str) -> Result<bool, TransportFailure> {
        let wire = encode_line(&RpcRequest::without_params(
            RpcId::String(id.into()),
            method,
        ))
        .map_err(|error| TransportFailure::new(TransportFailureKind::Stdin, error))?;
        match self.process.send(wire) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Disconnected(_)) => Err(stdin_closed()),
        }
    }
}

#[derive(Default)]
struct Heartbeat {
    paused: bool,
    next: Option<Instant>,
    outstanding: Option<(RpcId, Instant)>,
    failures: u8,
    sequence: u64,
}

impl Heartbeat {
    fn pause(&mut self) {
        self.paused = true;
        self.next = None;
        self.outstanding = None;
        self.failures = 0;
    }

    fn resume(&mut self, now: Instant) {
        self.pause();
        self.paused = false;
        self.next = Some(now);
    }

    fn miss(&mut self) -> Result<(), TransportFailure> {
        self.failures += 1;
        if self.failures >= 2 {
            Err(TransportFailure::new(
                TransportFailureKind::Heartbeat,
                "WSL agent failed two consecutive heartbeat pings",
            ))
        } else {
            Ok(())
        }
    }
}

fn stdin_closed() -> TransportFailure {
    TransportFailure::new(TransportFailureKind::Stdin, "WSL agent stdin closed")
}

fn request_timeout(method: &str) -> Duration {
    match method {
        method::PREFLIGHT | method::START_SESSION => Duration::from_secs(25),
        method::PING => PING_TIMEOUT,
        _ => Duration::from_secs(8),
    }
}

fn check_hello(
    reply: RpcResponse,
    session_id: &str,
    agent_auto_sync: bool,
) -> Result<HelloResult, TransportFailure> {
    let result = match reply {
        RpcResponse::Success { result, .. } => result,
        RpcResponse::Failure { error, .. } if error.code == error_code::VERSION_MISMATCH => {
            let supported = error
                .data
                .as_ref()
                .and_then(|value| value.get("supported"))
                .and_then(Value::as_u64);
            return Err(version_mismatch(supported, agent_auto_sync));
        }
        RpcResponse::Failure { error, .. } => {
            return Err(TransportFailure::new(
                TransportFailureKind::Handshake,
                format!("WSL agent rejected hello (RPC error {})", error.code),
            ));
        }
    };
    if let Some(version) = result.get("protocol_version").and_then(Value::as_u64)
        && version != u64::from(PROTOCOL_VERSION)
    {
        return Err(version_mismatch(Some(version), agent_auto_sync));
    }
    let hello: HelloResult = serde_json::from_value(result).map_err(|_| {
        TransportFailure::new(
            TransportFailureKind::Handshake,
            "invalid WSL agent hello result",
        )
    })?;
    if hello.session_id != session_id {
        return Err(TransportFailure::new(
            TransportFailureKind::Handshake,
            "WSL agent hello returned a different session_id",
        ));
    }
    Ok(hello)
}

fn version_mismatch(supported: Option<u64>, agent_auto_sync: bool) -> TransportFailure {
    let version = supported.map_or_else(String::new, |version| {
        format!(" (agent supports v{version})")
    });
    let remedy = if agent_auto_sync {
        "Check that the bundle and agent launch use the same WSL distro and user."
    } else {
        "Enable wsl.agent_auto_sync or update the agent bundle for the selected WSL user."
    };
    TransportFailure::new(
        TransportFailureKind::VersionMismatch,
        format!(
            "WSL agent protocol version mismatch{version}. This host requires v{PROTOCOL_VERSION}. {remedy}"
        ),
    )
}
