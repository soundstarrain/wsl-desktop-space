use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use uuid::Uuid;
use wsldesk_core::state::RuntimeState;
use wsldesk_vdesk::{DesktopId, DesktopInfo};

/// One writer per path. The resident host holds the per-session mutex and
/// serializes operations on this store on its persistence worker.
pub struct StateStore {
    path: PathBuf,
    revision: Option<u64>,
}

impl StateStore {
    pub fn open(path: impl Into<PathBuf>) -> io::Result<(Self, Option<RuntimeState>)> {
        let mut store = Self {
            path: path.into(),
            revision: None,
        };
        let state = store.load()?;
        Ok((store, state))
    }

    pub fn load(&mut self) -> io::Result<Option<RuntimeState>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(at_path("read state", &self.path, error)),
        };
        let parsed = std::str::from_utf8(&bytes)
            .map_err(|error| error.to_string())
            .and_then(|json| RuntimeState::parse(json).map_err(|error| error.to_string()));
        match parsed {
            Ok(state) => {
                self.revision = self.revision.max(Some(state.revision));
                Ok(Some(state))
            }
            Err(error) => {
                let backup = self.sibling(&format!(".{}.corrupt", Uuid::new_v4().simple()));
                move_file(&self.path, &backup)
                    .map_err(|error| at_path("back up corrupt state", &self.path, error))?;
                tracing::warn!(path = %backup.display(), %error, "Recovered corrupt runtime state");
                Ok(None)
            }
        }
    }

    /// Returns false for a duplicate or superseded revision. A failed write
    /// leaves the previous file intact and the same revision eligible to retry.
    pub fn save(&mut self, state: &RuntimeState) -> io::Result<bool> {
        if self
            .revision
            .is_some_and(|revision| state.revision <= revision)
        {
            return Ok(false);
        }
        let mut json = state.to_json().map_err(io::Error::other)?;
        json.push('\n');
        if let Some(parent) = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .map_err(|error| at_path("create state directory", parent, error))?;
        }
        let temp = self.sibling(&format!(".{}.tmp", Uuid::new_v4().simple()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .map_err(|error| at_path("create temporary state", &temp, error))?;
        let written = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| move_file(&temp, &self.path));
        if let Err(error) = result {
            let _ = fs::remove_file(&temp);
            return Err(at_path("persist state", &self.path, error));
        }
        self.revision = Some(state.revision);
        Ok(true)
    }

    fn sibling(&self, suffix: &str) -> PathBuf {
        let mut name = self.path.file_name().unwrap_or_default().to_owned();
        name.push(suffix);
        self.path.with_file_name(name)
    }
}

fn at_path(operation: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{operation} {}: {error}", path.display()),
    )
}

#[cfg(windows)]
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;

    let wide = |path: &Path| {
        let mut buffer: Vec<_> = path.as_os_str().encode_wide().collect();
        if buffer.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "NUL in state path",
            ));
        }
        buffer.push(0);
        Ok(buffer)
    };
    let from = wide(from)?;
    let to = wide(to)?;
    // SAFETY: MoveFileExW uses the Win32 ABI and reads two NUL-terminated
    // UTF-16 buffers that stay live through this synchronous worker-thread call.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(io::Error::other)
}

#[cfg(not(windows))]
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

pub fn owned_desktop(saved: Option<&RuntimeState>, desktops: &[DesktopInfo]) -> Option<DesktopId> {
    let saved = saved?;
    saved.validate().ok()?;
    let id = DesktopId(Uuid::parse_str(saved.linux_desktop_id.as_deref()?).ok()?);
    desktops
        .iter()
        .any(|desktop| desktop.id == id)
        .then_some(id)
}

pub fn can_remove_desktop(
    saved: Option<&RuntimeState>,
    desktops: &[DesktopInfo],
    managed: DesktopId,
    fallback: DesktopId,
    has_third_party_windows: bool,
) -> bool {
    owned_desktop(saved, desktops) == Some(managed)
        && managed != fallback
        && desktops.iter().any(|desktop| desktop.id == fallback)
        && !has_third_party_windows
}
