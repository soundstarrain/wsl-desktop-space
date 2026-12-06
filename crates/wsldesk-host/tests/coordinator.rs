use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;
use wsldesk_core::config::{Config, InputMode, StartupMode, WslProfile};
use wsldesk_core::lifecycle::LifecycleState as State;
use wsldesk_core::rpc::{
    CheckItem, CheckStatus, ClipboardBridgeStatus, ClipboardStatus, HelloResult, PROTOCOL_VERSION,
    PreflightResult, RpcError, RpcId, RpcNotification, RpcResponse, error_code, event, method,
};
use wsldesk_host::coordinator::{
    DesktopSwitch, Focus, HostCoordinator, HostEffect, HostEvent, KeyboardCapture, OpenPath,
    TimerKind, TimerTicket,
};
use wsldesk_host::single_instance::RemoteCommand;
use wsldesk_host::transport::{
    RequestFailure, TransportFailure, TransportFailureKind, WorkerCommandKind, WorkerEvent,
    WorkerEventKind, WorkerTag,
};
use wsldesk_vdesk::WindowHandle;
use wsldesk_win32::display::{MonitorMetrics, Rect};
use wsldesk_win32::input::KeyAction;
use wsldesk_win32::splash::SplashStatus;
use wsldesk_win32::tray::TrayAction;
use wsldesk_win32::window::WindowIdentity;

const TOKEN: &str = "wsldesk-123456789abc";
const NONCE: Uuid = Uuid::from_u128(0x12345678_9abc_4def_8012_3456789abcde);
const RAIL: WindowIdentity = WindowIdentity {
    handle: WindowHandle(10),
    pid: 2,
    thread_id: 3,
    process_created_100ns: 4,
};
const RECREATED: WindowIdentity = WindowIdentity {
    handle: WindowHandle(11),
    ..RAIL
};

fn monitor(width: i32, dpi: u32) -> MonitorMetrics {
    let rect = Rect {
        left: 0,
        top: 0,
        right: width,
        bottom: 1600,
    };
    MonitorMetrics::from_physical_rects(rect, rect, dpi).unwrap()
}

fn focus(linux_desktop_active: bool, foreground: Option<WindowHandle>) -> Focus {
    Focus {
        linux_desktop_active,
        foreground,
    }
}

fn mounted_keyboard(effects: &[HostEffect]) -> KeyboardCapture {
    effects
        .iter()
        .find_map(|effect| match effect {
            HostEffect::SetKeyboard(Some(capture)) => Some(*capture),
            _ => None,
        })
        .expect("expected a mounted keyboard hook")
}

fn timer(effects: &[HostEffect], kind: TimerKind) -> (TimerTicket, Instant) {
    effects
        .iter()
        .find_map(|effect| match effect {
            HostEffect::ArmTimer { ticket, deadline } if ticket.kind == kind => {
                Some((*ticket, *deadline))
            }
            _ => None,
        })
        .expect("expected the named timer")
}

fn request(effects: &[HostEffect], name: &str) -> (WorkerTag, RpcId, Value) {
    effects
        .iter()
        .find_map(|effect| match effect {
            HostEffect::Worker(command) => match &command.kind {
                WorkerCommandKind::Request(request) if request.method == name => Some((
                    command.tag,
                    request.id.clone(),
                    request.params.clone().unwrap_or_default(),
                )),
                _ => None,
            },
            _ => None,
        })
        .expect("expected the named RPC")
}

fn worker_lifecycle_effects(effects: &[HostEffect]) -> usize {
    effects
        .iter()
        .filter(|effect| match effect {
            HostEffect::SyncBundle { .. } | HostEffect::AllocateNonce(_) => true,
            HostEffect::Worker(command) => matches!(
                command.kind,
                WorkerCommandKind::Connect { .. } | WorkerCommandKind::Shutdown
            ),
            _ => false,
        })
        .count()
}

struct Fixture {
    host: HostCoordinator,
    now: Instant,
}

impl Fixture {
    fn new(startup_mode: StartupMode) -> Self {
        let mut config = Config::default();
        config.lifecycle.startup_mode = startup_mode;
        config.wsl.agent_auto_sync = false;
        Self::with_config(config)
    }

    fn with_config(config: Config) -> Self {
        Self {
            host: HostCoordinator::new(config, monitor(2560, 144)),
            now: Instant::now(),
        }
    }

    fn send(&mut self, event: HostEvent) -> Vec<HostEffect> {
        self.host.on_event(event, self.now)
    }

    fn advance(&mut self, duration: Duration) {
        self.now += duration;
    }

