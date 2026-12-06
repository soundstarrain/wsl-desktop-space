use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use wsldesk_core::config::{
    ClipboardConfig, ClipboardFallback, Config, ConfigError, LifecycleConfig, StartupMode,
    WslProfile, render_default_toml,
};
use wsldesk_core::lifecycle::{LifecycleEvent as Event, LifecycleState as State, StateMachine};
use wsldesk_core::rpc::{
    ActivateShortcutParams, ActivateShortcutResult, AltTabRoute, ClipboardBridgeStatus,
    ClipboardStatus, CompositorExited, CompositorSpawned, ExitReason, HelloParams, HelloResult,
    MAX_FRAME_BYTES, MAX_LOG_LINE_BYTES, MAX_LOG_TAIL_LINES, PROTOCOL_VERSION, PhaseProgress,
    PingParams, PingResult, PreflightParams, PreflightResult, RpcId, RpcNotification, RpcRequest,
    RpcResponse, SessionInput, SessionReady, SessionStartStatus, ShortcutAction, ShutdownParams,
    ShutdownResult, StartSessionParams, StartSessionResult, SuperKeyRoute, UpdateDisplayParams,
    UpdateDisplayResult, decode_line, encode_line, error_code, event, method, sanitize_log_tail,
};
use wsldesk_core::state::{RuntimeState, STATE_SCHEMA_VERSION, StateError};

const VECTORS: &str = include_str!("fixtures/protocol.ndjson");

#[test]
fn wsl_user_is_optional_and_validated() {
    let rendered = render_default_toml().unwrap();
    let default = Config::parse(&rendered).unwrap();
    assert_eq!(default.schema_version, 1);
    assert_eq!(default.wsl.user, None);
    let rendered: toml::Table = toml::from_str(&rendered).unwrap();
    assert!(rendered["wsl"].get("user").is_none());

    let max_name = "a".repeat(63);
    let max_with_suffix = format!("{max_name}$");
    for user in ["a", "_", "desktop.user_1-$", &max_name, &max_with_suffix] {
        let config = Config::parse(&format!("[wsl]\nuser = '{user}'\n")).unwrap();
        assert_eq!(config.wsl.user.as_deref(), Some(user));
        assert_eq!(
            Config::parse(&toml::to_string(&config).unwrap()).unwrap(),
            config
        );
    }
    let too_many_name_chars = "a".repeat(64);
    let too_long = format!("{too_many_name_chars}$");
    for user in [
        "",
        "root",
        "Root",
        "0user",
        "-user",
        "a b",
        "a/b",
        r"a\b",
        "a$b",
        "a$$",
        "üser",
        &too_many_name_chars,
        &too_long,
    ] {
        assert!(
            matches!(
                Config::parse(&format!("[wsl]\nuser = '{user}'\n")),
                Err(ConfigError::Validation {
                    field: "wsl.user",
                    ..
                })
            ),
            "accepted {user:?}"
        );
    }
}

#[test]
fn clipboard_auto_requires_bridge_for_plasma() {
    for (bidirectional_sync, fallback_bridge, enabled) in [
        (true, ClipboardFallback::Auto, true),
        (true, ClipboardFallback::Always, true),
        (true, ClipboardFallback::Off, false),
        (false, ClipboardFallback::Auto, false),
        (false, ClipboardFallback::Always, false),
        (false, ClipboardFallback::Off, false),
    ] {
        let config = ClipboardConfig {
            bidirectional_sync,
            fallback_bridge,
        };
        assert_eq!(config.bridge_enabled(WslProfile::PlasmaWayland), enabled);
    }
}

fn wire_roundtrip<T: DeserializeOwned + Serialize>(line: &str, expected: &Value) {
    let typed: T = decode_line(line).unwrap();
    assert_eq!(
        &decode_line::<Value>(&encode_line(&typed).unwrap()).unwrap(),
        expected
    );
}

