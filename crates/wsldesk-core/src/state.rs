use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{valid_name, valid_wsl_user};
use crate::rpc::{valid_session_id, valid_window_token};

pub const STATE_SCHEMA_VERSION: u32 = 1;

/// The host owns persistence, revision ordering and all desktop operations.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeState {
    pub schema_version: u32,
    pub revision: u64,
    pub host_pid: u32,
    #[serde(default)]
    pub linux_desktop_id: Option<String>,
    #[serde(default)]
    pub linux_desktop_name: Option<String>,
    pub distro: String,
    #[serde(default)]
    pub wsl_user: Option<String>,
    #[serde(default)]
    pub active_session_id: Option<String>,
    #[serde(default)]
    pub active_window_token: Option<String>,
    pub updated_at_unix_ms: u64,
}

#[derive(Debug, Error)]
pub enum StateError {
    #[error("invalid runtime state JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid runtime state {field}: {detail}")]
    Validation { field: &'static str, detail: String },
}

impl RuntimeState {
    pub fn parse(json: &str) -> Result<Self, StateError> {
        let state: Self = serde_json::from_str(json)?;
        state.validate()?;
        Ok(state)
    }

    pub fn to_json(&self) -> Result<String, StateError> {
        self.validate()?;
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn validate(&self) -> Result<(), StateError> {
        let invalid = |field, detail| StateError::Validation { field, detail };
        if self.schema_version != STATE_SCHEMA_VERSION {
            return Err(invalid(
                "schema_version",
                format!(
                    "expected {STATE_SCHEMA_VERSION}, got {}",
                    self.schema_version
                ),
            ));
        }
        if self.host_pid == 0 {
            return Err(invalid("host_pid", "expected a positive process ID".into()));
        }
        if let Some(id) = &self.linux_desktop_id
            && !valid_desktop_id(id)
        {
            return Err(invalid(
                "linux_desktop_id",
                "expected a nonzero hyphenated desktop GUID".into(),
            ));
        }
        if let Some(name) = &self.linux_desktop_name
            && !valid_name(name)
        {
            return Err(invalid(
                "linux_desktop_name",
                "expected a nonempty desktop name".into(),
            ));
        }
        if !valid_name(&self.distro) {
            return Err(invalid("distro", "expected a nonempty WSL name".into()));
        }
        if let Some(user) = &self.wsl_user
            && !valid_wsl_user(user)
        {
            return Err(invalid(
                "wsl_user",
                "expected a valid non-root POSIX account name".into(),
            ));
        }
        if let Some(id) = &self.active_session_id
            && !valid_session_id(id)
        {
            return Err(invalid(
                "active_session_id",
                "expected a nonempty session ID".into(),
            ));
        }
        if let Some(token) = &self.active_window_token
            && !valid_window_token(token)
        {
            return Err(invalid(
                "active_window_token",
                "expected a valid window token".into(),
            ));
        }
        Ok(())
    }
}

fn valid_desktop_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        && id != "00000000-0000-0000-0000-000000000000"
}