    fn fire(&mut self, ticket: TimerTicket, deadline: Instant) -> Vec<HostEffect> {
        self.now = self.now.max(deadline);
        self.send(HostEvent::Timer(ticket))
    }

    fn tag(&self) -> WorkerTag {
        WorkerTag {
            session_gen: self.host.session_gen(),
            display_rev: self.host.display_rev(),
        }
    }

    fn desktop(
        &mut self,
        shell_gen: u64,
        reported: Option<WindowHandle>,
        actual: Focus,
    ) -> Vec<HostEffect> {
        self.send(HostEvent::FocusObserved {
            shell_gen,
            session_gen: self.host.session_gen(),
            reported,
            actual,
        })
    }

    fn worker(&mut self, kind: WorkerEventKind) -> Vec<HostEffect> {
        self.send(HostEvent::Worker(WorkerEvent {
            tag: self.tag(),
            kind,
        }))
    }

    fn reply(&mut self, id: &str, result: Value) -> Vec<HostEffect> {
        self.worker(WorkerEventKind::Reply(RpcResponse::success(
            RpcId::String(id.into()),
            result,
        )))
    }

    fn notify(&mut self, name: &str, params: Value) -> Vec<HostEffect> {
        self.worker(WorkerEventKind::Notification(RpcNotification::new(
            name, params,
        )))
    }

    fn request_start(&mut self) {
        let effects = self.send(HostEvent::SessionNonce {
            session_gen: self.host.session_gen(),
            nonce: NONCE,
        });
        assert!(effects.iter().any(|effect| matches!(effect,
            HostEffect::Worker(command) if matches!(&command.kind,
                WorkerCommandKind::Connect { session_id, .. } if session_id == TOKEN))));
        let effects = self.worker(WorkerEventKind::Connected(HelloResult {
            protocol_version: PROTOCOL_VERSION,
            session_id: TOKEN.into(),
            agent_version: "test".into(),
            uid: Some(1000),
            username: None,
            systemd_running: Some(true),
        }));
        let (_, _, preflight) = request(&effects, method::PREFLIGHT);
        assert_eq!(preflight["clipboard"]["fallback_bridge"], "off");
        let effects = self.reply(
            method::PREFLIGHT,
            json!({
                "profile": "plasma_wayland", "ready": true, "checks": [],
            }),
        );
        let (_, _, start) = request(&effects, method::START_SESSION);
        assert_eq!(start["window_token"], TOKEN);
        assert_eq!(start["clipboard"]["fallback_bridge"], "off");
        assert_eq!(start["clipboard"]["bidirectional_sync"], true);
    }

    fn accept(&mut self) {
        self.request_start();
        self.reply(
            method::START_SESSION,
            json!({
                "status": "starting", "window_token": TOKEN, "wayland_display": "wayland-test",
            }),
        );
    }

    fn spawn_compositor(&mut self) -> Vec<HostEffect> {
        self.notify(
            event::COMPOSITOR_SPAWNED,
            json!({
                "window_token": TOKEN, "wayland_display": "wayland-test", "x11_display": ":1",
            }),
        )
    }

    fn ready(&mut self) -> Vec<HostEffect> {
        self.notify(event::SESSION_READY, json!({
            "window_token": TOKEN, "display_revision": 0, "input": {"alt_tab": "f14", "super_key": "f24"},
        }))
    }

    fn rail(&mut self, identity: WindowIdentity) -> Vec<HostEffect> {
        self.send(HostEvent::RailCaptured {
            session_gen: self.host.session_gen(),
            shell_gen: self.host.shell_gen(),
            window_token: TOKEN.into(),
            identity,
        })
    }

    fn crash(&mut self, reason: &str) -> Vec<HostEffect> {
        self.notify(
            event::COMPOSITOR_EXITED,
            json!({
                "window_token": TOKEN, "exit_code": 1, "reason": reason, "log_tail": [],
            }),
        )
    }
}

fn waiting_window() -> Fixture {
    reach_waiting_window(Fixture::new(StartupMode::LazyOnSwitch))
}

fn reach_waiting_window(mut test: Fixture) -> Fixture {
    test.send(HostEvent::Initialized(focus(false, None)));
    test.desktop(0, None, focus(true, None));
    test.accept();
    assert_eq!(test.host.state(), State::StartingSession);
    let effects = test.spawn_compositor();
    assert!(effects.iter().any(|effect| matches!(effect, HostEffect::ProbeRail { window_token, .. } if window_token == TOKEN)));
    assert_eq!(test.host.state(), State::WaitingWindow);
    test
}

