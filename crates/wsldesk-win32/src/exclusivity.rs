use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use wsldesk_core::config::{ExclusivityMode, VirtualDesktopConfig};
use wsldesk_vdesk::{DesktopId, PinStatus, WindowHandle};

use crate::window::{WindowIdentity, process_basename};

pub const BOUNCE_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug)]
pub struct WindowCandidate<'a> {
    pub identity: WindowIdentity,
    pub process_image: &'a str,
    pub class_name: &'a str,
    pub attributes: WindowAttributes,
    pub owned_by_host: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct WindowSnapshot<'a> {
    pub candidate: WindowCandidate<'a>,
    pub pin_status: PinStatus,
    pub desktop: Option<DesktopId>,
}

#[derive(Clone, Copy, Debug)]
pub struct WindowAttributes {
    pub top_level: bool,
    pub visible: bool,
    pub cloaked: bool,
    pub tool_window: bool,
    pub no_activate: bool,
}

impl WindowAttributes {
    fn is_application_window(self) -> bool {
        self.top_level && self.visible && !self.cloaked && !self.tool_window && !self.no_activate
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeepReason {
    SoftMode,
    Hosted,
    Filtered,
    Pinned,
    UnknownPinStatus,
    Whitelisted,
    OutsideLinuxDesktop,
    NoWindowsDesktop,
    InFlight,
    Debounced,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExclusivityDecision {
    Keep(KeepReason),
    Bounce(BounceRequest),
}

#[must_use = "complete the bounce even if the move failed"]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BounceRequest {
    pub identity: WindowIdentity,
    pub desktop: DesktopId,
    ticket: u64,
}

#[derive(Debug)]
enum BounceState {
    InFlight(BounceRequest),
    Cooling {
        identity: WindowIdentity,
        until: Instant,
    },
}

#[derive(Debug)]
pub struct ExclusivityEngine {
    mode: ExclusivityMode,
    linux_desktop: DesktopId,
    last_windows_desktop: Option<DesktopId>,
    whitelist: HashSet<String>,
    hosted_windows: HashMap<WindowHandle, WindowIdentity>,
    bounced: HashMap<WindowHandle, BounceState>,
    next_ticket: u64,
}

impl ExclusivityEngine {
    pub fn new(config: &VirtualDesktopConfig, linux_desktop: DesktopId) -> Self {
        Self {
            mode: config.exclusivity,
            linux_desktop,
            last_windows_desktop: None,
            whitelist: config
                .whitelist_processes
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .collect(),
            hosted_windows: HashMap::new(),
            bounced: HashMap::new(),
            next_ticket: 0,
        }
    }

    pub fn observe_desktop(&mut self, desktop: DesktopId) {
        if desktop != self.linux_desktop {
            self.last_windows_desktop = Some(desktop);
        }
    }

    pub fn track_hosted_window(&mut self, identity: WindowIdentity) {
        self.hosted_windows.insert(identity.handle, identity);
        self.bounced.remove(&identity.handle);
    }

    pub fn forget_window(&mut self, hwnd: WindowHandle) {
        self.hosted_windows.remove(&hwnd);
        self.bounced.remove(&hwnd);
    }

    /// Used when the bounded WinEvent queue reports lost lifetime events.
    pub fn clear_window_tracking(&mut self) {
        self.hosted_windows.clear();
        self.bounced.clear();
    }

    /// The host runs this before asking COM for the window's pin status.
    pub fn filter_attributes(&self, window: WindowCandidate<'_>) -> Option<KeepReason> {
        if self.mode == ExclusivityMode::Soft {
            return Some(KeepReason::SoftMode);
        }
        if window.owned_by_host
            || self.hosted_windows.get(&window.identity.handle) == Some(&window.identity)
        {
            return Some(KeepReason::Hosted);
        }
        if !window.attributes.is_application_window()
            || is_shell_class(window.class_name)
            || is_shell_process(window.process_image)
        {
            return Some(KeepReason::Filtered);
        }
        None
    }

    pub fn filter_pin_status(status: PinStatus) -> Option<KeepReason> {
        match status {
            PinStatus::Pinned => Some(KeepReason::Pinned),
            PinStatus::Unknown => Some(KeepReason::UnknownPinStatus),
            PinStatus::Unpinned => None,
        }
    }

    /// Check the allow list after pin status and before querying desktop ownership.
    pub fn filter_whitelist(&self, process_image: &str) -> Option<KeepReason> {
        self.whitelist
            .contains(&process_basename(process_image).to_ascii_lowercase())
            .then_some(KeepReason::Whitelisted)
    }

    pub fn evaluate(&mut self, window: WindowSnapshot<'_>, now: Instant) -> ExclusivityDecision {
        let candidate = window.candidate;
        if let Some(reason) = self
            .filter_attributes(candidate)
            .or_else(|| Self::filter_pin_status(window.pin_status))
            .or_else(|| self.filter_whitelist(candidate.process_image))
        {
            return ExclusivityDecision::Keep(reason);
        }
        self.prepare_bounce(candidate.identity, window.desktop, now)
    }

    /// Reserve the HWND after all five checks. Release the engine borrow before
    /// executing the returned move and call finish_bounce on every outcome.
    pub fn prepare_bounce(
        &mut self,
        identity: WindowIdentity,
        desktop: Option<DesktopId>,
        now: Instant,
    ) -> ExclusivityDecision {
        use ExclusivityDecision::{Bounce, Keep};
        if desktop != Some(self.linux_desktop) {
            return Keep(KeepReason::OutsideLinuxDesktop);
        }
        let Some(desktop) = self.last_windows_desktop else {
            return Keep(KeepReason::NoWindowsDesktop);
        };
        match self.bounced.get(&identity.handle) {
            Some(BounceState::InFlight(request)) if request.identity == identity => {
                return Keep(KeepReason::InFlight);
            }
            Some(BounceState::Cooling {
                identity: previous,
                until,
            }) if *previous == identity && now < *until => {
                return Keep(KeepReason::Debounced);
            }
            _ => {}
        }
        self.bounced.retain(|_, state| match state {
            BounceState::InFlight(_) => true,
            BounceState::Cooling { until, .. } => now < *until,
        });
        let request = BounceRequest {
            identity,
            desktop,
            ticket: self.next_ticket,
        };
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.bounced
            .insert(identity.handle, BounceState::InFlight(request));
        Bounce(request)
    }

    pub fn finish_bounce(&mut self, request: BounceRequest, now: Instant) {
        if let Some(state @ BounceState::InFlight(_)) =
            self.bounced.get_mut(&request.identity.handle)
            && matches!(state, BounceState::InFlight(current) if *current == request)
        {
            *state = BounceState::Cooling {
                identity: request.identity,
                until: now + BOUNCE_DEBOUNCE,
            };
        }
    }
}

fn is_shell_class(class_name: &str) -> bool {
    [
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "Progman",
        "WorkerW",
        "XamlExplorerHostIslandWindow",
        "Windows.UI.Composition.DesktopWindowContentBridge",
        "MultitaskingViewFrame",
        "TaskListThumbnailWnd",
        "NotifyIconOverflowWindow",
        "ForegroundStaging",
    ]
    .iter()
    .any(|name| name.eq_ignore_ascii_case(class_name))
}

fn is_shell_process(image: &str) -> bool {
    let basename = process_basename(image);
    [
        "ShellExperienceHost.exe",
        "StartMenuExperienceHost.exe",
        "SearchHost.exe",
        "SearchApp.exe",
        "TextInputHost.exe",
        "LockApp.exe",
        "LogonUI.exe",
        "Consent.exe",
        "CredentialUIBroker.exe",
        "SystemSettingsBroker.exe",
    ]
    .iter()
    .any(|name| name.eq_ignore_ascii_case(basename))
}

#[cfg(windows)]
pub use native::{BounceError, NativeCandidate};

#[cfg(windows)]
mod native {
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use wsldesk_vdesk::{VDeskError, VirtualDesktopBackend};

    use super::*;
    use crate::NativeError;
    use crate::native_window::{NativeWindow, window_class};

    pub struct NativeCandidate {
        identity: WindowIdentity,
        process_image: String,
        class_name: String,
        attributes: WindowAttributes,
        owned_by_host: bool,
    }

    impl NativeCandidate {
        pub fn inspect(hwnd: WindowHandle) -> Result<Option<Self>, NativeError> {
            // SAFETY: Reads the caller's own process ID without any pointers.
            let host_pid = unsafe { GetCurrentProcessId() };
            let result = (|| {
                let attributes = NativeWindow::attributes(hwnd)?;
                if !attributes.is_application_window() {
                    return Ok(None);
                }
                let class_name = window_class(hwnd)?;
                if is_shell_class(&class_name) {
                    return Ok(None);
                }
                let window = NativeWindow::from_handle(hwnd)?;
                let owned_by_host = window.pid == host_pid;
                let process_image = if owned_by_host {
                    String::new()
                } else {
                    window.process_image()?
                };
                Ok(Some(Self {
                    identity: window.identity(),
                    process_image,
                    class_name,
                    attributes,
                    owned_by_host,
                }))
            })();
            match result {
                Err(NativeError::StaleWindow(_) | NativeError::NotTopLevel(_)) => Ok(None),
                Err(NativeError::Win32 { source, .. })
                    if source.code() == ERROR_ACCESS_DENIED.to_hresult() =>
                {
                    Ok(None)
                }
                result => result,
            }
        }

        pub fn candidate(&self) -> WindowCandidate<'_> {
            WindowCandidate {
                identity: self.identity,
                process_image: &self.process_image,
                class_name: &self.class_name,
                attributes: self.attributes,
                owned_by_host: self.owned_by_host,
            }
        }
    }

    #[derive(Debug, thiserror::Error)]
    pub enum BounceError {
        #[error(transparent)]
        Window(#[from] NativeError),
        #[error(transparent)]
        Desktop(#[from] VDeskError),
    }

    impl BounceRequest {
        /// Executes the reserved shell move after checking the target identity.
        pub fn execute(self, backend: &impl VirtualDesktopBackend) -> Result<(), BounceError> {
            NativeWindow::from_identity(self.identity).ensure_alive()?;
            backend.move_window_to_desktop(self.identity.handle, self.desktop)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{ExclusivityDecision as Decision, *};

    const WINDOWS: DesktopId = DesktopId::from_u128(1);
    const LINUX: DesktopId = DesktopId::from_u128(2);

    fn window() -> WindowSnapshot<'static> {
        WindowSnapshot {
            candidate: WindowCandidate {
                identity: WindowIdentity {
                    handle: WindowHandle(1),
                    pid: 2,
                    thread_id: 3,
                    process_created_100ns: 4,
                },
                process_image: r"C:\Apps\Editor.exe",
                class_name: "ApplicationWindow",
                attributes: WindowAttributes {
                    top_level: true,
                    visible: true,
                    cloaked: false,
                    tool_window: false,
                    no_activate: false,
                },
                owned_by_host: false,
            },
            pin_status: PinStatus::Unpinned,
            desktop: Some(LINUX),
        }
    }

    fn strict() -> ExclusivityEngine {
        let mut engine = ExclusivityEngine::new(&VirtualDesktopConfig::default(), LINUX);
        engine.observe_desktop(WINDOWS);
        engine
    }

    fn request(decision: Decision) -> BounceRequest {
        match decision {
            Decision::Bounce(request) => request,
            other => panic!("expected a bounce, got {other:?}"),
        }
    }

    #[test]
    fn pinned_and_unknown_preserved() {
        let now = Instant::now();
        let mut engine = strict();
        for (pin_status, reason) in [
            (PinStatus::Pinned, KeepReason::Pinned),
            (PinStatus::Unknown, KeepReason::UnknownPinStatus),
        ] {
            assert_eq!(
                engine.evaluate(
                    WindowSnapshot {
                        pin_status,
                        ..window()
                    },
                    now
                ),
                Decision::Keep(reason)
            );
        }
        assert!(matches!(
            engine.evaluate(window(), now),
            Decision::Bounce(_)
        ));
    }

    #[test]
    fn bypasses_hosted_system_and_whitelisted_windows_in_order() {
        let now = Instant::now();
        let mut engine = strict();
        let base = window().candidate;
        for (candidate, reason) in [
            (
                WindowCandidate {
                    owned_by_host: true,
                    ..base
                },
                KeepReason::Hosted,
            ),
            (
                WindowCandidate {
                    class_name: "Shell_TrayWnd",
                    ..base
                },
                KeepReason::Filtered,
            ),
            (
                WindowCandidate {
                    process_image: "StartMenuExperienceHost.exe",
                    ..base
                },
                KeepReason::Filtered,
            ),
            (
                WindowCandidate {
                    process_image: r"C:\Apps\SNIPPINGTOOL.EXE",
                    ..base
                },
                KeepReason::Whitelisted,
            ),
            (
                WindowCandidate {
                    attributes: WindowAttributes {
                        cloaked: true,
                        ..base.attributes
                    },
                    ..base
                },
                KeepReason::Filtered,
            ),
        ] {
            assert_eq!(
                engine.evaluate(
                    WindowSnapshot {
                        candidate,
                        ..window()
                    },
                    now
                ),
                Decision::Keep(reason)
            );
        }
        assert_eq!(
            engine.evaluate(
                WindowSnapshot {
                    desktop: Some(WINDOWS),
                    ..window()
                },
                now
            ),
            Decision::Keep(KeepReason::OutsideLinuxDesktop)
        );
        engine.track_hosted_window(base.identity);
        assert_eq!(
            engine.evaluate(window(), now),
            Decision::Keep(KeepReason::Hosted)
        );
    }

    #[test]
    fn discard_destroyed_reused_hwnd() {
        let now = Instant::now();
        let mut engine = strict();
        let old = window();
        let original = request(engine.evaluate(old, now));
        engine.forget_window(original.identity.handle);
        let identity = WindowIdentity {
            process_created_100ns: 5,
            ..original.identity
        };
        let reused = WindowSnapshot {
            candidate: WindowCandidate {
                identity,
                ..old.candidate
            },
            ..old
        };
        let new = request(engine.evaluate(reused, now));
        engine.finish_bounce(original, now);
        assert_eq!(
            engine.evaluate(reused, now),
            Decision::Keep(KeepReason::InFlight)
        );
        engine.finish_bounce(new, now);
        engine.forget_window(new.identity.handle);
        assert_eq!(request(engine.evaluate(reused, now)).identity, identity);
    }

    #[test]
    fn move_echo_debounced_never_refocuses() {
        let now = Instant::now();
        let engine = RefCell::new(strict());
        let reserved = request(engine.borrow_mut().evaluate(window(), now));
        let fake_move = |move_request: BounceRequest| {
            assert_eq!(move_request.desktop, WINDOWS);
            // STA callbacks can reenter while a move is still on the stack.
            assert_eq!(
                engine
                    .borrow_mut()
                    .evaluate(window(), now + Duration::from_secs(1)),
                Decision::Keep(KeepReason::InFlight)
            );
        };
        fake_move(reserved);
        let finished = now + Duration::from_secs(1);
        engine.borrow_mut().finish_bounce(reserved, finished);
        assert_eq!(
            engine
                .borrow_mut()
                .evaluate(window(), finished + Duration::from_millis(499)),
            Decision::Keep(KeepReason::Debounced)
        );
        let next = request(
            engine
                .borrow_mut()
                .evaluate(window(), finished + BOUNCE_DEBOUNCE),
        );
        assert_eq!(next.desktop, WINDOWS);
        assert_ne!(next, reserved);
    }

    #[test]
    fn soft_mode_leaves_application_windows_in_place() {
        let config = VirtualDesktopConfig {
            exclusivity: ExclusivityMode::Soft,
            ..VirtualDesktopConfig::default()
        };
        let mut engine = ExclusivityEngine::new(&config, LINUX);
        engine.observe_desktop(WINDOWS);
        assert_eq!(
            engine.evaluate(window(), Instant::now()),
            Decision::Keep(KeepReason::SoftMode)
        );
    }
}
