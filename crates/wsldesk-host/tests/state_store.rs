use std::fs;
use std::path::PathBuf;

use uuid::Uuid;
use wsldesk_core::state::{RuntimeState, STATE_SCHEMA_VERSION};
use wsldesk_host::state_store::{StateStore, can_remove_desktop, owned_desktop};
use wsldesk_vdesk::{DesktopId, DesktopInfo};

const WINDOWS: DesktopId = DesktopId::from_u128(1);
const OWNED: DesktopId = DesktopId::from_u128(2);
const OTHER: DesktopId = DesktopId::from_u128(3);

fn state(revision: u64) -> RuntimeState {
    RuntimeState {
        schema_version: STATE_SCHEMA_VERSION,
        revision,
        host_pid: 1,
        linux_desktop_id: Some(OWNED.to_string()),
        linux_desktop_name: Some("Linux".into()),
        distro: "Ubuntu-26.04".into(),
        wsl_user: Some("desktop".into()),
        active_session_id: None,
        active_window_token: None,
        updated_at_unix_ms: 100,
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("wsldesk-state-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn invalid_saved_guid_and_nonempty_desktop_do_not_delete() {
    let mut saved = state(1);
    let desktops = [
        DesktopInfo {
            id: WINDOWS,
            name: "Windows".into(),
        },
        DesktopInfo {
            id: OWNED,
            name: "Renamed externally".into(),
        },
        DesktopInfo {
            id: OTHER,
            name: "Linux".into(),
        },
    ];
    for malformed in ["not-a-guid", "00000000-0000-0000-0000-000000000000"] {
        saved.linux_desktop_id = Some(malformed.into());
        assert_eq!(owned_desktop(Some(&saved), &desktops), None);
        assert!(!can_remove_desktop(
            Some(&saved),
            &desktops,
            OTHER,
            WINDOWS,
            false
        ));
    }
    saved.linux_desktop_id = Some(OWNED.to_string());
    assert_eq!(owned_desktop(Some(&saved), &desktops), Some(OWNED));
    assert_eq!(owned_desktop(Some(&saved), &desktops[2..]), None);
    assert!(!can_remove_desktop(
        Some(&saved),
        &desktops,
        OTHER,
        WINDOWS,
        false
    ));
    assert!(!can_remove_desktop(
        Some(&saved),
        &desktops,
        OWNED,
        WINDOWS,
        true
    ));
    assert!(!can_remove_desktop(
        Some(&saved),
        &desktops[1..],
        OWNED,
        WINDOWS,
        false
    ));
    assert!(!can_remove_desktop(
        Some(&saved),
        &desktops,
        OWNED,
        OWNED,
        false
    ));
    assert!(can_remove_desktop(
        Some(&saved),
        &desktops,
        OWNED,
        WINDOWS,
        false
    ));
}

#[test]
fn state_replace_is_monotonic_across_reopen() {
    let dir = TempDir::new();
    let path = dir.0.join("state.json");
    let (mut store, initial) = StateStore::open(&path).unwrap();
    assert!(initial.is_none());
    assert!(store.save(&state(5)).unwrap());
    assert!(!store.save(&state(4)).unwrap());
    assert!(store.save(&state(7)).unwrap());
    let (mut reopened, loaded) = StateStore::open(&path).unwrap();
    assert_eq!(loaded, Some(state(7)));
    assert!(!reopened.save(&state(6)).unwrap());
    assert!(!reopened.save(&state(7)).unwrap());
    assert_eq!(
        RuntimeState::parse(&fs::read_to_string(&path).unwrap()).unwrap(),
        state(7)
    );
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn corrupt_state_is_backed_up_and_a_clean_state_can_be_written() {
    let dir = TempDir::new();
    let path = dir.0.join("state.json");
    for contents in [
        vec![0xff],
        state(2)
            .to_json()
            .unwrap()
            .replace(&OWNED.to_string(), "broken")
            .into_bytes(),
    ] {
        fs::write(&path, &contents).unwrap();
        let (mut store, initial) = StateStore::open(&path).unwrap();
        assert!(initial.is_none());
        assert!(!path.exists());
        assert!(fs::read_dir(&dir.0).unwrap().flatten().any(|entry| {
            entry.path().extension().is_some_and(|ext| ext == "corrupt")
                && fs::read(entry.path()).unwrap() == contents
        }));
        assert!(store.save(&state(1)).unwrap());
    }
    assert_eq!(StateStore::open(&path).unwrap().1, Some(state(1)));
}

#[test]
fn state_validation_failure_leaves_previous_revision_readable() {
    let dir = TempDir::new();
    let path = dir.0.join("state.json");
    let (mut store, _) = StateStore::open(&path).unwrap();
    assert!(store.save(&state(1)).unwrap());
    let mut invalid = state(2);
    invalid.schema_version += 1;
    assert!(store.save(&invalid).is_err());
    assert_eq!(store.load().unwrap(), Some(state(1)));
    assert!(store.save(&state(2)).unwrap());
}