#[test]
fn native_clipboard_starts_once_on_session_ready_and_stops_before_agent_shutdown() {
    let mut test = waiting_window();
    let session_gen = test.host.session_gen();
    let effects = test.ready();
    assert_eq!(
        effects
            .iter()
            .filter(|effect| matches!(effect, HostEffect::StartClipboard { .. }))
            .count(),
        1
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, HostEffect::StartClipboard {
        session_gen: generation, uid: Some(1000), wayland_display, window_token, ..
    } if *generation == session_gen && wayland_display == "wayland-test" && window_token == TOKEN))
    );
    assert!(
        !test
            .ready()
            .iter()
            .any(|effect| matches!(effect, HostEffect::StartClipboard { .. }))
    );

    let effects = test.send(HostEvent::ClipboardStatus {
        session_gen,
        status: ClipboardStatus {
            window_token: TOKEN.into(),
            status: ClipboardBridgeStatus::Degraded,
            reason: Some("clipboard transfer failed".into()),
        },
        terminal: false,
    });
    assert!(effects.iter().any(|effect| matches!(
        effect,
        HostEffect::ReportClipboardStatus(ClipboardStatus {
            status: ClipboardBridgeStatus::Degraded,
            ..
        })
    )));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, HostEffect::StopClipboard))
    );

    let effects = test.send(HostEvent::Command(RemoteCommand::Exit));
    let stop = effects
        .iter()
        .position(|effect| matches!(effect, HostEffect::StopClipboard))
        .unwrap();
    let shutdown = effects
        .iter()
        .position(|effect| {
            matches!(effect,
                HostEffect::Worker(command) if matches!(command.kind, WorkerCommandKind::Shutdown)
            )
        })
        .unwrap();
    assert!(stop < shutdown);
}

fn running() -> Fixture {
    let mut test = waiting_window();
    test.rail(RAIL);
    test.ready();
    assert_eq!(test.host.state(), State::RunningActive);
    test
}

fn starting() -> Fixture {
    let mut test = Fixture::new(StartupMode::EagerOnBoot);
    test.send(HostEvent::Initialized(focus(true, None)));
    test.request_start();
    test
}

fn start_failure(code: i32, data: Option<Value>) -> WorkerEventKind {
    WorkerEventKind::Reply(RpcResponse::failure(
        RpcId::String(method::START_SESSION.into()),
        RpcError {
            code,
            message: "Could not start the session".into(),
            data,
        },
    ))
}

#[test]
fn lazy_idle_starts_no_wsl() {
    let mut test = Fixture {
        host: HostCoordinator::new(Config::default(), monitor(2560, 144)),
        now: Instant::now(),
    };
    let started = test.send(HostEvent::Initialized(focus(false, None)));
    assert_eq!(test.host.state(), State::ReadyIdle);
    assert_eq!(worker_lifecycle_effects(&started), 0);
    assert_eq!(test.host.session_gen(), 0);
    let toggled = test.send(HostEvent::Command(RemoteCommand::Toggle));
    assert_eq!(worker_lifecycle_effects(&toggled), 0);
    test.desktop(0, None, focus(true, None));
    let deployed = test.send(HostEvent::SessionNonce {
        session_gen: 1,
        nonce: NONCE,
    });
    assert!(
        deployed
            .iter()
            .any(|effect| matches!(effect, HostEffect::SyncBundle { session_gen: 1, .. }))
    );
}

#[test]
fn ready_before_rail_and_duplicate_enter_start_once() {
    let mut test = Fixture::new(StartupMode::LazyOnSwitch);
    test.send(HostEvent::Initialized(focus(false, None)));
    let enter = test.desktop(0, None, focus(true, None));
    assert_eq!(worker_lifecycle_effects(&enter), 1);
    assert_eq!(
        worker_lifecycle_effects(&test.desktop(0, None, focus(true, None))),
        0
    );
    test.accept();
    test.spawn_compositor();
    test.ready();
    assert_eq!(test.host.state(), State::WaitingWindow);
    let wrong_rail = test.send(HostEvent::RailCaptured {
        session_gen: 1,
        shell_gen: 0,
        window_token: "wsldesk-other".into(),
        identity: RAIL,
    });
    assert!(wrong_rail.is_empty());
    test.rail(RAIL);
    assert_eq!(test.host.state(), State::RunningActive);
    assert_eq!(test.host.session_gen(), 1);
}

#[test]
fn rail_before_ready_stays_waiting_for_the_agent() {
    let mut test = waiting_window();
    test.rail(RAIL);
    assert_eq!(test.host.state(), State::WaitingWindow);
    let effects = test.ready();
    assert_eq!(test.host.state(), State::RunningActive);
    let hide_splash = effects.iter().position(|effect| {
        matches!(effect, HostEffect::RenderSplash(splash) if !splash.visible && splash.covered)
    });
    let activate = effects
        .iter()
        .position(|effect| matches!(effect, HostEffect::ActivateRail(rail) if *rail == RAIL));
    assert!(hide_splash.unwrap() < activate.unwrap());
    assert!(
        test.desktop(0, None, focus(true, Some(RAIL.handle)))
            .iter()
            .any(|effect| matches!(effect, HostEffect::SetKeyboard(Some(capture)) if capture.rail == Some(RAIL)))
    );
}

