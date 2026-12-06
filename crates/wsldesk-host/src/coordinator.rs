use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;
use wsldesk_core::config::{
    ClipboardConfig, ClipboardFallback, Config, ExclusivityMode, InputMode, WslProfile,
};
use wsldesk_core::lifecycle::{LifecycleEvent as Lifecycle, LifecycleState as State, StateMachine};
use wsldesk_core::rpc::{
    ActivateShortcutParams, AltTabRoute, ClipboardBridgeStatus, ClipboardStatus, CompositorExited,
    CompositorSpawned, DisplayMetrics, ExitReason, PhaseProgress, PingResult, PreflightParams,
    PreflightResult, RpcError, RpcId, RpcNotification, RpcRequest, RpcResponse, SessionInput,
    SessionReady, StartSessionParams, StartSessionResult, SuperKeyRoute, UpdateDisplayParams,
    UpdateDisplayResult, error_code, event, method,
};
use wsldesk_vdesk::{Direction, WindowHandle};
use wsldesk_win32::display::MonitorMetrics;
use wsldesk_win32::input::KeyAction;
use wsldesk_win32::splash::{SplashAction, SplashErrorDetails, SplashStatus, SplashViewModel};
use wsldesk_win32::tray::{TrayAction, TrayIcon, TrayMenu, TrayMenuItem};
use wsldesk_win32::window::{GeometryDebounce, RailCapture, RailCaptureState, WindowIdentity};

use crate::single_instance::RemoteCommand;
use crate::transport::{WorkerCommand, WorkerCommandKind, WorkerEvent, WorkerEventKind, WorkerTag};
use crate::wsl::WslTarget;

