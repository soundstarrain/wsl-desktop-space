use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use wsldesk_core::rpc::{
    MAX_FRAME_BYTES, MAX_LOG_LINE_BYTES, RpcId, RpcRequest, RpcResponse, event, method,
};
use wsldesk_host::bundle::{ASSETS, bundle_sha256};
use wsldesk_host::deploy::{BundleDeployer, DeployError, DeployOutcome};
use wsldesk_host::transport::{
    TransportFailureKind, TransportWorker, WorkerCommand, WorkerCommandKind, WorkerEvent,
    WorkerEventKind, WorkerTag,
};
use wsldesk_host::wsl::{DEPLOY_DIRECTORY, WslTarget};
use wsldesk_host::wsl_stderr::{STDERR_TAIL_LINES, StderrDecoder};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/fake_wsl_agent.py"
);
const EVENT_TIMEOUT: Duration = Duration::from_secs(3);
const TAG: WorkerTag = WorkerTag {
    session_gen: 7,
    display_rev: 1,
};

fn target(distro: &str) -> WslTarget {
    WslTarget {
        distro: distro.into(),
        user: Some("desktop_user".into()),
    }
}

fn fake() -> Command {
    let mut command = Command::new("python");
    command.arg("-I").arg(FIXTURE);
    command
}

fn worker() -> TransportWorker {
    TransportWorker::spawn_with_command(
        |target| {
            let mut command = fake();
            command.arg(&target.distro);
            command
        },
        None,
    )
    .unwrap()
}

fn send(worker: &TransportWorker, tag: WorkerTag, kind: WorkerCommandKind) {
    worker.send(WorkerCommand { tag, kind }).unwrap();
}

fn connect(worker: &TransportWorker, tag: WorkerTag, distro: &str, agent_auto_sync: bool) {
    send(
        worker,
        tag,
        WorkerCommandKind::Connect {
            target: target(distro),
            session_id: format!("session-{}", tag.session_gen),
            agent_auto_sync,
        },
    );
}

fn receive(worker: &TransportWorker) -> WorkerEvent {
    worker
        .events()
        .recv_timeout(EVENT_TIMEOUT)
        .expect("expected a worker event")
}

fn connected(worker: &TransportWorker, tag: WorkerTag) {
    let WorkerEvent {
        tag: received,
        kind: WorkerEventKind::Connected(hello),
    } = receive(worker)
    else {
        panic!("expected hello success");
    };
    assert_eq!(received, tag);
    assert_eq!(hello.protocol_version, 1);
    assert_eq!(hello.session_id, format!("session-{}", tag.session_gen));
}

#[test]
fn argv_selects_same_user_and_never_uses_shell() {
    let target = target("Ubuntu 中文 ; $(echo nope)");
    let prefix = [
        "--distribution",
        target.distro.as_str(),
        "--user",
        "desktop_user",
        "--cd",
        "~",
        "--exec",
    ];
    let agent = target.build_agent_args();
    assert_eq!(agent[..prefix.len()], prefix);
    assert_eq!(
        agent[prefix.len()..],
        [
            "python3",
            ".local/share/wsl-desktop-space/wsldesk_agent.py",
            "--stdio"
        ]
    );
    let deployment = BundleDeployer::build_args(&target);
    assert_eq!(deployment[..prefix.len()], prefix);
    assert_eq!(
        deployment[prefix.len()..prefix.len() + 3],
        ["python3", "-I", "-c"]
    );
    assert_eq!(deployment[prefix.len() + 4], DEPLOY_DIRECTORY);
    assert_eq!(deployment[prefix.len() + 5], bundle_sha256());
    assert!(target.agent_command().get_program().eq("wsl.exe"));

    let defaults = WslTarget {
        user: None,
        ..target
    };
    let argument = "literal ' \" ; $( echo hi ) 中文";
    assert_eq!(
        defaults.build_exec_args(&["printf", "%s", argument]),
        [
            "--distribution",
            &defaults.distro,
            "--cd",
            "~",
            "--exec",
            "printf",
            "%s",
            argument
        ],
    );
}