#[test]
fn start_session_conflict_recovers_and_retries_after_backoff() {
    let mut test = starting();
    let effects = test.worker(start_failure(error_code::SESSION_CONFLICT, None));
    assert_eq!(test.host.state(), State::Recovering);
    let (retry, deadline) = timer(&effects, TimerKind::RecoveryRetry);
    assert_eq!(deadline - test.now, Duration::from_secs(1));
    assert!(effects.iter().any(|effect| matches!(effect,
        HostEffect::Worker(command) if matches!(&command.kind, WorkerCommandKind::Shutdown))));
    assert!(test.fire(retry, deadline).is_empty());
    let effects = test.worker(WorkerEventKind::Stopped);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, HostEffect::AllocateNonce(2)))
    );
    assert_eq!(test.host.state(), State::StartingSession);

    test.accept();
    test.spawn_compositor();
    test.rail(RAIL);
    test.ready();
    assert_eq!(test.host.state(), State::RunningActive);
}

#[test]
fn other_start_session_runtime_failures_recover() {
    for failure in [
        start_failure(error_code::INVALID_STATE, None),
        start_failure(error_code::INTERNAL_ERROR, None),
        WorkerEventKind::RequestFailed {
            id: RpcId::String(method::START_SESSION.into()),
            error: RequestFailure::TimedOut,
        },
        WorkerEventKind::Failed(TransportFailure {
            kind: TransportFailureKind::Eof,
            message: "WSL agent disconnected".into(),
            stderr_tail: Vec::new(),
        }),
        WorkerEventKind::Reply(RpcResponse::success(
            RpcId::String(method::START_SESSION.into()),
            json!({}),
        )),
    ] {
        let mut test = starting();
        let effects = test.worker(failure);
        assert_eq!(test.host.state(), State::Recovering);
        timer(&effects, TimerKind::RecoveryRetry);
    }
}

#[test]
fn start_session_preflight_errors_show_structured_checks() {
    for (code, status) in [
        (error_code::PREFLIGHT_BLOCKED, CheckStatus::MissingRequired),
        (error_code::PROFILE_UNAVAILABLE, CheckStatus::Unavailable),
    ] {
        let mut test = starting();
        let preflight = PreflightResult {
            profile: WslProfile::PlasmaWayland,
            ready: false,
            checks: vec![CheckItem {
                id: "profile".into(),
                status,
                message: "The requested profile is unavailable".into(),
                remedy: Some("Run the setup wizard".into()),
            }],
        };
        let effects = test.worker(start_failure(
            code,
            Some(serde_json::to_value(&preflight).unwrap()),
        ));
        assert_eq!(test.host.state(), State::PreflightBlocked);
        assert!(effects.iter().any(|effect| matches!(effect,
            HostEffect::RenderSplash(splash) if matches!(&splash.view.status,
                SplashStatus::PreflightBlocked(details) if details.checks == preflight.checks))));
        assert!(!effects.iter().any(|effect| matches!(effect,
            HostEffect::ArmTimer { ticket, .. } if ticket.kind == TimerKind::RecoveryRetry)));
        let windows = test.desktop(0, None, focus(false, None));
        assert!(
            windows
                .iter()
                .any(|effect| matches!(effect, HostEffect::SetKeyboard(None)))
        );
        assert_eq!(
            mounted_keyboard(&test.desktop(0, None, focus(true, None))).rail,
            None
        );
        assert_eq!(test.host.state(), State::PreflightBlocked);
    }
}

#[test]
fn keyboard_mounts_on_starting_splash_and_manual_desktop() {
    for (startup, state) in [
        (StartupMode::LazyOnSwitch, State::StartingSession),
        (StartupMode::Manual, State::DetachedManual),
    ] {
        let mut test = Fixture::new(startup);
        let init = test.send(HostEvent::Initialized(focus(false, None)));
        assert!(
            init.iter()
                .all(|effect| !matches!(effect, HostEffect::SetKeyboard(_)))
        );
        let entered = test.desktop(0, None, focus(true, None));
        assert_eq!(test.host.state(), state);
        assert!(
            entered
                .iter()
                .any(|effect| matches!(effect, HostEffect::RenderSplash(splash) if splash.visible))
        );
        let capture = mounted_keyboard(&entered);
        assert_eq!(capture.rail, None);
        let effects = test.send(HostEvent::KeyAction {
            capture,
            action: KeyAction::ReturnToWindows,
        });
        assert!(matches!(
            effects.as_slice(),
            [HostEffect::SwitchDesktop(DesktopSwitch::Windows)]
        ));
        let left = test.desktop(0, None, focus(false, None));
        assert!(
            left.iter()
                .any(|effect| matches!(effect, HostEffect::SetKeyboard(None)))
        );
        assert_eq!(test.host.state(), state);
    }
}