#[test]
fn shared_vectors_cover_every_method_result_error_and_notification() {
    let frames: Vec<_> = VECTORS
        .lines()
        .map(|line| (line, decode_line::<Value>(line).unwrap()))
        .collect();
    let mut pending = BTreeMap::new();
    let mut methods = BTreeSet::new();
    let mut events = BTreeSet::new();
    let mut errors = BTreeSet::new();
    for (line, frame) in &frames {
        let name = frame["method"].as_str();
        if frame.get("error").is_some() {
            wire_roundtrip::<RpcResponse>(line, frame);
            let RpcResponse::Failure { error, .. } = decode_line::<RpcResponse>(line).unwrap()
            else {
                panic!("expected error response: {line}");
            };
            match error.code {
                error_code::VERSION_MISMATCH => {
                    assert_eq!(error.data, Some(json!({ "supported": PROTOCOL_VERSION })));
                }
                error_code::PREFLIGHT_BLOCKED | error_code::PROFILE_UNAVAILABLE => {
                    let result: PreflightResult =
                        serde_json::from_value(error.data.unwrap()).unwrap();
                    assert!(!result.ready);
                }
                _ => {}
            }
            assert!(errors.insert(error.code));
        } else if frame.get("result").is_some() {
            match pending.remove(&frame["id"].to_string()).unwrap() {
                method::HELLO => wire_roundtrip::<RpcResponse<HelloResult>>(line, frame),
                method::PREFLIGHT => wire_roundtrip::<RpcResponse<PreflightResult>>(line, frame),
                method::START_SESSION => {
                    wire_roundtrip::<RpcResponse<StartSessionResult>>(line, frame)
                }
                method::UPDATE_DISPLAY => {
                    wire_roundtrip::<RpcResponse<UpdateDisplayResult>>(line, frame)
                }
                method::ACTIVATE_SHORTCUT => {
                    wire_roundtrip::<RpcResponse<ActivateShortcutResult>>(line, frame)
                }
                method::PING => wire_roundtrip::<RpcResponse<PingResult>>(line, frame),
                method::SHUTDOWN => wire_roundtrip::<RpcResponse<ShutdownResult>>(line, frame),
                method => panic!("unexpected method {method}"),
            }
        } else if let Some(id) = frame.get("id") {
            let name = name.unwrap();
            match name {
                method::HELLO => wire_roundtrip::<RpcRequest<HelloParams>>(line, frame),
                method::PREFLIGHT => wire_roundtrip::<RpcRequest<PreflightParams>>(line, frame),
                method::START_SESSION => {
                    wire_roundtrip::<RpcRequest<StartSessionParams>>(line, frame)
                }
                method::UPDATE_DISPLAY => {
                    wire_roundtrip::<RpcRequest<UpdateDisplayParams>>(line, frame)
                }
                method::ACTIVATE_SHORTCUT => {
                    wire_roundtrip::<RpcRequest<ActivateShortcutParams>>(line, frame)
                }
                method::PING => wire_roundtrip::<RpcRequest<PingParams>>(line, frame),
                method::SHUTDOWN => wire_roundtrip::<RpcRequest<ShutdownParams>>(line, frame),
                _ => panic!("unexpected method {name}"),
            }
            methods.insert(name);
            assert!(pending.insert(id.to_string(), name).is_none());
        } else {
            let name = name.unwrap();
            match name {
                event::PHASE_PROGRESS => {
                    wire_roundtrip::<RpcNotification<PhaseProgress>>(line, frame)
                }
                event::COMPOSITOR_SPAWNED => {
                    wire_roundtrip::<RpcNotification<CompositorSpawned>>(line, frame)
                }
                event::SESSION_READY => {
                    wire_roundtrip::<RpcNotification<SessionReady>>(line, frame)
                }
                event::CLIPBOARD_STATUS => {
                    wire_roundtrip::<RpcNotification<ClipboardStatus>>(line, frame)
                }
                event::COMPOSITOR_EXITED => {
                    wire_roundtrip::<RpcNotification<CompositorExited>>(line, frame)
                }
                _ => panic!("unexpected notification {name}"),
            }
            events.insert(name);
        }
    }
    assert!(pending.is_empty());
    assert_eq!(
        methods,
        BTreeSet::from([
            method::HELLO,
            method::PREFLIGHT,
            method::START_SESSION,
            method::UPDATE_DISPLAY,
            method::ACTIVATE_SHORTCUT,
            method::PING,
            method::SHUTDOWN,
        ])
    );
    assert_eq!(
        events,
        BTreeSet::from([
            event::PHASE_PROGRESS,
            event::COMPOSITOR_SPAWNED,
            event::SESSION_READY,
            event::CLIPBOARD_STATUS,
            event::COMPOSITOR_EXITED,
        ])
    );
    assert_eq!(
        errors,
        BTreeSet::from([
            error_code::PARSE_ERROR,
            error_code::INVALID_REQUEST,
            error_code::METHOD_NOT_FOUND,
            error_code::INVALID_PARAMS,
            error_code::INTERNAL_ERROR,
            error_code::VERSION_MISMATCH,
            error_code::PREFLIGHT_BLOCKED,
            error_code::PROFILE_UNAVAILABLE,
            error_code::SESSION_CONFLICT,
            error_code::INVALID_STATE,
            error_code::ACTION_UNAVAILABLE,
        ])
    );
}

