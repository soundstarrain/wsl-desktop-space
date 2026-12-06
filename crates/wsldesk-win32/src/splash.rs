use wsldesk_core::rpc::{CheckItem, PhaseProgress};
use wsldesk_vdesk::WindowHandle;

use crate::window::WindowGeometry;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SplashStatus {
    Idle,
    Progress(PhaseProgress),
    PreflightBlocked(SplashErrorDetails),
    ErrorOverlay(SplashErrorDetails),
    Error(SplashErrorDetails),
}

impl SplashStatus {
    pub fn is_interactive(&self) -> bool {
        matches!(
            self,
            Self::PreflightBlocked(_) | Self::ErrorOverlay(_) | Self::Error(_)
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SplashErrorDetails {
    pub summary: String,
    pub details: Vec<String>,
    pub checks: Vec<CheckItem>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplashAction {
    OpenEnvironmentWizard,
    Retry,
    ReturnToWindows,
    OpenLogs,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SplashViewModel {
    pub distro: String,
    pub status: SplashStatus,
    pub actions: Vec<SplashAction>,
}

#[cfg(windows)]
impl SplashViewModel {
    pub(crate) fn visible_actions(&self) -> &[SplashAction] {
        use SplashAction::*;
        if !self.status.is_interactive() {
            &[]
        } else if !self.actions.is_empty() {
            &self.actions
        } else if matches!(self.status, SplashStatus::PreflightBlocked(_)) {
            &[OpenEnvironmentWizard, Retry, ReturnToWindows]
        } else {
            &[Retry, OpenLogs, ReturnToWindows]
        }
    }
}

/// Native Win32 renderer. The owner controls geometry, visibility and redraw
/// through the same message pump that owns the window.
pub trait SplashHost {
    type Error: std::error::Error;

    fn hwnd(&self) -> WindowHandle;
    fn set_geometry(&mut self, geometry: WindowGeometry) -> Result<(), Self::Error>;
    fn set_visible(&mut self, visible: bool) -> Result<(), Self::Error>;
    fn render(&mut self, view: &SplashViewModel) -> Result<(), Self::Error>;
}