#[test]
fn passthrough_keeps_keyboard_mounted_without_a_rail_target() {
    let mut config = Config::default();
    config.input.mode = InputMode::Passthrough;
    config.wsl.agent_auto_sync = false;
    let mut test = Fixture::with_config(config);
    test.send(HostEvent::Initialized(focus(false, None)));
    let capture = mounted_keyboard(&test.desktop(0, None, focus(true, None)));
    assert_eq!(capture.rail, None);
    test.accept();
    test.spawn_compositor();
    test.rail(RAIL);
    test.ready();
    assert_eq!(test.host.state(), State::RunningActive);
    let focused = test.desktop(0, None, focus(true, Some(RAIL.handle)));
    assert!(
        focused
            .iter()
            .all(|effect| !matches!(effect, HostEffect::SetKeyboard(_)))
    );
    let returned = test.send(HostEvent::KeyAction {
        capture,
        action: KeyAction::ReturnToWindows,
    });
    assert!(matches!(
        returned.as_slice(),
        [HostEffect::SwitchDesktop(DesktopSwitch::Windows)]
    ));
    let left = test.desktop(0, None, focus(false, None));
    assert!(
        left.iter()
            .any(|effect| matches!(effect, HostEffect::SetKeyboard(None)))
    );
    assert_eq!(test.host.state(), State::RunningBackground);
}

#[test]
fn win_d_switches_to_windows_with_the_running_session_and_takeover_available() {
    for keep_alive in [true, false] {
        let mut config = Config::default();
        config.lifecycle.keep_alive_in_background = keep_alive;
        config.wsl.agent_auto_sync = false;
        let mut test = reach_waiting_window(Fixture::with_config(config));
        test.rail(RAIL);
        test.ready();
        let capture = mounted_keyboard(&test.desktop(0, None, focus(true, Some(RAIL.handle))));
        assert_eq!(capture.rail, Some(RAIL));
        let effects = test.send(HostEvent::KeyAction {
            capture,
            action: KeyAction::ReturnToWindows,
        });
        assert!(
            matches!(effects.as_slice(), [HostEffect::SetKeyboard(Some(escape)), HostEffect::SwitchDesktop(DesktopSwitch::Windows)] if escape.rail.is_none())
        );
        let left = test.desktop(0, None, focus(false, None));
        assert!(
            left.iter()
                .any(|effect| matches!(effect, HostEffect::SetKeyboard(None)))
        );
        assert_eq!(test.host.state(), State::RunningBackground);
        let reentered = test.desktop(0, None, focus(true, Some(RAIL.handle)));
        assert_eq!(mounted_keyboard(&reentered), capture);
        assert_eq!(test.host.state(), State::RunningActive);
        assert_eq!(test.host.session_gen(), capture.session_gen);
        assert_eq!(worker_lifecycle_effects(&left), 0);
        assert_eq!(worker_lifecycle_effects(&reentered), 0);

        test.send(HostEvent::KeyAction {
            capture,
            action: KeyAction::ReturnToWindows,
        });
        test.send(HostEvent::DesktopSwitchSkipped);
        test.desktop(0, None, focus(false, None));
        assert_eq!(
            test.host.state(),
            if keep_alive {
                State::RunningBackground
            } else {
                State::Stopping
            }
        );
    }
}

#[test]
fn tray_opens_config_and_logs_after_switching_to_windows() {
    for (action, path) in [
        (TrayAction::OpenConfig, OpenPath::Config),
        (TrayAction::OpenLogs, OpenPath::Logs),
    ] {
        let mut test = running();
        let effects = test.send(HostEvent::Tray(action));
        assert!(matches!(effects.as_slice(),
            [HostEffect::SwitchDesktop(DesktopSwitch::Windows), HostEffect::Open(opened)]
                if *opened == path));

        test.desktop(0, None, focus(false, None));
        let effects = test.send(HostEvent::Tray(action));
        assert!(matches!(effects.as_slice(), [HostEffect::Open(opened)] if *opened == path));
    }
}