#[test]
fn start_ready_and_display_vectors() {
    let frames: Vec<Value> = VECTORS
        .lines()
        .map(|line| decode_line(line).unwrap())
        .collect();
    let request = |id: &str| {
        frames
            .iter()
            .position(|frame| frame["id"] == id && frame.get("method").is_some())
            .unwrap()
    };
    let response = |id: &str| {
        frames
            .iter()
            .position(|frame| frame["id"] == id && frame.get("result").is_some())
            .unwrap()
    };
    let start_at = request("start-1");
    let ack_at = response("start-1");
    let ready_at = frames
        .iter()
        .position(|frame| frame["method"] == event::SESSION_READY)
        .unwrap();
    assert!(start_at < ack_at && ack_at < ready_at);
    let start: StartSessionParams =
        serde_json::from_value(frames[start_at]["params"].clone()).unwrap();
    let ack: StartSessionResult = serde_json::from_value(frames[ack_at]["result"].clone()).unwrap();
    let ready: SessionReady = serde_json::from_value(frames[ready_at]["params"].clone()).unwrap();
    assert_eq!(ack.status, SessionStartStatus::Starting);
    assert_eq!(ack.window_token, start.window_token);
    assert_eq!(ready.window_token, start.window_token);
    assert_eq!(ready.display_revision, start.display_revision);
    assert_eq!(Some(ready.input), start.input);
    assert_eq!(ready.input, SessionInput::default());
    assert!(frames[ack_at]["result"].get("command").is_none());
    for (index, frame) in frames.iter().enumerate() {
        if frame.get("id").is_none() && frame["params"]["window_token"] == start.window_token {
            assert!(ack_at < index);
        }
    }

    let update: UpdateDisplayParams =
        serde_json::from_value(frames[request("display-1")]["params"].clone()).unwrap();
    let updated: UpdateDisplayResult =
        serde_json::from_value(frames[response("display-1")]["result"].clone()).unwrap();
    assert!(update.revision > u64::from(u32::MAX));
    assert_eq!(update.revision, ready.display_revision + 1);
    assert_eq!(update.window_token, ready.window_token);
    assert_eq!(updated.window_token, update.window_token);
    assert_eq!(updated.revision, update.revision);
    assert_eq!(updated.display, update.display);
    assert!(updated.applied);
    assert!(!updated.requires_restart);

    for (id, action) in [
        ("shortcut-next", ShortcutAction::TaskSwitchNext),
        ("shortcut-previous", ShortcutAction::TaskSwitchPrevious),
        ("shortcut-launcher", ShortcutAction::LauncherActivate),
    ] {
        let params: ActivateShortcutParams =
            serde_json::from_value(frames[request(id)]["params"].clone()).unwrap();
        assert_eq!(params.action, action);
    }
}

