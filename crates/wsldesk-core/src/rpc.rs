use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::config::{ClipboardConfig, ImeConfig, WslProfile};
pub use crate::shortcut::ShortcutAction;

pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum size of an NDJSON frame, including its terminating LF.
pub const MAX_FRAME_BYTES: usize = 128 * 1024;
pub const MAX_LOG_TAIL_LINES: usize = 30;
pub const MAX_LOG_LINE_BYTES: usize = 512;

pub mod method {
    pub const HELLO: &str = "hello";
    pub const PREFLIGHT: &str = "preflight";
    pub const START_SESSION: &str = "start_session";
    pub const UPDATE_DISPLAY: &str = "update_display";
    pub const ACTIVATE_SHORTCUT: &str = "activate_shortcut";
    pub const PING: &str = "ping";
    pub const SHUTDOWN: &str = "shutdown";
}

pub mod event {
    pub const PHASE_PROGRESS: &str = "phase_progress";
    pub const COMPOSITOR_SPAWNED: &str = "compositor_spawned";
    pub const SESSION_READY: &str = "session_ready";
    pub const CLIPBOARD_STATUS: &str = "clipboard_status";
    pub const COMPOSITOR_EXITED: &str = "compositor_exited";
}

pub mod error_code {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;
    pub const VERSION_MISMATCH: i32 = -32000;
    pub const PREFLIGHT_BLOCKED: i32 = -32001;
    pub const PROFILE_UNAVAILABLE: i32 = -32002;
    pub const SESSION_CONFLICT: i32 = -32003;
    pub const INVALID_STATE: i32 = -32004;
    pub const ACTION_UNAVAILABLE: i32 = -32005;
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum JsonRpcVersion {
    #[default]
    #[serde(rename = "2.0")]
    V2,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
    Null,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcRequest<P = Value> {
    pub jsonrpc: JsonRpcVersion,
    pub id: RpcId,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<P>,
}

impl<P> RpcRequest<P> {
    pub fn new(id: RpcId, method: impl Into<String>, params: P) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            id,
            method: method.into(),
            params: Some(params),
        }
    }
}

impl RpcRequest {
    pub fn without_params(id: RpcId, method: impl Into<String>) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            id,
            method: method.into(),
            params: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum RpcResponse<T = Value> {
    Success {
        jsonrpc: JsonRpcVersion,
        id: RpcId,
        result: T,
    },
    Failure {
        jsonrpc: JsonRpcVersion,
        id: RpcId,
        error: RpcError,
    },
}

impl<T> RpcResponse<T> {
    pub fn success(id: RpcId, result: T) -> Self {
        Self::Success {
            jsonrpc: JsonRpcVersion::V2,
            id,
            result,
        }
    }