#[test]
fn stop_exit_retry_race_reaps_one_generation() {
    let mut test = running();
    let crash = test.crash("kwin");
    let (retry, deadline) = timer(&crash, TimerKind::RecoveryRetry);
    assert_eq!(worker_lifecycle_effects(&crash), 1);
    assert_eq!(test.host.state(), State::Recovering);
    for command in [
        RemoteCommand::Stop,
        RemoteCommand::Exit,
        RemoteCommand::Restart,
    ] {
        assert_eq!(
            worker_lifecycle_effects(&test.send(HostEvent::Command(command))),
            0
        );
    }
    assert!(test.fire(retry, deadline).is_empty());
    let done = test.worker(WorkerEventKind::Stopped);
    assert!(
        done.iter()
            .any(|effect| matches!(effect, HostEffect::FinishExit))
    );
    assert_eq!(test.host.state(), State::Exited);
    assert_eq!(test.host.session_gen(), 1);
    assert!(test.worker(WorkerEventKind::Stopped).is_empty());
}

#[test]
fn same_token_rail_recreate_recaptures_without_restart() {
    let mut test = running();
    test.desktop(0, Some(RAIL.handle), focus(true, Some(RAIL.handle)));
    let lost = test.send(HostEvent::RailLost {
        session_gen: 1,
        identity: RAIL,
    });
    assert_eq!(mounted_keyboard(&lost).rail, None);
    assert_eq!(worker_lifecycle_effects(&lost), 0);
    test.advance(Duration::from_secs(4));
    assert!(
        test.send(HostEvent::RailCaptured {
            session_gen: 0,
            shell_gen: 0,
            window_token: TOKEN.into(),
            identity: RAIL,
        })
        .is_empty()
    );
    let effects = test.rail(RECREATED);
    assert_eq!(worker_lifecycle_effects(&effects), 0);
    let armed = test.desktop(0, None, focus(true, Some(RECREATED.handle)));
    assert!(armed.iter().any(|effect| matches!(effect, HostEffect::SetKeyboard(Some(capture))
        if capture.rail == Some(RECREATED) && capture.input.alt_tab == wsldesk_core::rpc::AltTabRoute::F14)));
    assert_eq!(test.host.state(), State::RunningActive);
    assert_eq!(test.host.session_gen(), 1);
}

#[test]
fn queued_old_foreground_event_cannot_arm() {
    let mut test = running();
    let stale = test.desktop(0, Some(RAIL.handle), focus(true, Some(WindowHandle(99))));
    assert!(
        !stale
            .iter()
            .any(|effect| matches!(effect, HostEffect::SetKeyboard(Some(_))))
    );
    let stale = test.desktop(0, Some(RAIL.handle), focus(false, Some(RAIL.handle)));
    assert!(
        !stale
            .iter()
            .any(|effect| matches!(effect, HostEffect::SetKeyboard(Some(_))))
    );
    assert_eq!(test.host.state(), State::RunningBackground);
    assert!(
        test.desktop(0, Some(RAIL.handle), focus(true, Some(RAIL.handle)))
            .iter()
            .any(|effect| matches!(effect, HostEffect::SetKeyboard(Some(_))))
    );
}

#[test]
fn explorer_restart_does_not_restart_plasma() {
    let mut test = running();
    test.desktop(0, None, focus(true, Some(RAIL.handle)));
    let disconnect = test.send(HostEvent::TaskbarCreated);
    assert!(
        disconnect
            .iter()
            .any(|effect| matches!(effect, HostEffect::SetKeyboard(None)))
    );
    assert!(
        disconnect
            .iter()
            .any(|effect| matches!(effect, HostEffect::DisconnectShell(1)))
    );
    assert_eq!(worker_lifecycle_effects(&disconnect), 0);
    assert!(test.desktop(0, None, focus(false, None)).is_empty());
    let (ticket, deadline) = timer(&disconnect, TimerKind::ExplorerReconnect);
    assert_eq!(deadline - test.now, Duration::from_millis(250));
    assert!(
        test.fire(ticket, deadline)
            .iter()
            .any(|effect| matches!(effect, HostEffect::ReconnectShell(1)))
    );
    let again = test.send(HostEvent::ShellReconnected {
        shell_gen: 1,
        result: Err("RPC unavailable".into()),
    });
    let (ticket, deadline) = timer(&again, TimerKind::ExplorerReconnect);
    assert_eq!(deadline - test.now, Duration::from_millis(500));
    test.fire(ticket, deadline);
    let result = test.send(HostEvent::ShellReconnected {
        shell_gen: 1,
        result: Ok(focus(true, Some(RAIL.handle))),
    });
    assert_eq!(
        result
            .iter()
            .filter(|effect| matches!(effect, HostEffect::SyncTray(1)))
            .count(),
        1
    );
    assert_eq!(worker_lifecycle_effects(&result), 0);
    assert_eq!(test.host.state(), State::RunningActive);
    assert_eq!(test.host.session_gen(), 1);
    assert_eq!(test.host.shell_gen(), 1);
    let tray_failure = test.send(HostEvent::TraySyncFailed {
        shell_gen: 1,
        error: "Notification area is still starting".into(),
    });
    let (retry, deadline) = timer(&tray_failure, TimerKind::TrayRetry);
    assert_eq!(deadline - test.now, Duration::from_millis(250));
    assert!(matches!(
        test.fire(retry, deadline).as_slice(),
        [HostEffect::SyncTray(1)]
    ));
    assert!(test.send(HostEvent::Timer(retry)).is_empty());
    assert!(
        test.send(HostEvent::ShellReconnected {
            shell_gen: 1,
            result: Ok(focus(true, None))
        })
        .is_empty()
    );
}