#[test]
fn optional_fields_default_and_results_accept_additive_fields() {
    let hello: HelloResult = decode_line(
        r#"{"protocol_version":1,"session_id":"s","agent_version":"0.1","future":true}"#,
    )
    .unwrap();
    assert_eq!(
        (hello.uid, hello.username, hello.systemd_running),
        (None, None, None)
    );
    let preflight: PreflightParams = decode_line(r#"{"profile":"plasma_wayland"}"#).unwrap();
    assert_eq!(
        (preflight.clipboard, preflight.ime, preflight.input),
        (None, None, None)
    );
    let start: StartSessionParams = decode_line(r#"{"profile":"plasma_wayland","window_token":"w-1","display":{"physical_width":2560,"physical_height":1600,"scale_factor":1.5},"clipboard":{},"ime":{}}"#).unwrap();
    assert_eq!(start.display_revision, 0);
    assert_eq!(start.input, None);
    let defaults: SessionInput = decode_line("{}").unwrap();
    assert_eq!(defaults.alt_tab, AltTabRoute::F19);
    assert_eq!(defaults.super_key, SuperKeyRoute::F24);
    let legacy: PhaseProgress =
        decode_line(r#"{"phase":"checking_env","message":"Checking"}"#).unwrap();
    assert!(legacy.window_token.is_empty());
    assert!(
        decode_line::<PhaseProgress>(
            r#"{"window_token":"WSLDESK_HOST::w-1","phase":"checking_env","message":"Checking"}"#
        )
        .is_err()
    );
    assert_eq!(
        decode_line::<ClipboardStatus>(r#"{"window_token":"w-1","status":"disabled"}"#).unwrap(),
        ClipboardStatus {
            window_token: "w-1".into(),
            status: ClipboardBridgeStatus::Disabled,
            reason: None
        }
    );
    let shutdown = RpcResponse::success(
        RpcId::Null,
        ShutdownResult {
            stopped: true,
            detail: None,
        },
    );
    assert_eq!(
        serde_json::to_value(shutdown).unwrap(),
        json!({"jsonrpc":"2.0","id":null,"result":{"stopped":true}})
    );
}

#[test]
fn frame_and_exit_log_limits_are_byte_based() {
    let exact = "a".repeat(MAX_FRAME_BYTES - 3);
    let frame = encode_line(&exact).unwrap();
    assert_eq!(frame.len(), MAX_FRAME_BYTES);
    assert_eq!(decode_line::<String>(&frame).unwrap(), exact);
    assert!(encode_line(&(exact + "a")).is_err());
    let oversized = format!(" {frame}");
    assert!(decode_line::<String>(&oversized).is_err());

    let mut lines: Vec<String> = (0..35).map(|n| format!("line {n}")).collect();
    lines.push("bad\u{1b}[31m\r\nline".into());
    lines.push("Password: test-value".into());
    lines.push("界".repeat(MAX_LOG_LINE_BYTES));
    let sanitized = sanitize_log_tail(&lines);
    assert_eq!(sanitized.len(), MAX_LOG_TAIL_LINES);
    assert_eq!(sanitized[0], "line 8");
    assert_eq!(&sanitized[27..29], ["bad [31m  line", "[redacted]"]);
    assert_eq!(sanitized[29].len(), 510);
    let exit = CompositorExited {
        window_token: "w-1".into(),
        exit_code: None,
        reason: ExitReason::Kwin,
        log_tail: lines.clone(),
    };
    assert_eq!(
        decode_line::<CompositorExited>(&encode_line(&exit).unwrap())
            .unwrap()
            .log_tail,
        sanitized
    );
    let inbound = json!({"window_token":"w-1","exit_code":null,"reason":"kwin","log_tail":lines});
    assert_eq!(
        serde_json::from_value::<CompositorExited>(inbound)
            .unwrap()
            .log_tail,
        sanitized
    );
}

#[test]
fn recovery_waits_for_cleanup_and_retry_deadline() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    for cleanup_first in [true, false] {
        let mut machine = StateMachine::new(LifecycleConfig {
            startup_mode: StartupMode::EagerOnBoot,
            ..LifecycleConfig::default()
        });
        for (event, next) in [
            (Event::Initialized, State::StartingSession),
            (Event::CompositorSpawned, State::WaitingWindow),
            (
                Event::WindowReady {
                    linux_desktop_active: false,
                },
                State::RunningBackground,
            ),
            (Event::DisplayReset, State::Recovering),
        ] {
            assert_eq!(machine.apply(event, start), Ok(next));
        }
        assert_eq!(machine.retry_at(), Some(deadline));
        let (first, first_at, second) = if cleanup_first {
            (Event::CleanupFinished, start, Event::RetryDue)
        } else {
            (Event::RetryDue, deadline, Event::CleanupFinished)
        };
        assert_eq!(machine.apply(first, first_at), Ok(State::Recovering));
        assert_eq!(machine.apply(second, deadline), Ok(State::StartingSession));
        assert_eq!(machine.retry_at(), None);
    }
}

#[test]
fn logout_does_not_consume_crash_budget() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    let mut machine = StateMachine::new(LifecycleConfig {
        max_restarts_per_minute: 1,
        ..LifecycleConfig::default()
    });
    assert_eq!(
        machine.apply(Event::Initialized, start),
        Ok(State::ReadyIdle)
    );
    assert_eq!(
        machine.apply(Event::EnterRequested, start),
        Ok(State::StartingSession)
    );

    let logout = Event::from(ExitReason::Logout);
    let crash = Event::from(ExitReason::Kwin);
    let log_out_then_crash = |machine: &mut StateMachine, now| {
        for (event, next) in [
            (Event::CompositorSpawned, State::WaitingWindow),
            (
                Event::WindowReady {
                    linux_desktop_active: true,
                },
                State::RunningActive,
            ),
            (logout, State::Stopping),
            (Event::CleanupFinished, State::ReadyIdle),
            (Event::EnterRequested, State::StartingSession),
            (crash, State::Recovering),
        ] {
            assert_eq!(machine.apply(event, now), Ok(next));
        }
    };

    log_out_then_crash(&mut machine, start);
    assert_eq!(machine.retry_at(), Some(deadline));
    assert_eq!(
        machine.apply(Event::CleanupFinished, start),
        Ok(State::Recovering)
    );
    assert_eq!(
        machine.apply(Event::RetryDue, deadline),
        Ok(State::StartingSession)
    );

    log_out_then_crash(&mut machine, deadline);
    assert_eq!(machine.retry_at(), Some(deadline));
    assert_eq!(
        machine.apply(Event::CleanupFinished, deadline),
        Ok(State::ErrorOverlay)
    );
}

#[test]
fn manual_stop_returns_to_detached_manual() {
    let now = Instant::now();
    let mut machine = StateMachine::new(LifecycleConfig {
        startup_mode: StartupMode::Manual,
        ..LifecycleConfig::default()
    });
    for (event, next) in [
        (Event::Initialized, State::DetachedManual),
        (Event::ManualStartRequested, State::StartingSession),
        (Event::CompositorSpawned, State::WaitingWindow),
        (
            Event::WindowReady {
                linux_desktop_active: true,
            },
            State::RunningActive,
        ),
        (Event::StopRequested, State::Stopping),
        (Event::CleanupFinished, State::DetachedManual),
    ] {
        assert_eq!(machine.apply(event, now), Ok(next));
    }
    assert!(machine.apply(Event::LinuxDesktopEntered, now).is_err());
    assert_eq!(
        machine.apply(Event::ManualStartRequested, now),
        Ok(State::StartingSession)
    );
}

#[test]
fn runtime_state_roundtrip() {
    let state = RuntimeState {
        schema_version: STATE_SCHEMA_VERSION,
        revision: 42,
        host_pid: 1234,
        linux_desktop_id: Some("d4bcc024-13b6-4af9-8904-fb899da390b3".into()),
        linux_desktop_name: Some("Linux 桌面".into()),
        distro: "Ubuntu-26.04".into(),
        wsl_user: Some("desktop_user".into()),
        active_session_id: Some("session-42".into()),
        active_window_token: Some("wsldesk-0123456789ab".into()),
        updated_at_unix_ms: 1_796_515_200_000,
    };
    let json = state.to_json().unwrap();
    assert_eq!(RuntimeState::parse(&json).unwrap(), state);
    let idle = RuntimeState::parse(r#"{"schema_version":1,"revision":0,"host_pid":1234,"distro":"Ubuntu","updated_at_unix_ms":0}"#).unwrap();
    assert!(idle.linux_desktop_id.is_none());
    assert!(idle.active_window_token.is_none());
    for (field, invalid) in [
        ("schema_version", json!(2)),
        ("host_pid", json!(0)),
        ("linux_desktop_id", json!("Linux")),
        (
            "linux_desktop_id",
            json!("00000000-0000-0000-0000-000000000000"),
        ),
        ("linux_desktop_name", json!(" ")),
        ("distro", json!("")),
        ("wsl_user", json!("root")),
        ("active_session_id", json!("")),
        ("active_window_token", json!("WSLDESK_HOST::invalid")),
    ] {
        let mut wire: Value = serde_json::from_str(&json).unwrap();
        wire[field] = invalid;
        assert!(matches!(
            RuntimeState::parse(&wire.to_string()),
            Err(StateError::Validation { field: bad, .. }) if field == bad
        ));
    }
}