const COMPOSITOR_TIMEOUT: Duration = Duration::from_secs(20);
const STARTUP_CAPTURE_TIMEOUT: Duration = Duration::from_secs(45);
const CAPTURE_RESCAN: Duration = Duration::from_millis(250);
const DISPLAY_DEBOUNCE: Duration = Duration::from_millis(150);
const EXCLUSIVITY_DEBOUNCE: Duration = Duration::from_millis(150);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const SHELL_ATTEMPTS: u8 = 10;
const TRAY_SYNC_RETRIES: u8 = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerKind {
    GeometryDebounce,
    CaptureRescan,
    RecoveryRetry,
    ExplorerReconnect,
    TrayRetry,
    DisplayDebounce,
    ExclusivitySweep,
    Heartbeat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimerTicket {
    pub kind: TimerKind,
    pub session_gen: u64,
    pub shell_gen: u64,
    serial: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Focus {
    pub linux_desktop_active: bool,
    pub foreground: Option<WindowHandle>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardCapture {
    pub session_gen: u64,
    pub shell_gen: u64,
    pub rail: Option<WindowIdentity>,
    pub input: SessionInput,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopSwitch {
    Toggle,
    Linux,
    Windows,
    Adjacent(Direction),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenPath {
    Logs,
    Config,
}

#[derive(Debug)]
pub enum HostEvent {
    Initialized(Focus),
    Command(RemoteCommand),
    Tray(TrayAction),
    Splash(SplashAction),
    SessionNonce {
        session_gen: u64,
        nonce: Uuid,
    },
    BundleSynced {
        session_gen: u64,
        result: Result<(), SplashErrorDetails>,
    },
    Worker(WorkerEvent),
    ClipboardStatus {
        session_gen: u64,
        status: ClipboardStatus,
        terminal: bool,
    },
    Timer(TimerTicket),
    TaskbarCreated,
    ComDisconnected,
    ShellReconnected {
        shell_gen: u64,
        result: Result<Focus, String>,
    },
    TraySyncFailed {
        shell_gen: u64,
        error: String,
    },
    FocusObserved {
        session_gen: u64,
        shell_gen: u64,
        reported: Option<WindowHandle>,
        actual: Focus,
    },
    DesktopSwitchSkipped,
    RailCaptured {
        session_gen: u64,
        shell_gen: u64,
        window_token: String,
        identity: WindowIdentity,
    },
    RailLost {
        session_gen: u64,
        identity: WindowIdentity,
    },
    RailMoved {
        session_gen: u64,
        identity: WindowIdentity,
    },
    RailGeometry {
        session_gen: u64,
        shell_gen: u64,
        display_rev: u64,
        identity: WindowIdentity,
        matches: bool,
    },
    WindowActivity,
    KeyAction {
        capture: KeyboardCapture,
        action: KeyAction,
    },
    KeyboardLost(KeyboardCapture),
    DisplayChanged,
    MonitorRefreshed {
        ticket: TimerTicket,
        monitor: MonitorMetrics,
    },
    Suspended,
    Resumed,
    DistroTerminated,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SplashPresentation {
    pub view: SplashViewModel,
    pub visible: bool,
    pub covered: bool,
}

#[derive(Debug)]
pub enum HostEffect {
    AllocateNonce(u64),
    PersistSession(Option<String>),
    SyncBundle {
        session_gen: u64,
        target: WslTarget,
    },
    Worker(WorkerCommand),
    StartClipboard {
        session_gen: u64,
        target: WslTarget,
        uid: Option<u32>,
        wayland_display: String,
        window_token: String,
    },
    StopClipboard,
    ReportClipboardStatus(ClipboardStatus),
    ArmTimer {
        ticket: TimerTicket,
        deadline: Instant,
    },
    CancelTimer(TimerKind),
    DisconnectShell(u64),
    ReconnectShell(u64),
    SyncTray(u64),
    SwitchDesktop(DesktopSwitch),
    ObserveFocus,
    ActivateRail(WindowIdentity),
    ProbeRail {
        session_gen: u64,
        shell_gen: u64,
        window_token: String,
    },
    ReleaseRail,
    RefreshMonitor(TimerTicket),
    PlaceWindows(MonitorMetrics),
    ReadRailGeometry {
        identity: WindowIdentity,
        tag: WorkerTag,
        shell_gen: u64,
    },
    CorrectRailGeometry(WindowIdentity),
    SweepWindows,
    SetKeyboard(Option<KeyboardCapture>),
    RenderTray(TrayMenu),
    RenderSplash(SplashPresentation),
    Open(OpenPath),
    LaunchWizard,
    TerminateDistro(WslTarget),
    Warn(String),
    FinishExit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    AwaitNonce,
    Deploying,
    Connecting,
    Preflight,
    Starting,
    Accepted,
    Reaping,
    Reaped,
}

struct Session {
    token: String,
    stage: Stage,
    capture: Option<RailCapture>,
    ready: Option<SessionInput>,
    uid: Option<u32>,
    wayland_display: Option<String>,
    compositor_deadline: Option<Instant>,
    ready_deadline: Option<Instant>,
    requested_display: Option<DisplayMetrics>,
    pending_ping: Option<RpcId>,
    heartbeat_failures: u8,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            token: String::new(),
            stage: Stage::AwaitNonce,
            capture: None,
            ready: None,
            uid: None,
            wayland_display: None,
            compositor_deadline: None,
            ready_deadline: None,
            requested_display: None,
            pending_ping: None,
            heartbeat_failures: 0,
        }
    }
}

/// Consumes observations and produces ordered instructions. Clock reads, GUID
/// allocation, process lifetime, and all native calls belong to the executor.
pub struct HostCoordinator {
    config: Config,
    machine: StateMachine,
    session: Option<Session>,
    session_gen: u64,
    shell_gen: u64,
    display_rev: u64,
    shell_connected: bool,
    reconnect_attempts: u8,
    tray_sync_retries: u8,
    shell_error: Option<String>,
    suspended: bool,
    capture_paused_at: Option<Instant>,
    capture_pause_total: Duration,
    restart_after_stop: bool,
    terminate_after_stop: bool,
    terminating: bool,
    linux_active: bool,
    keep_session_on_windows: bool,
    rail_foreground: bool,
    keyboard: Option<KeyboardCapture>,
    monitor: MonitorMetrics,
    geometry: GeometryDebounce,
    timers: [Option<(TimerTicket, Instant)>; ALL_TIMERS.len()],
    monitor_query: Option<TimerTicket>,
    serial: u64,
    progress: PhaseProgress,
    failure: Option<SplashErrorDetails>,
    clipboard_degraded: bool,
    tray: Option<TrayMenu>,
    splash: Option<SplashPresentation>,
}

impl HostCoordinator {
    pub fn new(config: Config, monitor: MonitorMetrics) -> Self {
        let mut lifecycle = config.lifecycle;
        lifecycle.max_restarts_per_minute = lifecycle.max_restarts_per_minute.min(2);
        // The coordinator applies the background policy per desktop switch.
        lifecycle.keep_alive_in_background = true;
        Self {
            config,
            machine: StateMachine::new(lifecycle),
            session: None,
            session_gen: 0,
            shell_gen: 0,
            display_rev: 0,
            shell_connected: true,
            reconnect_attempts: 0,
            tray_sync_retries: 0,
            shell_error: None,
            suspended: false,
            capture_paused_at: None,
            capture_pause_total: Duration::ZERO,
            restart_after_stop: false,
            terminate_after_stop: false,
            terminating: false,
            linux_active: false,
            keep_session_on_windows: false,
            rail_foreground: false,
            keyboard: None,
            monitor,
            geometry: GeometryDebounce::default(),
            timers: [None; ALL_TIMERS.len()],
            monitor_query: None,
            serial: 0,
            progress: progress("", "checking_env", "Preparing WSL"),
            failure: None,
            clipboard_degraded: false,
            tray: None,
            splash: None,
        }
    }

    pub fn state(&self) -> State {
        self.machine.state()
    }

    pub fn session_gen(&self) -> u64 {
        self.session_gen
    }

    pub fn shell_gen(&self) -> u64 {
        self.shell_gen
    }

    pub fn display_rev(&self) -> u64 {
        self.display_rev
    }

    pub fn tray_menu(&self) -> TrayMenu {
        let (status, icon) = if let Some(error) = &self.shell_error {
            (error.as_str(), TrayIcon::Error)
        } else if !self.shell_connected {
            ("Reconnecting to Explorer", TrayIcon::Starting)
        } else {
            match self.state() {
                State::Initializing | State::ReadyIdle => ("Ready", TrayIcon::Idle),
                State::DetachedManual => ("Stopped", TrayIcon::Idle),
                State::StartingSession | State::WaitingWindow => ("Starting", TrayIcon::Starting),
                State::RunningActive | State::RunningBackground if self.rail().is_none() => {
                    ("Reconnecting to Plasma window", TrayIcon::Starting)
                }
                State::RunningActive | State::RunningBackground => ("Running", TrayIcon::Running),
                State::Stopping | State::Exited => ("Stopping", TrayIcon::Idle),
                State::Recovering => ("Recovering", TrayIcon::Starting),
                State::PreflightBlocked => ("Setup required", TrayIcon::Error),
                State::ErrorOverlay => ("Session error", TrayIcon::Error),
            }
        };
        let status = format!(
            "{} · {} · {status}{}",
            self.config.wsl.distro,
            profile_name(self.config.wsl.profile),
            if self.clipboard_degraded && icon == TrayIcon::Running {
                " · clipboard degraded"
            } else {
                ""
            }
        );
        let stopping = matches!(
            self.state(),
            State::Initializing | State::Stopping | State::Exited
        );
        let live = self.session.is_some() && !stopping;
        let switch_label = if self.linux_active {
            "Return to Windows"
        } else {
            "Switch to Linux"
        };
        let item = |label: &str, action, enabled| TrayMenuItem::Action {
            label: label.into(),
            action,
            enabled,
            checked: None,
        };
        TrayMenu {
            status,
            icon,
            items: vec![
                item(
                    switch_label,
                    TrayAction::ToggleDesktop,
                    self.shell_connected && !stopping,
                ),
                item(
                    "Start Linux desktop",
                    TrayAction::StartSession,
                    !live && !stopping,
                ),
                item("Restart Linux desktop", TrayAction::RestartSession, live),
                item("Stop Linux desktop", TrayAction::StopSession, live),
                TrayMenuItem::Separator,
                item(
                    "Run setup wizard",
                    TrayAction::RunEnvironmentWizard,
                    self.shell_connected && !stopping,
                ),
                item("Open configuration", TrayAction::OpenConfig, true),
                item("Open logs", TrayAction::OpenLogs, true),
                TrayMenuItem::Separator,
                item("Exit", TrayAction::Exit, true),
            ],
        }
    }

    pub fn on_event(&mut self, event: HostEvent, now: Instant) -> Vec<HostEffect> {
        let mut effects = Vec::new();
        if self.state() == State::Exited {
            return effects;
        }
        let active_rail = self.active_rail();
        match event {
            HostEvent::Initialized(focus) if self.state() == State::Initializing => {
                self.linux_active = focus.linux_desktop_active;
                effects.push(HostEffect::SyncTray(self.shell_gen));
                self.transition(Lifecycle::Initialized, now, &mut effects);
            }
            HostEvent::Command(command) => self.command(command, now, &mut effects),
            HostEvent::Tray(action) => self.tray_action(action, now, &mut effects),
            HostEvent::Splash(action) => self.splash_action(action, now, &mut effects),
            HostEvent::SessionNonce { session_gen, nonce } if session_gen == self.session_gen => {
                self.allocate(nonce, &mut effects);
            }
            HostEvent::BundleSynced {
                session_gen,
                result,
            } if session_gen == self.session_gen => {
                self.bundle_synced(result, now, &mut effects);
            }
            HostEvent::Worker(event) if event.tag.session_gen == self.session_gen => {
                self.worker_event(event, now, &mut effects);
            }
            HostEvent::ClipboardStatus {
                session_gen,
                status,
                terminal,
            } if session_gen == self.session_gen
                && self.has_stage(Stage::Accepted)
                && self.native_clipboard_enabled()
                && status.window_token == self.token() =>
            {
                self.record_clipboard_status(status, &mut effects);
                if terminal {
                    effects.push(HostEffect::StopClipboard);
                }
            }
            HostEvent::Timer(ticket) => self.timer(ticket, now, &mut effects),
            HostEvent::TaskbarCreated => self.disconnect_shell(now, &mut effects),
            HostEvent::ComDisconnected if self.shell_connected => {
                self.disconnect_shell(now, &mut effects)
            }
            HostEvent::ShellReconnected { shell_gen, result }
                if shell_gen == self.shell_gen && !self.shell_connected =>
            {
                self.shell_reconnected(result, now, &mut effects);
            }
            HostEvent::TraySyncFailed { shell_gen, error } if self.accepts_shell(shell_gen) => {
                effects.push(HostEffect::Warn(format!(
                    "Tray registration failed ({error})"
                )));
                if self.tray_sync_retries < TRAY_SYNC_RETRIES {
                    let delay = Duration::from_millis(250 << self.tray_sync_retries.min(3));
                    self.tray_sync_retries += 1;
                    self.arm(TimerKind::TrayRetry, now + delay, &mut effects);
                }
            }
            HostEvent::FocusObserved {
                session_gen,
                shell_gen,
                reported,
                actual,
            } if session_gen == self.session_gen && self.accepts_shell(shell_gen) => {
                self.observe_focus(reported, actual, now, &mut effects);
            }
            HostEvent::DesktopSwitchSkipped if self.linux_active => {
                self.keep_session_on_windows = false;
            }
            HostEvent::RailCaptured {
                session_gen,
                shell_gen,
                window_token,
                identity,
            } if session_gen == self.session_gen && self.accepts_shell(shell_gen) => {
                self.rail_captured(&window_token, identity, now, &mut effects);
            }
            HostEvent::RailLost {
                session_gen,
                identity,
            } if session_gen == self.session_gen => {
                self.rail_lost(identity, now, &mut effects);
            }
            HostEvent::RailMoved {
                session_gen,
                identity,
            } if session_gen == self.session_gen && self.rail() == Some(identity) => {
                self.schedule_geometry(now, &mut effects);
            }
            HostEvent::RailGeometry {
                session_gen,
                shell_gen,
                display_rev,
                identity,
                matches,
            } if session_gen == self.session_gen
                && self.accepts_shell(shell_gen)
                && display_rev == self.display_rev
                && self.rail() == Some(identity) =>
            {
                if self.geometry.needs_correction(now, matches) {
                    effects.push(HostEffect::CorrectRailGeometry(identity));
                }
            }
            HostEvent::WindowActivity if self.shell_connected && !self.suspended => {
                self.probe_rail(now, &mut effects);
                self.schedule_sweep(now, &mut effects);
            }
            HostEvent::KeyAction { capture, action } if self.keyboard == Some(capture) => {
                self.key_action(action, &mut effects);
            }
            HostEvent::KeyboardLost(capture) if self.keyboard == Some(capture) => {
                self.rail_foreground = false;
            }
            HostEvent::DisplayChanged => self.arm(
                TimerKind::DisplayDebounce,
                now + DISPLAY_DEBOUNCE,
                &mut effects,
            ),
            HostEvent::MonitorRefreshed { ticket, monitor }
                if self.monitor_query == Some(ticket)
                    && ticket.session_gen == self.session_gen
                    && ticket.shell_gen == self.shell_gen =>
            {
                self.monitor_query = None;
                self.refresh_monitor(monitor, now, &mut effects);
            }
            HostEvent::Suspended => self.suspend(now, &mut effects),
            HostEvent::Resumed => self.resume(now, &mut effects),
            HostEvent::DistroTerminated if self.terminating => {
                self.terminating = false;
                self.transition(Lifecycle::CleanupFinished, now, &mut effects);
            }
            _ => {}
        }
        if self.state() != State::Exited {
            self.refresh_keyboard(&mut effects);
            self.render(&mut effects);
            if let Some(rail) = self.active_rail().filter(|&rail| Some(rail) != active_rail) {
                effects.push(HostEffect::ActivateRail(rail));
            }
        }
        effects
    }

    fn command(&mut self, command: RemoteCommand, now: Instant, effects: &mut Vec<HostEffect>) {
        match command {
            RemoteCommand::Toggle => {
                if self.shell_connected {
                    self.switch(DesktopSwitch::Toggle, effects);
                } else if self.reconnect_attempts >= SHELL_ATTEMPTS {
                    self.disconnect_shell(now, effects);
                }
            }
            RemoteCommand::Start => {
                self.start_requested(now, effects);
                self.switch(DesktopSwitch::Linux, effects);
            }
            RemoteCommand::Stop => {
                self.restart_after_stop = false;
                self.terminate_after_stop =
                    self.config.lifecycle.terminate_wsl_on_stop && self.session.is_some();
                self.transition(Lifecycle::StopRequested, now, effects);
            }
            RemoteCommand::Restart => self.restart(now, effects),
            RemoteCommand::Wizard if self.shell_connected => {
                self.disarm_keyboard(effects);
                effects.push(HostEffect::LaunchWizard);
            }
            RemoteCommand::Exit => {
                self.restart_after_stop = false;
                self.terminate_after_stop = false;
                self.transition(Lifecycle::ExitRequested, now, effects);
            }
            RemoteCommand::Wizard => effects.push(HostEffect::Warn(
                "The setup wizard needs a Windows desktop. Try again after Explorer reconnects."
                    .into(),
            )),
        }
    }

    fn tray_action(&mut self, action: TrayAction, now: Instant, effects: &mut Vec<HostEffect>) {
        let command = match action {
            TrayAction::ToggleDesktop => RemoteCommand::Toggle,
            TrayAction::StartSession => RemoteCommand::Start,
            TrayAction::StopSession => RemoteCommand::Stop,
            TrayAction::RestartSession => RemoteCommand::Restart,
            TrayAction::RunEnvironmentWizard => RemoteCommand::Wizard,
            TrayAction::Exit => RemoteCommand::Exit,
            TrayAction::OpenLogs | TrayAction::OpenConfig => {
                if self.linux_active && self.shell_connected {
                    self.switch(DesktopSwitch::Windows, effects);
                }
                let path = if action == TrayAction::OpenLogs {
                    OpenPath::Logs
                } else {
                    OpenPath::Config
                };
                effects.push(HostEffect::Open(path));
                return;
            }
            TrayAction::StopAndTerminateDistro => {
                self.restart_after_stop = false;
                self.terminate_after_stop = self.session.is_some();
                self.transition(Lifecycle::StopRequested, now, effects);
                return;
            }
            TrayAction::ToggleAutostart => return,
        };
        self.command(command, now, effects);
    }

    fn splash_action(&mut self, action: SplashAction, now: Instant, effects: &mut Vec<HostEffect>) {
        match action {
            SplashAction::OpenEnvironmentWizard => {
                self.command(RemoteCommand::Wizard, now, effects)
            }
            SplashAction::Retry => self.start_requested(now, effects),
            SplashAction::OpenLogs => effects.push(HostEffect::Open(OpenPath::Logs)),
            SplashAction::ReturnToWindows => self.switch(DesktopSwitch::Windows, effects),
        }
    }

    fn start_requested(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.session.is_some() {
            return;
        }
        let event = match self.state() {
            State::PreflightBlocked => Lifecycle::PreflightRetry,
            State::ErrorOverlay => Lifecycle::ManualRetry,
            _ => Lifecycle::ManualStartRequested,
        };
        self.transition(event, now, effects);
    }

    fn restart(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.state() == State::Stopping {
            return;
        }
        if self.session.is_some() {
            self.restart_after_stop = true;
            self.terminate_after_stop = false;
            self.transition(Lifecycle::StopRequested, now, effects);
        } else {
            self.start_requested(now, effects);
        }
    }

    fn transition(&mut self, event: Lifecycle, now: Instant, effects: &mut Vec<HostEffect>) {
        let before = self.state();
        let event = match (before, event) {
            (State::RunningActive, Lifecycle::LinuxDesktopLeft)
            | (
                State::WaitingWindow,
                Lifecycle::WindowReady {
                    linux_desktop_active: false,
                },
            ) if !self.config.lifecycle.keep_alive_in_background
                && !self.keep_session_on_windows =>
            {
                Lifecycle::StopRequested
            }
            _ => event,
        };
        let Ok(after) = self.machine.apply(event, now) else {
            return;
        };
        if before == after {
            return;
        }
        match after {
            State::StartingSession => self.begin_session(effects),
            State::Recovering | State::Stopping | State::PreflightBlocked => {
                self.begin_cleanup(now, effects);
            }
            State::Exited => {
                self.disarm_keyboard(effects);
                for kind in ALL_TIMERS {
                    self.cancel(kind, effects);
                }
                effects.push(HostEffect::FinishExit);
            }
            State::ReadyIdle | State::DetachedManual
                if std::mem::take(&mut self.restart_after_stop) =>
            {
                self.start_requested(now, effects);
            }
            _ => {}
        }
    }

    fn begin_session(&mut self, effects: &mut Vec<HostEffect>) {
        self.session_gen += 1;
        self.display_rev = 0;
        self.session = Some(Session::default());
        self.failure = None;
        self.clipboard_degraded = false;
        self.rail_foreground = false;
        self.progress = progress("", "checking_env", "Preparing WSL");
        self.geometry = GeometryDebounce::default();
        // Display and shell deadlines can span multiple session attempts.
        for kind in [
            TimerKind::DisplayDebounce,
            TimerKind::ExplorerReconnect,
            TimerKind::TrayRetry,
        ] {
            if let Some((_, deadline)) = self.timers[kind as usize] {
                self.arm(kind, deadline, effects);
            }
        }
        self.cancel(TimerKind::RecoveryRetry, effects);
        effects.push(HostEffect::AllocateNonce(self.session_gen));
    }

    fn allocate(&mut self, nonce: Uuid, effects: &mut Vec<HostEffect>) {
        let Some(session) = self
            .session
            .as_mut()
            .filter(|session| session.stage == Stage::AwaitNonce)
        else {
            return;
        };
        let token = format!("wsldesk-{}", &nonce.simple().to_string()[..12]);
        session.capture = RailCapture::new(&token);
        session.token = token.clone();
        effects.push(HostEffect::PersistSession(Some(token.clone())));
        if self.config.wsl.agent_auto_sync {
            session.stage = Stage::Deploying;
            self.progress = progress(&token, "checking_env", "Synchronizing the WSL agent");
            effects.push(HostEffect::SyncBundle {
                session_gen: self.session_gen,
                target: WslTarget::from(&self.config.wsl),
            });
        } else {
            self.connect(effects);
        }
    }

    fn bundle_synced(
        &mut self,
        result: Result<(), SplashErrorDetails>,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        if !self.has_stage(Stage::Deploying) {
            return;
        }
        if self.state() == State::Stopping {
            self.reaped(now, effects);
        } else if let Err(error) = result {
            self.session
                .as_mut()
                .expect("deployment owns a session")
                .stage = Stage::Reaped;
            self.block_preflight(error, now, effects);
        } else {
            self.connect(effects);
        }
    }

    fn connect(&mut self, effects: &mut Vec<HostEffect>) {
        let session = self
            .session
            .as_mut()
            .expect("connect is part of session startup");
        session.stage = Stage::Connecting;
        let session_id = session.token.clone();
        self.progress = progress(&session_id, "checking_env", "Connecting to the WSL agent");
        self.worker(
            WorkerCommandKind::Connect {
                target: WslTarget::from(&self.config.wsl),
                session_id,
                agent_auto_sync: self.config.wsl.agent_auto_sync,
            },
            effects,
        );
        // A host-owned ping ID allows a suspend fence without changing the
        // transport's existing heartbeat or failure ABI.
        self.worker(WorkerCommandKind::PauseHeartbeat, effects);
    }

    fn begin_cleanup(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        self.disarm_keyboard(effects);
        self.rail_foreground = false;
        if self.native_clipboard_enabled()
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.ready.is_some())
        {
            effects.push(HostEffect::StopClipboard);
        }
        for kind in [
            TimerKind::CaptureRescan,
            TimerKind::GeometryDebounce,
            TimerKind::Heartbeat,
            TimerKind::ExclusivitySweep,
        ] {
            self.cancel(kind, effects);
        }
        if self.state() != State::Recovering {
            self.cancel(TimerKind::RecoveryRetry, effects);
        }
        if let Some(session) = &mut self.session {
            if session.capture.take().is_some() {
                effects.push(HostEffect::ReleaseRail);
            }
            if matches!(self.state(), State::Recovering) && !self.suspended {
                self.schedule_retry(effects);
            }
            match self.session.as_ref().map(|session| session.stage) {
                Some(Stage::Deploying | Stage::Reaping) => {}
                Some(Stage::Connecting | Stage::Preflight | Stage::Starting | Stage::Accepted) => {
                    self.session
                        .as_mut()
                        .expect("a transport is being reaped")
                        .stage = Stage::Reaping;
                    self.worker(WorkerCommandKind::Shutdown, effects);
                }
                _ => self.reaped(now, effects),
            }
        } else {
            self.finish_cleanup(now, effects);
        }
    }

    fn reaped(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.session.take().is_some() {
            effects.push(HostEffect::PersistSession(None));
        }
        self.finish_cleanup(now, effects);
    }

    fn finish_cleanup(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        match self.state() {
            State::Recovering if !self.suspended => {
                self.transition(Lifecycle::CleanupFinished, now, effects);
                if self.state() == State::ErrorOverlay {
                    self.cancel(TimerKind::RecoveryRetry, effects);
                }
            }
            State::Stopping if self.terminating => {}
            State::Stopping if std::mem::take(&mut self.terminate_after_stop) => {
                self.terminating = true;
                effects.push(HostEffect::TerminateDistro(WslTarget::from(
                    &self.config.wsl,
                )));
            }
            State::Stopping => self.transition(Lifecycle::CleanupFinished, now, effects),
            _ => {}
        }
    }

    fn schedule_retry(&mut self, effects: &mut Vec<HostEffect>) {
        if let Some(deadline) = self.machine.retry_at() {
            self.arm(TimerKind::RecoveryRetry, deadline, effects);
        }
    }

    fn worker_event(&mut self, event: WorkerEvent, now: Instant, effects: &mut Vec<HostEffect>) {
        let Some(stage) = self.session.as_ref().map(|session| session.stage) else {
            return;
        };
        match event.kind {
            WorkerEventKind::Stopped | WorkerEventKind::Failed(_) if stage == Stage::Reaping => {
                if let WorkerEventKind::Failed(error) = event.kind {
                    effects.push(HostEffect::Warn(format!("WSL cleanup: {}", error.message)));
                }
                self.reaped(now, effects);
            }
            WorkerEventKind::Failed(error)
                if matches!(
                    stage,
                    Stage::Connecting | Stage::Preflight | Stage::Starting | Stage::Accepted
                ) =>
            {
                self.session
                    .as_mut()
                    .expect("transport failure belongs to a session")
                    .stage = Stage::Reaped;
                let failure = SplashErrorDetails {
                    summary: error.message,
                    details: error.stderr_tail,
                    checks: Vec::new(),
                };
                if stage == Stage::Connecting {
                    self.block_preflight(failure, now, effects);
                } else {
                    self.crash(failure, Lifecycle::CompositorExited, now, effects);
                }
            }
            WorkerEventKind::Stopped
                if matches!(
                    stage,
                    Stage::Connecting | Stage::Preflight | Stage::Starting | Stage::Accepted
                ) =>
            {
                self.session
                    .as_mut()
                    .expect("stopped transport belongs to a session")
                    .stage = Stage::Reaped;
                self.crash(
                    details("The WSL agent stopped unexpectedly"),
                    Lifecycle::CompositorExited,
                    now,
                    effects,
                );
            }
            WorkerEventKind::Connected(hello) if stage == Stage::Connecting => {
                if hello.uid == Some(0) {
                    self.block_preflight(
                        details("Set wsl.user to a non-root WSL account"),
                        now,
                        effects,
                    );
                    return;
                }
                let session = self.session.as_mut().expect("hello belongs to a session");
                session.stage = Stage::Preflight;
                session.uid = hello.uid;
                self.progress = progress(
                    self.token(),
                    "checking_env",
                    "Checking the Plasma environment",
                );
                self.request(
                    method::PREFLIGHT,
                    method::PREFLIGHT.into(),
                    &PreflightParams {
                        profile: self.config.wsl.profile,
                        clipboard: Some(self.agent_clipboard_config()),
                        ime: Some(self.config.ime),
                        input: Some(self.requested_input()),
                    },
                    effects,
                );
                if !self.suspended {
                    self.arm(TimerKind::Heartbeat, now + HEARTBEAT_INTERVAL, effects);
                }
            }
            WorkerEventKind::Reply(reply) if stage != Stage::Reaping => {
                self.reply(event.tag, reply, now, effects);
            }
            WorkerEventKind::RequestFailed { id, error } if stage != Stage::Reaping => {
                self.rpc_failed(
                    event.tag,
                    id,
                    None,
                    details(format!("WSL agent request failed ({error:?})")),
                    now,
                    effects,
                );
            }
            WorkerEventKind::Notification(notification) if stage == Stage::Accepted => {
                self.notification(notification, now, effects);
            }
            _ => {}
        }
    }

    fn reply(
        &mut self,
        tag: WorkerTag,
        reply: RpcResponse,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        match reply {
            RpcResponse::Success { id, result, .. } => {
                let RpcId::String(id) = id else { return };
                match id.as_str() {
                    method::PREFLIGHT if self.has_stage(Stage::Preflight) => {
                        match serde_json::from_value::<PreflightResult>(result) {
                            Ok(result)
                                if result.profile == self.config.wsl.profile && result.ready =>
                            {
                                self.start_rpc(effects)
                            }
                            Ok(result) if result.profile == self.config.wsl.profile => {
                                self.block_preflight(preflight_details(result), now, effects)
                            }
                            _ => self.block_preflight(
                                details("Invalid agent preflight response"),
                                now,
                                effects,
                            ),
                        }
                    }
                    method::START_SESSION if self.has_stage(Stage::Starting) => {
                        if let Ok(result) = serde_json::from_value::<StartSessionResult>(result)
                            && result.window_token == self.token()
                        {
                            let capture_now = self.capture_time(now);
                            let session = self
                                .session
                                .as_mut()
                                .expect("start response belongs to a session");
                            session.stage = Stage::Accepted;
                            session.wayland_display = Some(result.wayland_display);
                            session.compositor_deadline = Some(capture_now + COMPOSITOR_TIMEOUT);
                            session.ready_deadline = Some(capture_now + STARTUP_CAPTURE_TIMEOUT);
                            self.schedule_capture(now, effects);
                        } else {
                            self.crash(
                                details("Invalid agent start_session response"),
                                Lifecycle::CompositorExited,
                                now,
                                effects,
                            );
                        }
                    }
                    _ if id == display_request_id(tag.display_rev)
                        && tag.display_rev == self.display_rev
                        && self.has_stage(Stage::Accepted) =>
                    {
                        match serde_json::from_value::<UpdateDisplayResult>(result) {
                            Ok(reply)
                                if reply.window_token == self.token()
                                    && reply.revision == tag.display_rev =>
                            {
                                if reply.requires_restart {
                                    effects.push(HostEffect::Warn(
                                        "Plasma needs to restart to apply the new display mode"
                                            .into(),
                                    ));
                                    self.restart(now, effects);
                                } else if !reply.applied {
                                    effects.push(HostEffect::Warn(
                                        "Plasma did not apply the display update".into(),
                                    ));
                                }
                            }
                            _ => effects.push(HostEffect::Warn(
                                "Invalid agent update_display response".into(),
                            )),
                        }
                    }
                    _ if id.starts_with("shortcut/") => {}
                    _ => {
                        let alive = serde_json::from_value::<PingResult>(result)
                            .is_ok_and(|reply| reply.alive);
                        self.heartbeat_reply(&RpcId::String(id), alive, now, effects);
                    }
                }
            }
            RpcResponse::Failure { id, error, .. } => {
                self.rpc_failed(tag, id, Some(error.code), rpc_details(error), now, effects);
            }
        }
    }

    fn rpc_failed(
        &mut self,
        tag: WorkerTag,
        id: RpcId,
        code: Option<i32>,
        error: SplashErrorDetails,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        if let RpcId::String(name) = &id {
            match name.as_str() {
                method::PREFLIGHT if self.has_stage(Stage::Preflight) => {
                    return self.block_preflight(error, now, effects);
                }
                method::START_SESSION if self.has_stage(Stage::Starting) => {
                    if matches!(
                        code,
                        Some(error_code::PREFLIGHT_BLOCKED | error_code::PROFILE_UNAVAILABLE)
                    ) {
                        return self.block_preflight(error, now, effects);
                    }
                    return self.crash(error, Lifecycle::CompositorExited, now, effects);
                }
                _ if *name == display_request_id(tag.display_rev)
                    && tag.display_rev == self.display_rev =>
                {
                    return effects.push(HostEffect::Warn(error.summary));
                }
                _ if name.starts_with("shortcut/") => {
                    return effects.push(HostEffect::Warn(error.summary));
                }
                _ => {}
            }
        }
        self.heartbeat_reply(&id, false, now, effects);
    }

    fn start_rpc(&mut self, effects: &mut Vec<HostEffect>) {
        let display = self.display_metrics();
        let session = self
            .session
            .as_mut()
            .expect("preflight belongs to a session");
        session.stage = Stage::Starting;
        session.requested_display = Some(display);
        self.request(
            method::START_SESSION,
            method::START_SESSION.into(),
            &StartSessionParams {
                profile: self.config.wsl.profile,
                window_token: self.token().into(),
                display,
                clipboard: self.agent_clipboard_config(),
                ime: self.config.ime,
                input: Some(self.requested_input()),
                display_revision: self.display_rev,
            },
            effects,
        );
    }

    fn send_display(&mut self, effects: &mut Vec<HostEffect>) {
        let display = self.display_metrics();
        if let Some(session) = self
            .session
            .as_mut()
            .filter(|session| session.stage == Stage::Accepted && session.ready.is_some())
            && session.requested_display != Some(display)
        {
            session.requested_display = Some(display);
            self.display_rev += 1;
            self.request(
                method::UPDATE_DISPLAY,
                display_request_id(self.display_rev),
                &UpdateDisplayParams {
                    window_token: self.token().into(),
                    revision: self.display_rev,
                    display,
                },
                effects,
            );
        }
    }

    fn notification(
        &mut self,
        notification: RpcNotification,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        let Some(params) = notification.params else {
            return;
        };
        if params.get("window_token").and_then(Value::as_str) != Some(self.token()) {
            return;
        }
        match notification.method.as_str() {
            event::PHASE_PROGRESS => {
                if let Ok(progress) = serde_json::from_value(params) {
                    self.progress = progress;
                }
            }
            event::COMPOSITOR_SPAWNED if self.state() == State::StartingSession => {
                if let Ok(spawned) = serde_json::from_value::<CompositorSpawned>(params) {
                    self.compositor_spawned(&spawned.window_token, now, effects);
                }
            }
            event::SESSION_READY => {
                let native_clipboard = self.native_clipboard_enabled();
                if let Ok(ready) = serde_json::from_value::<SessionReady>(params)
                    && ready.display_revision <= self.display_rev
                    && let Some(session) = self
                        .session
                        .as_mut()
                        .filter(|session| session.ready.is_none())
                {
                    // The token proves session readiness. Geometry belongs to
                    // the current monitor and is never taken from a reply.
                    session.ready = Some(ready.input);
                    if native_clipboard
                        && let Some(wayland_display) = session.wayland_display.clone()
                    {
                        effects.push(HostEffect::StartClipboard {
                            session_gen: self.session_gen,
                            target: WslTarget::from(&self.config.wsl),
                            uid: session.uid,
                            wayland_display,
                            window_token: ready.window_token,
                        });
                    }
                    self.send_display(effects);
                    self.converge(now, effects);
                }
            }
            event::CLIPBOARD_STATUS if !self.native_clipboard_enabled() => {
                if let Ok(status) = serde_json::from_value::<ClipboardStatus>(params) {
                    self.record_clipboard_status(status, effects);
                }
            }
            event::COMPOSITOR_EXITED => {
                if let Ok(exited) = serde_json::from_value::<CompositorExited>(params) {
                    if exited.reason == ExitReason::Logout {
                        self.transition(Lifecycle::SessionLoggedOut, now, effects);
                    } else {
                        self.crash(
                            SplashErrorDetails {
                                summary: format!(
                                    "Plasma stopped ({:?}, exit code {:?})",
                                    exited.reason, exited.exit_code
                                ),
                                details: wsldesk_core::rpc::sanitize_log_tail(&exited.log_tail),
                                checks: Vec::new(),
                            },
                            exited.reason.into(),
                            now,
                            effects,
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn native_clipboard_enabled(&self) -> bool {
        let profile = self.config.wsl.profile;
        profile == WslProfile::PlasmaWayland && self.config.clipboard.bridge_enabled(profile)
    }

    fn agent_clipboard_config(&self) -> ClipboardConfig {
        let mut config = self.config.clipboard;
        if self.native_clipboard_enabled() {
            config.fallback_bridge = ClipboardFallback::Off;
        }
        config
    }

    fn record_clipboard_status(&mut self, status: ClipboardStatus, effects: &mut Vec<HostEffect>) {
        self.clipboard_degraded = status.status == ClipboardBridgeStatus::Degraded;
        effects.push(HostEffect::ReportClipboardStatus(status));
    }

    fn compositor_spawned(&mut self, token: &str, now: Instant, effects: &mut Vec<HostEffect>) {
        let session = self
            .session
            .as_mut()
            .expect("compositor belongs to a session");
        let Some(deadline) = session.ready_deadline else {
            return;
        };
        if session
            .capture
            .as_mut()
            .is_some_and(|capture| capture.compositor_spawned(token, deadline))
        {
            self.progress = progress(token, "waiting_plasma", "Waiting for the Plasma desktop");
            self.transition(Lifecycle::CompositorSpawned, now, effects);
            self.probe_rail(now, effects);
            self.schedule_capture(now, effects);
        }
    }

    fn rail_captured(
        &mut self,
        token: &str,
        identity: WindowIdentity,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        let capture_now = self.capture_time(now);
        if let Some(session) = self
            .session
            .as_mut()
            .filter(|session| session.token == token)
            && session
                .capture
                .as_mut()
                .is_some_and(|capture| capture.claim_verified(identity, capture_now))
        {
            self.geometry = GeometryDebounce::default();
            self.schedule_geometry(now, effects);
            self.converge(now, effects);
        }
    }

    fn rail_lost(&mut self, identity: WindowIdentity, now: Instant, effects: &mut Vec<HostEffect>) {
        let capture_now = self.capture_time(now);
        if let Some(session) = &mut self.session
            && session
                .capture
                .as_mut()
                .is_some_and(|capture| capture.window_lost(identity, capture_now))
        {
            self.disarm_keyboard(effects);
            self.rail_foreground = false;
            effects.push(HostEffect::ReleaseRail);
            self.cancel(TimerKind::GeometryDebounce, effects);
            self.probe_rail(now, effects);
            self.schedule_capture(now, effects);
        }
    }

    fn converge(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.rail().is_some()
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.ready.is_some())
        {
            self.cancel(TimerKind::CaptureRescan, effects);
            self.transition(
                Lifecycle::WindowReady {
                    linux_desktop_active: self.linux_active,
                },
                now,
                effects,
            );
            self.schedule_sweep(now, effects);
        } else {
            self.schedule_capture(now, effects);
        }
    }

    fn schedule_capture(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.capture_paused_at.is_some() {
            return;
        }
        let Some(session) = &self.session else { return };
        let capture_now = self.capture_time(now);
        let deadline = match session.capture.as_ref().map(RailCapture::state) {
            Some(RailCaptureState::WaitingForCompositor) => session.compositor_deadline,
            Some(
                RailCaptureState::Searching { deadline }
                | RailCaptureState::Recapturing { deadline },
            ) => Some(deadline.min(capture_now + CAPTURE_RESCAN)),
            Some(RailCaptureState::Captured(_)) if session.ready.is_none() => {
                session.ready_deadline
            }
            _ => None,
        };
        if let Some(deadline) = deadline {
            self.arm(
                TimerKind::CaptureRescan,
                now + deadline.saturating_duration_since(capture_now),
                effects,
            );
        }
    }

    fn capture_tick(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        let Some(session) = &self.session else { return };
        let (deadline, message) = match session.capture.as_ref().map(RailCapture::state) {
            Some(RailCaptureState::WaitingForCompositor) => (
                session.compositor_deadline,
                "Plasma compositor did not start in time",
            ),
            Some(RailCaptureState::Searching { deadline }) => {
                (Some(deadline), "Plasma window was not captured in time")
            }
            Some(RailCaptureState::Recapturing { deadline }) => (
                Some(deadline),
                "Plasma window did not return within five seconds",
            ),
            Some(RailCaptureState::Captured(_)) if session.ready.is_none() => (
                session.ready_deadline,
                "Plasma did not report readiness in time",
            ),
            _ => return,
        };
        if deadline.is_some_and(|deadline| self.capture_time(now) >= deadline) {
            self.crash(details(message), Lifecycle::CompositorExited, now, effects);
        } else {
            self.probe_rail(now, effects);
            self.schedule_capture(now, effects);
        }
    }

    fn probe_rail(&self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.shell_connected
            && !self.suspended
            && let Some(session) = &self.session
            && session
                .capture
                .as_ref()
                .is_some_and(|capture| capture.searching(self.capture_time(now)))
        {
            effects.push(HostEffect::ProbeRail {
                session_gen: self.session_gen,
                shell_gen: self.shell_gen,
                window_token: session.token.clone(),
            });
        }
    }

    fn rail(&self) -> Option<WindowIdentity> {
        match self.session.as_ref()?.capture.as_ref()?.state() {
            RailCaptureState::Captured(identity) => Some(identity),
            _ => None,
        }
    }

    fn block_preflight(
        &mut self,
        failure: SplashErrorDetails,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        effects.push(HostEffect::Warn(failure.summary.clone()));
        self.failure = Some(failure);
        self.transition(Lifecycle::PreflightFailed, now, effects);
    }

    fn crash(
        &mut self,
        failure: SplashErrorDetails,
        event: Lifecycle,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        effects.push(HostEffect::Warn(failure.summary.clone()));
        self.failure = Some(failure);
        self.transition(event, now, effects);
    }

    fn observe_focus(
        &mut self,
        reported: Option<WindowHandle>,
        actual: Focus,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        let changed = self.linux_active != actual.linux_desktop_active;
        self.linux_active = actual.linux_desktop_active;
        self.rail_foreground = self.linux_active
            && reported.is_none_or(|reported| actual.foreground == Some(reported))
            && self
                .rail()
                .is_some_and(|rail| actual.foreground == Some(rail.handle));
        if changed {
            let event = if self.linux_active {
                self.keep_session_on_windows = false;
                Lifecycle::LinuxDesktopEntered
            } else {
                Lifecycle::LinuxDesktopLeft
            };
            self.transition(event, now, effects);
        }
        self.schedule_sweep(now, effects);
    }

    fn accepts_shell(&self, shell_gen: u64) -> bool {
        self.shell_connected && self.shell_gen == shell_gen
    }

    fn active_rail(&self) -> Option<WindowIdentity> {
        if self.state() == State::RunningActive
            && self.linux_active
            && self.shell_connected
            && !self.suspended
        {
            self.rail()
        } else {
            None
        }
    }

    pub(crate) fn foreground_rail(&self) -> Option<WindowIdentity> {
        self.active_rail().filter(|_| self.rail_foreground)
    }

    fn disconnect_shell(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        self.shell_gen += 1;
        self.shell_connected = false;
        self.shell_error = None;
        self.reconnect_attempts = 0;
        self.tray_sync_retries = 0;
        self.update_capture_clock(now, effects);
        self.disarm_keyboard(effects);
        self.rail_foreground = false;
        self.cancel(TimerKind::ExclusivitySweep, effects);
        self.cancel(TimerKind::GeometryDebounce, effects);
        self.cancel(TimerKind::TrayRetry, effects);
        effects.push(HostEffect::DisconnectShell(self.shell_gen));
        self.arm(
            TimerKind::ExplorerReconnect,
            now + Duration::from_millis(250),
            effects,
        );
        if let Some((_, deadline)) = self.timers[TimerKind::DisplayDebounce as usize] {
            self.arm(TimerKind::DisplayDebounce, deadline, effects);
        }
    }

    fn shell_reconnected(
        &mut self,
        result: Result<Focus, String>,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        match result {
            Ok(focus) => {
                self.shell_connected = true;
                self.shell_error = None;
                self.update_capture_clock(now, effects);
                effects.push(HostEffect::SyncTray(self.shell_gen));
                self.observe_focus(None, focus, now, effects);
                self.probe_rail(now, effects);
                self.schedule_capture(now, effects);
                self.schedule_geometry(now, effects);
            }
            Err(error) => {
                effects.push(HostEffect::Warn(error));
                if self.reconnect_attempts < SHELL_ATTEMPTS {
                    let delay_ms = 250 * (1 << self.reconnect_attempts.min(3));
                    self.arm(
                        TimerKind::ExplorerReconnect,
                        now + Duration::from_millis(delay_ms),
                        effects,
                    );
                } else {
                    self.shell_error =
                        Some("Explorer unavailable. Click tray icon to retry.".into());
                }
            }
        }
    }

    fn refresh_monitor(
        &mut self,
        monitor: MonitorMetrics,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        if self.monitor != monitor {
            self.monitor = monitor;
            self.geometry = GeometryDebounce::default();
            effects.push(HostEffect::PlaceWindows(monitor));
            self.send_display(effects);
            self.schedule_geometry(now, effects);
        }
    }

    fn display_metrics(&self) -> DisplayMetrics {
        DisplayMetrics {
            physical_width: self.monitor.physical_rect.width(),
            physical_height: self.monitor.physical_rect.height(),
            scale_factor: self.config.display.scale.resolve(self.monitor.dpi_scale),
        }
    }

    fn schedule_geometry(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.config.display.borderless_fullscreen
            && self.shell_connected
            && self.rail().is_some()
            && let Some(deadline) = self.geometry.location_changed(now)
        {
            self.arm(TimerKind::GeometryDebounce, deadline, effects);
        }
    }

    fn schedule_sweep(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.state() == State::RunningActive
            && self.linux_active
            && self.shell_connected
            && !self.suspended
            && self.config.virtual_desktop.exclusivity == ExclusivityMode::SmartStrict
            && self.timers[TimerKind::ExclusivitySweep as usize].is_none()
        {
            self.arm(
                TimerKind::ExclusivitySweep,
                now + EXCLUSIVITY_DEBOUNCE,
                effects,
            );
        }
    }

    fn suspend(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        self.suspended = true;
        self.update_capture_clock(now, effects);
        self.disarm_keyboard(effects);
        self.rail_foreground = false;
        if let Some(session) = &mut self.session {
            session.pending_ping = None;
            session.heartbeat_failures = 0;
        }
        for kind in [
            TimerKind::Heartbeat,
            TimerKind::RecoveryRetry,
            TimerKind::ExclusivitySweep,
        ] {
            self.cancel(kind, effects);
        }
    }

    fn resume(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if !self.suspended {
            return;
        }
        self.suspended = false;
        self.update_capture_clock(now, effects);
        self.cancel(TimerKind::Heartbeat, effects);
        self.cancel(TimerKind::RecoveryRetry, effects);
        if let Some(session) = &mut self.session {
            session.pending_ping = None;
            session.heartbeat_failures = 0;
        }
        self.ping(now, effects);
        if self.state() == State::Recovering {
            if self.session.is_none() {
                self.finish_cleanup(now, effects);
            }
            if self.state() == State::Recovering {
                self.schedule_retry(effects);
            }
        }
        if self.shell_connected {
            effects.push(HostEffect::ObserveFocus);
            self.probe_rail(now, effects);
        }
        self.schedule_capture(now, effects);
        self.arm(TimerKind::DisplayDebounce, now + DISPLAY_DEBOUNCE, effects);
    }

    fn update_capture_clock(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if self.suspended || !self.shell_connected {
            self.capture_paused_at.get_or_insert(now);
            self.cancel(TimerKind::CaptureRescan, effects);
        } else if let Some(paused_at) = self.capture_paused_at.take() {
            self.capture_pause_total += now.saturating_duration_since(paused_at);
        }
    }

    fn capture_time(&self, now: Instant) -> Instant {
        let wall = self.capture_paused_at.unwrap_or(now);
        wall.checked_sub(self.capture_pause_total).unwrap_or(wall)
    }

    fn ping(&mut self, now: Instant, effects: &mut Vec<HostEffect>) {
        if !self.suspended
            && let Some(session) = self.session.as_mut()
            && matches!(
                session.stage,
                Stage::Preflight | Stage::Starting | Stage::Accepted
            )
            && session.pending_ping.is_none()
        {
            self.serial += 1;
            let id = format!("ping/{}", self.serial);
            session.pending_ping = Some(RpcId::String(id.clone()));
            self.worker(
                WorkerCommandKind::Request(RpcRequest::without_params(
                    RpcId::String(id),
                    method::PING,
                )),
                effects,
            );
            self.arm(TimerKind::Heartbeat, now + HEARTBEAT_INTERVAL, effects);
        }
    }

    fn heartbeat_reply(
        &mut self,
        id: &RpcId,
        alive: bool,
        now: Instant,
        effects: &mut Vec<HostEffect>,
    ) {
        if !self.suspended
            && let Some(session) = &mut self.session
            && session.pending_ping.as_ref() == Some(id)
        {
            session.pending_ping = None;
            if alive {
                session.heartbeat_failures = 0;
            } else {
                session.heartbeat_failures += 1;
                if session.heartbeat_failures >= 2 {
                    self.crash(
                        details("The WSL agent missed two heartbeat probes"),
                        Lifecycle::HeartbeatTimedOut,
                        now,
                        effects,
                    );
                    return;
                }
            }
            if self.timers[TimerKind::Heartbeat as usize].is_none() {
                self.arm(TimerKind::Heartbeat, now, effects);
            }
        }
    }

    fn timer(&mut self, ticket: TimerTicket, now: Instant, effects: &mut Vec<HostEffect>) {
        let slot = &mut self.timers[ticket.kind as usize];
        let Some((expected, deadline)) = *slot else {
            return;
        };
        if expected != ticket || ticket.session_gen != self.session_gen {
            return;
        }
        if now < deadline {
            effects.push(HostEffect::ArmTimer { ticket, deadline });
            return;
        }
        *slot = None;
        match ticket.kind {
            TimerKind::GeometryDebounce if self.accepts_shell(ticket.shell_gen) => {
                if let Some(identity) = self.rail() {
                    effects.push(HostEffect::ReadRailGeometry {
                        identity,
                        tag: self.tag(),
                        shell_gen: self.shell_gen,
                    });
                }
            }
            TimerKind::CaptureRescan if !self.suspended => self.capture_tick(now, effects),
            TimerKind::RecoveryRetry if !self.suspended => {
                self.transition(Lifecycle::RetryDue, now, effects)
            }
            TimerKind::ExplorerReconnect
                if ticket.shell_gen == self.shell_gen && !self.shell_connected =>
            {
                self.reconnect_attempts += 1;
                effects.push(HostEffect::ReconnectShell(self.shell_gen));
            }
            TimerKind::TrayRetry if self.accepts_shell(ticket.shell_gen) => {
                effects.push(HostEffect::SyncTray(self.shell_gen));
            }
            TimerKind::DisplayDebounce if ticket.shell_gen == self.shell_gen => {
                self.monitor_query = Some(ticket);
                effects.push(HostEffect::RefreshMonitor(ticket));
            }
            TimerKind::ExclusivitySweep
                if self.state() == State::RunningActive
                    && self.linux_active
                    && !self.suspended
                    && self.accepts_shell(ticket.shell_gen) =>
            {
                effects.push(HostEffect::SweepWindows);
            }
            TimerKind::Heartbeat => self.ping(now, effects),
            _ => {}
        }
    }

    fn arm(&mut self, kind: TimerKind, deadline: Instant, effects: &mut Vec<HostEffect>) {
        if kind == TimerKind::DisplayDebounce {
            self.monitor_query = None;
        }
        self.serial += 1;
        let ticket = TimerTicket {
            kind,
            session_gen: self.session_gen,
            shell_gen: self.shell_gen,
            serial: self.serial,
        };
        self.timers[kind as usize] = Some((ticket, deadline));
        effects.push(HostEffect::ArmTimer { ticket, deadline });
    }

    fn cancel(&mut self, kind: TimerKind, effects: &mut Vec<HostEffect>) {
        if self.timers[kind as usize].take().is_some() {
            effects.push(HostEffect::CancelTimer(kind));
        }
    }

    fn refresh_keyboard(&mut self, effects: &mut Vec<HostEffect>) {
        let capture = (self.shell_connected && self.linux_active && self.state() != State::Exited)
            .then(|| {
                let foreground = self
                    .foreground_rail()
                    .filter(|_| self.config.input.mode != InputMode::Passthrough)
                    .zip(self.session.as_ref().and_then(|session| session.ready));
                KeyboardCapture {
                    session_gen: self.session_gen,
                    shell_gen: self.shell_gen,
                    rail: foreground.map(|(rail, _)| rail),
                    input: foreground.map(|(_, input)| input).unwrap_or_default(),
                }
            });
        if capture != self.keyboard {
            self.keyboard = capture;
            effects.push(HostEffect::SetKeyboard(capture));
        }
    }

    fn disarm_keyboard(&mut self, effects: &mut Vec<HostEffect>) {
        self.rail_foreground = false;
        self.refresh_keyboard(effects);
    }

    fn switch(&mut self, target: DesktopSwitch, effects: &mut Vec<HostEffect>) {
        if self.shell_connected {
            if self.linux_active {
                self.keep_session_on_windows = false;
            }
            self.disarm_keyboard(effects);
            effects.push(HostEffect::SwitchDesktop(target));
        }
    }

    fn key_action(&mut self, action: KeyAction, effects: &mut Vec<HostEffect>) {
        match action {
            KeyAction::SwitchDesktop(direction) => {
                self.switch(DesktopSwitch::Adjacent(direction), effects)
            }
            KeyAction::EmergencyEscape => self.switch(DesktopSwitch::Windows, effects),
            KeyAction::ReturnToWindows => {
                tracing::info!("Win+D returning to Windows desktop");
                self.switch(DesktopSwitch::Windows, effects);
                self.keep_session_on_windows = true;
            }
            KeyAction::ActivateShortcut(action) => {
                self.serial += 1;
                self.request(
                    method::ACTIVATE_SHORTCUT,
                    format!("shortcut/{}", self.serial),
                    &ActivateShortcutParams {
                        window_token: self.token().into(),
                        action,
                    },
                    effects,
                );
            }
            KeyAction::Inject { .. } => {}
        }
    }

    fn render(&mut self, effects: &mut Vec<HostEffect>) {
        let tray = self.tray_menu();
        if self.tray.as_ref() != Some(&tray) {
            self.tray = Some(tray.clone());
            effects.push(HostEffect::RenderTray(tray));
        }
        let error_actions = vec![
            SplashAction::Retry,
            SplashAction::OpenLogs,
            SplashAction::OpenEnvironmentWizard,
            SplashAction::ReturnToWindows,
        ];
        let (status, actions) = match self.state() {
            State::DetachedManual => (
                SplashStatus::Error(details(
                    "The Linux desktop is stopped. Select Retry to start it.",
                )),
                vec![SplashAction::Retry, SplashAction::ReturnToWindows],
            ),
            State::StartingSession | State::WaitingWindow => {
                (SplashStatus::Progress(self.progress.clone()), Vec::new())
            }
            State::PreflightBlocked => (
                SplashStatus::PreflightBlocked(
                    self.failure
                        .clone()
                        .unwrap_or_else(|| details("Setup required")),
                ),
                error_actions,
            ),
            State::ErrorOverlay => (
                SplashStatus::ErrorOverlay(
                    self.failure
                        .clone()
                        .unwrap_or_else(|| details("Plasma stopped unexpectedly")),
                ),
                error_actions,
            ),
            State::Recovering => (
                SplashStatus::Progress(progress(
                    self.token(),
                    "recovering",
                    "Recovering the Plasma session",
                )),
                Vec::new(),
            ),
            State::RunningActive | State::RunningBackground if self.rail().is_none() => (
                SplashStatus::Progress(progress(
                    self.token(),
                    "waiting_plasma",
                    "Reconnecting to the Plasma window",
                )),
                Vec::new(),
            ),
            State::Stopping => (
                SplashStatus::Progress(progress(
                    self.token(),
                    "stopping",
                    "Stopping the Plasma session",
                )),
                Vec::new(),
            ),
            _ => (SplashStatus::Idle, Vec::new()),
        };
        let covered = self.rail().is_some()
            && matches!(
                self.state(),
                State::RunningActive | State::RunningBackground
            );
        let splash = SplashPresentation {
            view: SplashViewModel {
                distro: self.config.wsl.distro.clone(),
                status,
                actions,
            },
            visible: self.linux_active && self.shell_connected && !covered,
            covered,
        };
        if self.splash.as_ref() != Some(&splash) {
            self.splash = Some(splash.clone());
            effects.push(HostEffect::RenderSplash(splash));
        }
    }

    fn requested_input(&self) -> SessionInput {
        let input = &self.config.input;
        SessionInput {
            alt_tab: if input.mode == InputMode::Passthrough || !input.forward_alt_tab {
                AltTabRoute::Native
            } else {
                AltTabRoute::F19
            },
            super_key: if input.mode == InputMode::DeepTakeover && input.forward_win_key {
                SuperKeyRoute::F24
            } else {
                SuperKeyRoute::Native
            },
        }
    }

    fn request(
        &self,
        method: &str,
        id: String,
        params: &impl Serialize,
        effects: &mut Vec<HostEffect>,
    ) {
        match serde_json::to_value(params) {
            Ok(params) => self.worker(
                WorkerCommandKind::Request(RpcRequest::new(RpcId::String(id), method, params)),
                effects,
            ),
            Err(error) => effects.push(HostEffect::Warn(format!(
                "Could not encode {method}: {error}"
            ))),
        }
    }

    fn worker(&self, kind: WorkerCommandKind, effects: &mut Vec<HostEffect>) {
        effects.push(HostEffect::Worker(WorkerCommand {
            tag: self.tag(),
            kind,
        }));
    }

    fn tag(&self) -> WorkerTag {
        WorkerTag {
            session_gen: self.session_gen,
            display_rev: self.display_rev,
        }
    }

    fn token(&self) -> &str {
        self.session
            .as_ref()
            .map_or("", |session| session.token.as_str())
    }

    fn has_stage(&self, stage: Stage) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.stage == stage)
    }
}

const ALL_TIMERS: [TimerKind; 8] = [
    TimerKind::GeometryDebounce,
    TimerKind::CaptureRescan,
    TimerKind::RecoveryRetry,
    TimerKind::ExplorerReconnect,
    TimerKind::TrayRetry,
    TimerKind::DisplayDebounce,
    TimerKind::ExclusivitySweep,
    TimerKind::Heartbeat,
];

fn profile_name(profile: wsldesk_core::config::WslProfile) -> &'static str {
    use wsldesk_core::config::WslProfile::*;
    match profile {
        PlasmaWayland => "Plasma",
        LabwcWayland => "Labwc",
        SwayWayland => "Sway",
        XwaylandXfce => "Xfce",
    }
}

fn details(summary: impl Into<String>) -> SplashErrorDetails {
    SplashErrorDetails {
        summary: summary.into(),
        details: Vec::new(),
        checks: Vec::new(),
    }
}

fn preflight_details(result: PreflightResult) -> SplashErrorDetails {
    SplashErrorDetails {
        checks: result.checks,
        ..details("The WSL environment needs setup")
    }
}

fn rpc_details(error: RpcError) -> SplashErrorDetails {
    if matches!(
        error.code,
        error_code::PREFLIGHT_BLOCKED | error_code::PROFILE_UNAVAILABLE
    ) && let Some(result) = error
        .data
        .and_then(|data| serde_json::from_value(data).ok())
    {
        return preflight_details(result);
    }
    details(format!("{} (RPC {})", error.message, error.code))
}

fn display_request_id(revision: u64) -> String {
    format!("update_display/{revision}")
}

fn progress(token: &str, phase: &str, message: &str) -> PhaseProgress {
    PhaseProgress {
        window_token: token.into(),
        phase: phase.into(),
        message: message.into(),
    }
}