#[test]
fn tray_retries_are_bounded_and_fenced_by_shell_generation() {
    let mut test = Fixture::new(StartupMode::LazyOnSwitch);
    test.send(HostEvent::Initialized(focus(false, None)));
    let failure = |shell_gen| HostEvent::TraySyncFailed {
        shell_gen,
        error: "Notification area is not ready".into(),
    };
    for delay_ms in [250, 500, 1000, 2000, 2000] {
        let effects = test.send(failure(0));
        let (retry, deadline) = timer(&effects, TimerKind::TrayRetry);
        assert_eq!(deadline - test.now, Duration::from_millis(delay_ms));
        assert!(matches!(
            test.fire(retry, deadline).as_slice(),
            [HostEffect::SyncTray(0)]
        ));
    }
    assert!(matches!(
        test.send(failure(0)).as_slice(),
        [HostEffect::Warn(_)]
    ));

    let disconnect = test.send(HostEvent::TaskbarCreated);
    let (reconnect, deadline) = timer(&disconnect, TimerKind::ExplorerReconnect);
    test.fire(reconnect, deadline);
    test.send(HostEvent::ShellReconnected {
        shell_gen: 1,
        result: Ok(focus(false, None)),
    });
    assert!(test.send(failure(0)).is_empty());
    let effects = test.send(failure(1));
    let (_, deadline) = timer(&effects, TimerKind::TrayRetry);
    assert_eq!(deadline - test.now, Duration::from_millis(250));
}

#[test]
fn resume_discards_stale_heartbeat_and_timer() {
    let mut test = running();
    test.send(HostEvent::Suspended);
    let first_resume = test.send(HostEvent::Resumed);
    let (tag, old_ping, _) = request(&first_resume, method::PING);
    let (old_timer, old_deadline) = timer(&first_resume, TimerKind::Heartbeat);
    test.send(HostEvent::Suspended);
    test.advance(Duration::from_secs(50));
    let resume = test.send(HostEvent::Resumed);
    let (_, fresh_ping, _) = request(&resume, method::PING);
    assert_ne!(old_ping, fresh_ping);
    assert!(test.fire(old_timer, old_deadline).is_empty());
    assert!(
        test.send(HostEvent::Worker(WorkerEvent {
            tag,
            kind: WorkerEventKind::RequestFailed {
                id: old_ping,
                error: RequestFailure::TimedOut
            },
        }))
        .is_empty()
    );
    let still_running = test.worker(WorkerEventKind::RequestFailed {
        id: fresh_ping,
        error: RequestFailure::TimedOut,
    });
    assert_eq!(worker_lifecycle_effects(&still_running), 0);
    assert_eq!(test.host.state(), State::RunningActive);
    let crash = test.crash("kwin");
    let (old_retry, deadline) = timer(&crash, TimerKind::RecoveryRetry);
    test.send(HostEvent::Suspended);
    test.advance(Duration::from_secs(50));
    let resumed = test.send(HostEvent::Resumed);
    let (fresh_retry, _) = timer(&resumed, TimerKind::RecoveryRetry);
    assert_ne!(fresh_retry, old_retry);
    assert!(test.fire(old_retry, deadline).is_empty());
    assert_eq!(test.host.session_gen(), 1);
    let done = test.worker(WorkerEventKind::Stopped);
    assert!(
        done.iter()
            .any(|effect| matches!(effect, HostEffect::AllocateNonce(2)))
    );
}