    pub fn failure(id: RpcId, error: RpcError) -> Self {
        Self::Failure {
            jsonrpc: JsonRpcVersion::V2,
            id,
            error,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcNotification<P = Value> {
    pub jsonrpc: JsonRpcVersion,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<P>,
}

impl<P> RpcNotification<P> {
    pub fn new(method: impl Into<String>, params: P) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            method: method.into(),
            params: Some(params),
        }
    }
}

pub fn encode_line(message: &impl Serialize) -> serde_json::Result<String> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    check_frame_size(line.len())?;
    Ok(line)
}

pub fn decode_line<T: DeserializeOwned>(line: &str) -> serde_json::Result<T> {
    check_frame_size(line.len())?;
    serde_json::from_str(line)
}

fn check_frame_size(bytes: usize) -> serde_json::Result<()> {
    if bytes > MAX_FRAME_BYTES {
        return Err(serde_json::Error::io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JSON-RPC frame exceeds 128 KiB",
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelloParams {
    pub protocol_version: u32,
    #[serde(deserialize_with = "deserialize_session_id")]
    pub session_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HelloResult {
    pub protocol_version: u32,
    #[serde(deserialize_with = "deserialize_session_id")]
    pub session_id: String,
    pub agent_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub systemd_running: Option<bool>,
}

pub(crate) fn valid_session_id(session_id: &str) -> bool {
    !session_id.trim().is_empty()
}

fn deserialize_session_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let session_id = String::deserialize(deserializer)?;
    if valid_session_id(&session_id) {
        Ok(session_id)
    } else {
        Err(serde::de::Error::custom("session_id must be nonempty"))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionInput {
    pub alt_tab: AltTabRoute,
    pub super_key: SuperKeyRoute,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AltTabRoute {
    #[default]
    F19,
    F14,
    Kglobalaccel,
    Native,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuperKeyRoute {
    #[default]
    F24,
    LauncherDbus,
    Native,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreflightParams {
    pub profile: WslProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<ClipboardConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ime: Option<ImeConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<SessionInput>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PreflightResult {
    pub profile: WslProfile,
    pub ready: bool,
    pub checks: Vec<CheckItem>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CheckItem {
    pub id: String,
    pub status: CheckStatus,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remedy: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    MissingRequired,
    MissingOptional,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "RawDisplayMetrics")]
pub struct DisplayMetrics {
    pub physical_width: u32,
    pub physical_height: u32,
    pub scale_factor: f64,
}

impl DisplayMetrics {
    pub fn new(
        physical_width: u32,
        physical_height: u32,
        scale_factor: f64,
    ) -> Result<Self, &'static str> {
        if physical_width == 0 || physical_height == 0 {
            return Err("physical dimensions must be positive");
        }
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return Err("scale_factor must be finite and positive");
        }
        Ok(Self {
            physical_width,
            physical_height,
            scale_factor,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDisplayMetrics {
    physical_width: u32,
    physical_height: u32,
    scale_factor: f64,
}

impl TryFrom<RawDisplayMetrics> for DisplayMetrics {
    type Error = &'static str;

    fn try_from(raw: RawDisplayMetrics) -> Result<Self, Self::Error> {
        Self::new(raw.physical_width, raw.physical_height, raw.scale_factor)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartSessionParams {
    pub profile: WslProfile,
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub display: DisplayMetrics,
    pub clipboard: ClipboardConfig,
    pub ime: ImeConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<SessionInput>,
    #[serde(default)]
    pub display_revision: u64,
}

pub fn valid_window_token(token: &str) -> bool {
    (1..=64).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn deserialize_window_token<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let token = String::deserialize(deserializer)?;
    if valid_window_token(&token) {
        Ok(token)
    } else {
        Err(serde::de::Error::custom(
            "window_token must have 1 to 64 ASCII letters, digits, hyphens or underscores",
        ))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StartSessionResult {
    pub status: SessionStartStatus,
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub wayland_display: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartStatus {
    Starting,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateDisplayParams {
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub revision: u64,
    pub display: DisplayMetrics,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UpdateDisplayResult {
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub revision: u64,
    pub display: DisplayMetrics,
    pub applied: bool,
    pub requires_restart: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActivateShortcutParams {
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub action: ShortcutAction,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActivateShortcutResult {
    pub handled: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyParams {}

pub type PingParams = EmptyParams;
pub type ShutdownParams = EmptyParams;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PingResult {
    pub alive: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ShutdownResult {
    pub stopped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PhaseProgress {
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "deserialize_window_token"
    )]
    pub window_token: String,
    pub phase: String,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompositorSpawned {
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub wayland_display: String,
    pub x11_display: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionReady {
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub display_revision: u64,
    pub input: SessionInput,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClipboardStatus {
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub status: ClipboardBridgeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardBridgeStatus {
    Disabled,
    Ready,
    Degraded,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Bootstrap,
    Kwin,
    Xwayland,
    Plasma,
    Logout,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompositorExited {
    #[serde(deserialize_with = "deserialize_window_token")]
    pub window_token: String,
    pub exit_code: Option<i32>,
    pub reason: ExitReason,
    #[serde(
        deserialize_with = "deserialize_log_tail",
        serialize_with = "serialize_log_tail"
    )]
    pub log_tail: Vec<String>,
}

/// Keep the most recent diagnostic lines, remove control characters, redact
/// recognized credential and payload labels, and truncate at UTF-8 boundaries.
/// Callers should supply diagnostic text only, keeping clipboard and key data out
/// of the original logs.
pub fn sanitize_log_tail(lines: &[String]) -> Vec<String> {
    lines[lines.len().saturating_sub(MAX_LOG_TAIL_LINES)..]
        .iter()
        .map(|line| {
            let mut sanitized: String = line
                .chars()
                .map(|ch| {
                    if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                        ' '
                    } else {
                        ch
                    }
                })
                .collect();
            sanitized.truncate(sanitized.floor_char_boundary(MAX_LOG_LINE_BYTES));
            let lower = sanitized.to_ascii_lowercase();
            let sensitive = lower
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
                .any(|word| {
                    matches!(
                        word,
                        "password"
                            | "passwd"
                            | "authorization"
                            | "bearer"
                            | "secret"
                            | "token"
                            | "api_key"
                            | "api-key"
                            | "access_token"
                            | "access-token"
                            | "refresh_token"
                            | "refresh-token"
                            | "cookie"
                            | "private_key"
                            | "clipboard_data"
                            | "clipboard_text"
                            | "clipboard_content"
                            | "keystrokes"
                    )
                });
            if sensitive {
                return "[redacted]".into();
            }
            sanitized
        })
        .collect()
}

fn deserialize_log_tail<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let lines = Vec::<String>::deserialize(deserializer)?;
    Ok(sanitize_log_tail(&lines))
}

fn serialize_log_tail<S: serde::Serializer>(
    lines: &[String],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    sanitize_log_tail(lines).serialize(serializer)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn round_trip<T>(value: &T) -> Value
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let line = encode_line(value).unwrap();
        assert_eq!(line.lines().count(), 1);
        assert!(line.ends_with('\n'));
        assert_eq!(&decode_line::<T>(&line).unwrap(), value);
        decode_line(&line).unwrap()
    }

    #[test]
    fn requests_round_trip_with_named_params() {
        let request = RpcRequest::new(
            RpcId::String("hello-1".into()),
            method::HELLO,
            HelloParams {
                protocol_version: PROTOCOL_VERSION,
                session_id: "测试\n123".into(),
            },
        );
        assert_eq!(
            round_trip(&request),
            json!({"jsonrpc": "2.0", "id": "hello-1", "method": "hello",
                "params": {"protocol_version": 1, "session_id": "测试\n123"}})
        );
        let request = RpcRequest::without_params(RpcId::Number(2), method::PING);
        assert_eq!(
            round_trip(&request),
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})
        );

        let request = RpcRequest::new(
            RpcId::Number(3),
            method::START_SESSION,
            StartSessionParams {
                profile: WslProfile::PlasmaWayland,
                window_token: "test-42".into(),
                display: DisplayMetrics::new(2560, 1600, 1.5).unwrap(),
                clipboard: ClipboardConfig::default(),
                ime: ImeConfig::default(),
                input: None,
                display_revision: 0,
            },
        );
        let params = &round_trip(&request)["params"];
        assert_eq!(params["profile"], "plasma_wayland");
        assert_eq!(
            params["display"],
            json!({
                "physical_width": 2560, "physical_height": 1600, "scale_factor": 1.5
            })
        );
        assert_eq!(params["clipboard"]["fallback_bridge"], "auto");
        assert_eq!(params["ime"]["linux_ime"], "fcitx5");
    }

    #[test]
    fn responses_have_exactly_one_outcome() {
        assert_eq!(
            round_trip(&RpcResponse::success(
                RpcId::Number(2),
                PingResult { alive: true }
            )),
            json!({"jsonrpc":"2.0", "id":2, "result":{"alive":true}})
        );
        assert_eq!(
            round_trip(&RpcResponse::<Value>::failure(
                RpcId::Null,
                RpcError {
                    code: error_code::PARSE_ERROR,
                    message: "Parse error".into(),
                    data: None,
                }
            )),
            json!({"jsonrpc":"2.0", "id":null, "error":{"code":-32700, "message":"Parse error"}})
        );
        assert!(decode_line::<RpcResponse>(
            r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32603,"message":"internal"}}"#
        ).is_err());
        assert!(decode_line::<RpcResponse>(r#"{"jsonrpc":"1.0","id":1,"result":{}}"#).is_err());
    }

    #[test]
    fn notifications_round_trip_without_ids() {
        let event = RpcNotification::new(
            event::COMPOSITOR_SPAWNED,
            CompositorSpawned {
                window_token: "test-42".into(),
                wayland_display: "wayland-wsldesk-0".into(),
                x11_display: Some(":1".into()),
            },
        );
        assert_eq!(
            round_trip(&event),
            json!({"jsonrpc":"2.0","method":"compositor_spawned","params":{
                "window_token":"test-42","wayland_display":"wayland-wsldesk-0","x11_display":":1"
            }})
        );
        assert!(
            decode_line::<RpcNotification>(r#"{"jsonrpc":"2.0","method":"phase_progress","id":1}"#)
                .is_err()
        );
    }

    #[test]
    fn invalid_display_and_window_tokens_are_rejected() {
        assert!(DisplayMetrics::new(2560, 0, 1.5).is_err());
        assert!(DisplayMetrics::new(2560, 1600, f64::INFINITY).is_err());
        assert!(
            decode_line::<DisplayMetrics>(
                r#"{"physical_width":2560,"physical_height":1600,"scale_factor":-1}"#
            )
            .is_err()
        );
        assert!(valid_window_token("d2a-1_a"));
        assert!(!valid_window_token("WSLDESK_HOST::some-id"));
        assert!(!valid_window_token(""));
    }
}