#[test]
fn split_localized_utf16le_then_utf8() {
    let first = "wsl: 检测到代理，保留中文😀";
    // The first UTF-16 byte is LF. It is part of 上, so it cannot split the line.
    let second = "上层通知：中文没有 BOM";
    let json = r#"{"event":"agent_started","message":"就绪✓"}"#;
    let mut raw = vec![0xff, 0xfe];
    for notice in [first, second] {
        raw.extend(
            notice
                .encode_utf16()
                .chain([13, 10])
                .flat_map(u16::to_le_bytes),
        );
    }
    raw.extend_from_slice(json.as_bytes());
    raw.push(b'\n');
    for chunk_size in 1..=7 {
        let mut decoder = StderrDecoder::new();
        for chunk in raw.chunks(chunk_size) {
            decoder.push(chunk);
        }
        assert_eq!(decoder.tail(), [first, second, json]);
    }
    let mut decoder = StderrDecoder::new();
    for index in 0..55 {
        decoder.push(format!("{{\"event\":\"diag\",\"index\":{index}}}\n").as_bytes());
    }
    decoder.push(br#"{"\u0063lipboard":"sensitive"}"#);
    decoder.push(b"\n{\"keystrokes\":[42]}\n");
    decoder.push(format!("{{\"event\":\"{}\"}}\n", "界".repeat(3000)).as_bytes());
    decoder.push(br#"{"event":"unterminated_on_eof"}"#);
    decoder.finish();
    let tail = decoder.tail();
    assert_eq!(tail.len(), STDERR_TAIL_LINES);
    assert!(tail[0].contains(r#""index":9"#));
    assert_eq!(
        &tail[46..],
        [
            "[redacted]",
            "[redacted]",
            "[stderr line truncated]",
            r#"{"event":"unterminated_on_eof"}"#
        ]
    );
    assert!(
        tail.iter()
            .all(|line| line.len() <= MAX_LOG_LINE_BYTES && !line.chars().any(char::is_control))
    );
}

#[test]
fn blocked_stdout_and_full_stderr_still_cancel() {
    let worker = worker();
    connect(&worker, TAG, "blocked", true);
    connected(&worker, TAG);
    let WorkerEventKind::Notification(notification) = receive(&worker).kind else {
        panic!("expected confirmation that the child filled its stderr pipe");
    };
    assert_eq!(notification.params.unwrap()["message"], "stderr drained");
    send(
        &worker,
        TAG,
        WorkerCommandKind::Request(RpcRequest::new(
            RpcId::Number(1),
            method::PREFLIGHT,
            json!({"padding": "x".repeat(96 * 1024)}),
        )),
    );
    // Let the dedicated writer reach its pipe while the child ignores stdin.
    thread::sleep(Duration::from_millis(30));
    let start = Instant::now();
    send(&worker, TAG, WorkerCommandKind::Cancel);
    let event = receive(&worker);
    assert_eq!(event.tag, TAG);
    assert!(matches!(event.kind, WorkerEventKind::Stopped), "{event:?}");
    worker.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn oversized_stdout_frame_fails_generation() {
    let worker = worker();
    connect(&worker, TAG, "oversized", true);
    connected(&worker, TAG);
    let WorkerEventKind::Notification(notification) = receive(&worker).kind else {
        panic!("expected the legal boundary frame");
    };
    assert_eq!(
        wsldesk_core::rpc::encode_line(&notification).unwrap().len(),
        MAX_FRAME_BYTES
    );
    let event = receive(&worker);
    assert_eq!(event.tag, TAG);
    let WorkerEventKind::Failed(failure) = event.kind else {
        panic!("expected oversized frame failure");
    };
    assert_eq!(failure.kind, TransportFailureKind::Stdout);
    assert!(failure.message.contains("128 KiB"));
    assert_eq!(
        failure.stderr_tail,
        [r#"{"event":"sending_oversized_frame"}"#]
    );

    let next = WorkerTag {
        session_gen: TAG.session_gen + 1,
        display_rev: 0,
    };
    connect(&worker, next, "mixed", true);
    send(&worker, TAG, WorkerCommandKind::Cancel);
    connected(&worker, next);
    send(&worker, next, WorkerCommandKind::Cancel);
    assert!(matches!(receive(&worker).kind, WorkerEventKind::Stopped));
    worker.join().unwrap();
}

#[test]
fn unknown_event_and_out_of_order_replies() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let callback_counter = Arc::clone(&wakes);
    let worker = TransportWorker::spawn_with_command(
        |_| {
            let mut command = fake();
            command.arg("mixed");
            command
        },
        Some(Box::new(move || {
            callback_counter.fetch_add(1, Ordering::Relaxed);
        })),
    )
    .unwrap();
    connect(&worker, TAG, "mixed", true);
    connected(&worker, TAG);
    send(&worker, TAG, WorkerCommandKind::PauseHeartbeat);
    let latest = WorkerTag {
        display_rev: 3,
        ..TAG
    };
    let upper = RpcId::String("7".into());
    let lower = RpcId::Number(7);
    send(
        &worker,
        TAG,
        WorkerCommandKind::Request(RpcRequest::without_params(lower.clone(), method::PREFLIGHT)),
    );
    send(
        &worker,
        latest,
        WorkerCommandKind::Request(RpcRequest::without_params(
            upper.clone(),
            method::UPDATE_DISPLAY,
        )),
    );
    for (id, tag, method) in [
        (upper, latest, method::UPDATE_DISPLAY),
        (lower, TAG, method::PREFLIGHT),
    ] {
        let actual = receive(&worker);
        assert_eq!(actual.tag, tag);
        let WorkerEventKind::Reply(RpcResponse::Success {
            id: actual_id,
            result,
            ..
        }) = actual.kind
        else {
            panic!("expected a correlated reply");
        };
        assert_eq!(actual_id, id);
        assert_eq!(result["method"], method);
    }
    let ready = receive(&worker);
    assert_eq!(
        ready.tag,
        WorkerTag {
            display_rev: 2,
            ..TAG
        }
    );
    assert!(
        matches!(ready.kind, WorkerEventKind::Notification(note) if note.method == event::SESSION_READY)
    );
    assert!(worker.events().try_recv().is_err());

    send(&worker, latest, WorkerCommandKind::ResumeHeartbeat);
    let ping = receive(&worker);
    assert_eq!(ping.tag, latest);
    assert!(matches!(ping.kind, WorkerEventKind::Notification(note)
        if note.params.as_ref().is_some_and(|params| params["message"] == "ping received")));
    send(&worker, latest, WorkerCommandKind::Shutdown);
    let stopped = receive(&worker);
    assert_eq!(stopped.tag, latest);
    assert!(matches!(stopped.kind, WorkerEventKind::Stopped));
    worker.join().unwrap();
    assert_eq!(wakes.load(Ordering::Relaxed), 6);
}

#[test]
fn old_agent_sync_disabled_explains_version() {
    let worker = worker();
    connect(&worker, TAG, "old", false);
    let event = receive(&worker);
    assert_eq!(event.tag, TAG);
    let WorkerEventKind::Failed(failure) = event.kind else {
        panic!("expected a protocol version failure");
    };
    assert_eq!(failure.kind, TransportFailureKind::VersionMismatch);
    assert!(
        failure.message.contains("agent supports v99"),
        "{failure:?}"
    );
    assert!(failure.message.contains("requires v1"), "{failure:?}");
    assert!(
        failure.message.contains("wsl.agent_auto_sync"),
        "{failure:?}"
    );
    assert_eq!(
        failure.stderr_tail,
        [
            "wsl: 旧版代理",
            r#"{"event":"agent_started","protocol_version":99}"#,
        ]
    );
    worker.join().unwrap();
}

struct TempHome(PathBuf);

impl TempHome {
    fn create() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "wsldesk 临时目录 {}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create test home: {error}"),
            }
        }
    }

    fn deployer(&self, mode: &'static str) -> BundleDeployer {
        let path = self.0.clone();
        BundleDeployer::with_command(move |target, argv| {
            assert_eq!(target.user.as_deref(), Some("desktop_user"));
            assert_eq!(argv[..3], ["python3", "-I", "-c"]);
            let mut command = fake();
            command
                .args(["deploy", mode])
                .args(&argv[3..])
                .env("HOME", &path)
                .env("USERPROFILE", &path);
            command
        })
    }

    fn directory(&self) -> PathBuf {
        self.0.join(DEPLOY_DIRECTORY)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_contents(path: &Path, expected: &str) {
    assert_eq!(
        fs::read(path).unwrap(),
        expected.as_bytes(),
        "{}",
        path.display()
    );
}

#[test]
fn interrupted_bundle_keeps_last_good_digest() {
    let home = TempHome::create();
    let target = target("deploy");
    let directory = home.directory();
    let marker = directory.join("version.sha256");
    fs::create_dir_all(&directory).unwrap();
    fs::write(&marker, b"last-good\n").unwrap();
    let existing = directory.join(ASSETS.last().unwrap().path);
    fs::create_dir_all(existing.parent().unwrap()).unwrap();
    fs::write(&existing, b"old agent\n").unwrap();
    let first_asset = directory.join(ASSETS[0].path);
    for (mode, message) in [
        ("interrupted_upload", "upload ended"),
        ("bad_path", "asset whitelist"),
        ("bad_digest", "SHA-256 did not match"),
    ] {
        let error = home.deployer(mode).sync(&target).unwrap_err();
        assert!(error.to_string().contains(message), "{error:?}");
        assert_contents(&marker, "last-good\n");
        assert_contents(&existing, "old agent\n");
        assert!(!first_asset.exists());
        assert!(!directory.join("escaped.py").exists());
    }

    assert!(home.deployer("interrupted_publish").sync(&target).is_err());
    assert_contents(&marker, "last-good\n");
    assert_contents(&first_asset, ASSETS[0].contents);

    let deployer = home.deployer("normal");
    assert_eq!(deployer.sync(&target).unwrap(), DeployOutcome::Installed);
    assert_contents(&marker, &format!("{}\n", bundle_sha256()));
    for asset in ASSETS {
        assert_contents(&directory.join(asset.path), asset.contents);
    }
    assert_eq!(
        home.deployer("skip_only").sync(&target).unwrap(),
        DeployOutcome::UpToDate
    );
    // An older matching marker cannot hide a partial or damaged installation.
    fs::write(&first_asset, b"partial\n").unwrap();
    assert_eq!(deployer.sync(&target).unwrap(), DeployOutcome::Installed);
    assert_contents(&first_asset, ASSETS[0].contents);
}

#[test]
fn refuses_deploy_into_root_euid() {
    let home = TempHome::create();
    let error = home.deployer("root").sync(&target("deploy")).unwrap_err();
    assert!(matches!(error, DeployError::RootEuid));
    assert!(error.to_string().contains("wsl.user"));
    assert_eq!(fs::read_dir(&home.0).unwrap().count(), 0);
}