#[test]
fn display_debounce_and_revision_fence_out_of_order_updates() {
    let mut test = running();
    let mut updates = Vec::new();
    for (width, dpi) in [(2280, 120), (2560, 168)] {
        let changed = test.send(HostEvent::DisplayChanged);
        let (stale, old_deadline) = timer(&changed, TimerKind::DisplayDebounce);
        test.advance(Duration::from_millis(40));
        let changed = test.send(HostEvent::DisplayChanged);
        let (ticket, deadline) = timer(&changed, TimerKind::DisplayDebounce);
        assert!(test.fire(stale, old_deadline).is_empty());
        assert!(
            test.fire(ticket, deadline).iter().any(
                |effect| matches!(effect, HostEffect::RefreshMonitor(value) if *value == ticket)
            )
        );
        let effects = test.send(HostEvent::MonitorRefreshed {
            ticket,
            monitor: monitor(width, dpi),
        });
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, HostEffect::PlaceWindows(_)))
        );
        updates.push(request(&effects, method::UPDATE_DISPLAY));
    }
    let (tag1, id1, params1) = &updates[0];
    let (tag2, id2, params2) = &updates[1];
    assert_ne!(id1, id2);
    assert_eq!(params2["revision"], 2);
    assert_eq!(params2["display"]["scale_factor"], 1.75);
    let update_result = |id: &RpcId, params: &Value, requires_restart: bool| {
        WorkerEventKind::Reply(RpcResponse::success(
            id.clone(),
            json!({
                "window_token": TOKEN, "revision": params["revision"], "display": params["display"],
                "applied": !requires_restart, "requires_restart": requires_restart,
            }),
        ))
    };
    test.send(HostEvent::Worker(WorkerEvent {
        tag: *tag2,
        kind: update_result(id2, params2, false),
    }));
    assert!(
        test.send(HostEvent::Worker(WorkerEvent {
            tag: *tag1,
            kind: update_result(id1, params1, true)
        }))
        .is_empty()
    );
    assert_eq!(test.host.state(), State::RunningActive);
}

#[test]
fn eager_starts_and_manual_logout_returns_to_detached() {
    let mut eager = Fixture::new(StartupMode::EagerOnBoot);
    assert_eq!(
        worker_lifecycle_effects(&eager.send(HostEvent::Initialized(focus(false, None)))),
        1
    );
    let mut manual = Fixture::new(StartupMode::Manual);
    assert_eq!(
        worker_lifecycle_effects(&manual.send(HostEvent::Initialized(focus(false, None)))),
        0
    );
    assert_eq!(
        worker_lifecycle_effects(&manual.desktop(0, None, focus(true, None))),
        0
    );
    assert_eq!(manual.host.state(), State::DetachedManual);
    manual.send(HostEvent::Command(RemoteCommand::Start));
    manual.accept();
    manual.spawn_compositor();
    manual.rail(RAIL);
    manual.ready();
    let logout = manual.crash("logout");
    assert!(logout.iter().all(|effect| !matches!(effect, HostEffect::ArmTimer { ticket, .. } if ticket.kind == TimerKind::RecoveryRetry)));
    manual.worker(WorkerEventKind::Stopped);
    assert_eq!(manual.host.state(), State::DetachedManual);
}

#[test]
fn third_crash_in_a_minute_stays_on_the_error_overlay() {
    let mut test = running();
    for generation in 1..=3 {
        let crash = test.crash("kwin");
        let (ticket, deadline) = timer(&crash, TimerKind::RecoveryRetry);
        assert_eq!(
            deadline - test.now,
            Duration::from_secs(match generation {
                1 => 1,
                2 => 2,
                _ => 0,
            })
        );
        test.fire(ticket, deadline);
        let reaped = test.worker(WorkerEventKind::Stopped);
        if generation == 3 {
            assert_eq!(test.host.state(), State::ErrorOverlay);
            assert!(reaped.iter().any(|effect| matches!(effect, HostEffect::RenderSplash(presentation)
                if presentation.view.actions.contains(&wsldesk_win32::splash::SplashAction::OpenEnvironmentWizard))));
            let left = test.desktop(0, None, focus(false, None));
            assert!(
                left.iter()
                    .any(|effect| matches!(effect, HostEffect::SetKeyboard(None)))
            );
            let capture = mounted_keyboard(&test.desktop(0, None, focus(true, None)));
            assert_eq!(capture.rail, None);
            assert_eq!(test.host.state(), State::ErrorOverlay);
            let returned = test.send(HostEvent::KeyAction {
                capture,
                action: KeyAction::ReturnToWindows,
            });
            assert!(matches!(
                returned.as_slice(),
                [HostEffect::SwitchDesktop(DesktopSwitch::Windows)]
            ));
        } else {
            assert_eq!(test.host.state(), State::StartingSession);
            assert_eq!(test.host.session_gen(), generation + 1);
            test.accept();
            test.spawn_compositor();
            test.rail(RAIL);
            test.ready();
        }
    }
}
