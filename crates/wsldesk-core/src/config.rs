use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::shortcut::Shortcut;

pub const SCHEMA_VERSION: u32 = 1;
pub const APP_DIRECTORY: &str = "wsl-desktop-space";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    pub wsl: WslConfig,
    pub virtual_desktop: VirtualDesktopConfig,
    pub lifecycle: LifecycleConfig,
    pub display: DisplayConfig,
    pub input: InputConfig,
    pub clipboard: ClipboardConfig,
    pub ime: ImeConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            wsl: WslConfig::default(),
            virtual_desktop: VirtualDesktopConfig::default(),
            lifecycle: LifecycleConfig::default(),
            display: DisplayConfig::default(),
            input: InputConfig::default(),
            clipboard: ClipboardConfig::default(),
            ime: ImeConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WslConfig {
    pub distro: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    pub profile: WslProfile,
    pub agent_auto_sync: bool,
}

impl Default for WslConfig {
    fn default() -> Self {
        Self {
            distro: "Ubuntu-26.04".into(),
            user: None,
            profile: WslProfile::PlasmaWayland,
            agent_auto_sync: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WslProfile {
    #[default]
    PlasmaWayland,
    LabwcWayland,
    SwayWayland,
    XwaylandXfce,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VirtualDesktopConfig {
    pub name: String,
    pub position: DesktopPosition,
    pub exclusivity: ExclusivityMode,
    pub cleanup_on_exit: bool,
    pub whitelist_processes: Vec<String>,
}

impl Default for VirtualDesktopConfig {
    fn default() -> Self {
        Self {
            name: "Linux".into(),
            position: DesktopPosition::Rightmost,
            exclusivity: ExclusivityMode::SmartStrict,
            cleanup_on_exit: true,
            whitelist_processes: [
                "ScreenClippingHost.exe",
                "SnippingTool.exe",
                "PowerToys.PowerLauncher.exe",
                "Flow.Launcher.exe",
                "Everything.exe",
                "CredentialUIBroker.exe",
            ]
            .map(String::from)
            .into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopPosition {
    #[default]
    Rightmost,
    Keep,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusivityMode {
    #[default]
    SmartStrict,
    Soft,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleConfig {
    pub startup_mode: StartupMode,
    pub auto_start_with_windows: bool,
    pub keep_alive_in_background: bool,
    pub auto_restart_on_crash: bool,
    pub max_restarts_per_minute: u32,
    pub terminate_wsl_on_stop: bool,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            startup_mode: StartupMode::LazyOnSwitch,
            auto_start_with_windows: false,
            keep_alive_in_background: true,
            auto_restart_on_crash: true,
            max_restarts_per_minute: 2,
            terminate_wsl_on_stop: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupMode {
    #[default]
    LazyOnSwitch,
    EagerOnBoot,
    Manual,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DisplayConfig {
    pub monitor: MonitorSelection,
    pub scale: DisplayScale,
    pub borderless_fullscreen: bool,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            monitor: MonitorSelection::Primary,
            scale: DisplayScale::Auto,
            borderless_fullscreen: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum MonitorSelection {
    Primary,
    Index(u32),
    Name(String),
}

impl TryFrom<String> for MonitorSelection {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.split_once(':') {
            None if value == "primary" => Ok(Self::Primary),
            Some(("index", value)) => value
                .parse()
                .map(Self::Index)
                .map_err(|_| "monitor index must be a nonnegative integer"),
            Some(("name", value)) if valid_name(value) => Ok(Self::Name(value.to_owned())),
            _ => Err("expected primary, index:<number>, or name:<display name>"),
        }
    }
}

impl From<MonitorSelection> for String {
    fn from(monitor: MonitorSelection) -> Self {
        match monitor {
            MonitorSelection::Primary => "primary".into(),
            MonitorSelection::Index(index) => format!("index:{index}"),
            MonitorSelection::Name(name) => format!("name:{name}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "ScaleValue", into = "String")]
pub enum DisplayScale {
    Auto,
    One,
    OneAndQuarter,
    OneAndHalf,
    OneAndThreeQuarters,
    Two,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ScaleValue {
    Text(String),
    Number(f64),
}

impl TryFrom<ScaleValue> for DisplayScale {
    type Error = &'static str;

    fn try_from(value: ScaleValue) -> Result<Self, Self::Error> {
        const INVALID: &str = "expected auto, 1.0, 1.25, 1.5, 1.75 or 2.0";
        let number = match value {
            ScaleValue::Text(text) if text == "auto" => return Ok(Self::Auto),
            ScaleValue::Text(text) => text.parse().map_err(|_| INVALID)?,
            ScaleValue::Number(number) => number,
        };
        match number {
            1.0 => Ok(Self::One),
            1.25 => Ok(Self::OneAndQuarter),
            1.5 => Ok(Self::OneAndHalf),
            1.75 => Ok(Self::OneAndThreeQuarters),
            2.0 => Ok(Self::Two),
            _ => Err(INVALID),
        }
    }
}

impl From<DisplayScale> for String {
    fn from(scale: DisplayScale) -> Self {
        match scale {
            DisplayScale::Auto => "auto",
            DisplayScale::One => "1.0",
            DisplayScale::OneAndQuarter => "1.25",
            DisplayScale::OneAndHalf => "1.5",
            DisplayScale::OneAndThreeQuarters => "1.75",
            DisplayScale::Two => "2.0",
        }
        .into()
    }
}

impl DisplayScale {
    pub fn resolve(self, monitor_scale: f64) -> f64 {
        match self {
            Self::Auto => monitor_scale,
            Self::One => 1.0,
            Self::OneAndQuarter => 1.25,
            Self::OneAndHalf => 1.5,
            Self::OneAndThreeQuarters => 1.75,
            Self::Two => 2.0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputConfig {
    pub mode: InputMode,
    pub forward_alt_tab: bool,
    pub forward_win_key: bool,
    pub passthrough_windows_shortcuts: Vec<Shortcut>,
    pub emergency_escape_shortcut: Shortcut,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            mode: InputMode::DeepTakeover,
            forward_alt_tab: true,
            forward_win_key: true,
            passthrough_windows_shortcuts: [
                "Win+Shift+S".parse().expect("valid built-in shortcut"),
                "Win+L".parse().expect("valid built-in shortcut"),
            ]
            .into(),
            emergency_escape_shortcut: Shortcut::EMERGENCY,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    #[default]
    DeepTakeover,
    AltTabOnly,
    Passthrough,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClipboardConfig {
    pub bidirectional_sync: bool,
    pub fallback_bridge: ClipboardFallback,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            bidirectional_sync: true,
            fallback_bridge: ClipboardFallback::Auto,
        }
    }
}

impl ClipboardConfig {
    /// The Plasma Wayland profile requires the cross-layer bridge even in Auto mode.
    /// Reserved profiles currently use the same enablement rule.
    pub fn bridge_enabled(&self, _profile: WslProfile) -> bool {
        self.bidirectional_sync && self.fallback_bridge != ClipboardFallback::Off
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardFallback {
    #[default]
    Auto,
    Always,
    Off,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImeConfig {
    pub linux_ime: LinuxIme,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinuxIme {
    #[default]
    Fcitx5,
    Ibus,
    None,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read config at {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid config TOML: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid {field}: {detail}")]
    Validation { field: &'static str, detail: String },
    #[error("environment variable {0} is missing or empty")]
    MissingEnvironment(&'static str),
}

impl Config {
    pub fn parse(toml: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(toml)?;
        config.validate()?;
        Ok(config)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&text)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |field, detail| ConfigError::Validation { field, detail };
        if self.schema_version != SCHEMA_VERSION {
            return Err(invalid(
                "schema_version",
                format!("expected {SCHEMA_VERSION}, got {}", self.schema_version),
            ));
        }
        if !valid_name(&self.wsl.distro) {
            return Err(invalid("wsl.distro", "expected a nonempty WSL name".into()));
        }
        if let Some(user) = &self.wsl.user
            && !valid_wsl_user(user)
        {
            return Err(invalid(
                "wsl.user",
                "expected a non-root POSIX account name of 1 to 64 ASCII characters".into(),
            ));
        }
        if !valid_name(&self.virtual_desktop.name) {
            return Err(invalid(
                "virtual_desktop.name",
                "expected a nonempty desktop name".into(),
            ));
        }
        if self
            .virtual_desktop
            .whitelist_processes
            .iter()
            .any(|name| !valid_name(name) || name.contains(['\\', '/', ':']) || name != name.trim())
        {
            return Err(invalid(
                "virtual_desktop.whitelist_processes",
                "expected executable basenames without paths or padding".into(),
            ));
        }
        if matches!(&self.display.monitor, MonitorSelection::Name(name) if !valid_name(name)) {
            return Err(invalid(
                "display.monitor",
                "expected a nonempty monitor name".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn valid_name(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

pub fn valid_wsl_user(user: &str) -> bool {
    let name = user.strip_suffix('$').unwrap_or(user);
    if user == "root" || !(1..=63).contains(&name.len()) {
        return false;
    }
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'_'))
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
}

pub fn render_default_toml() -> Result<String, toml::ser::Error> {
    toml::to_string_pretty(&Config::default())
}

pub fn config_path() -> Result<PathBuf, ConfigError> {
    Ok(app_directory("APPDATA")?.join("config.toml"))
}

pub fn logs_dir() -> Result<PathBuf, ConfigError> {
    Ok(app_directory("LOCALAPPDATA")?.join("logs"))
}

pub fn state_path() -> Result<PathBuf, ConfigError> {
    Ok(app_directory("LOCALAPPDATA")?.join("state.json"))
}

fn app_directory(variable: &'static str) -> Result<PathBuf, ConfigError> {
    env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(|value| PathBuf::from(value).join(APP_DIRECTORY))
        .ok_or(ConfigError::MissingEnvironment(variable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_and_match_the_design() {
        let rendered = render_default_toml().unwrap();
        let config = Config::parse(&rendered).unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.wsl.distro, "Ubuntu-26.04");
        assert_eq!(config.lifecycle.max_restarts_per_minute, 2);
        assert_eq!(config.virtual_desktop.whitelist_processes.len(), 6);
        assert_eq!(
            config.input.passthrough_windows_shortcuts[0].to_string(),
            "Win+Shift+S"
        );
        assert_eq!(config.input.emergency_escape_shortcut, Shortcut::EMERGENCY);
        assert!(rendered.contains("scale = \"auto\""));
    }

    #[test]
    fn overrides_keep_other_defaults() {
        let config = Config::parse(
            "[wsl]\nprofile = 'sway_wayland'\n[display]\nmonitor = 'index:2'\nscale = 1.5",
        )
        .unwrap();
        assert_eq!(config.lifecycle, LifecycleConfig::default());
        assert_eq!(config.wsl.profile, WslProfile::SwayWayland);
        assert_eq!(config.display.monitor, MonitorSelection::Index(2));
        assert_eq!(config.display.scale.resolve(1.0), 1.5);
        assert_eq!(
            Config::parse("[display]\nmonitor = 'name:\\\\.\\DISPLAY1'")
                .unwrap()
                .display
                .monitor,
            MonitorSelection::Name(r"\\.\DISPLAY1".into())
        );
    }

    #[test]
    fn rejects_invalid_config() {
        for text in [
            "schema_version = 2",
            "[wsl]\ndistro = ' '",
            "[wsl]\nprofile = 'gnome'",
            "[wsl]\ndisotr = 'typo'",
            "[virtual_desktop]\nwhitelist_processes = ['C:\\tool.exe']",
            "[lifecycle]\nmax_restarts_per_minute = -1",
            "[display]\nmonitor = 'index:-1'",
            "[display]\nscale = 1.3",
            "[input]\nemergency_escape_shortcut = 'Ctrl+Ctrl+F1'",
            "[input]\npassthrough_windows_shortcuts = ['Win+Unknown']",
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
    }
}
