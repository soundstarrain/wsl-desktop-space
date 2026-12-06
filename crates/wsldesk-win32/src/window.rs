use std::time::{Duration, Instant};

use wsldesk_core::rpc::valid_window_token;
use wsldesk_vdesk::WindowHandle;

use crate::display::{MonitorMetrics, Rect};

const WINDOW_MARKER_PREFIX: &str = "WSLDESK_HOST::";
pub const RAIL_RECAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
pub const GEOMETRY_DEBOUNCE: Duration = Duration::from_millis(100);
const GEOMETRY_MAX_DELAY: Duration = Duration::from_millis(250);
const MAX_GEOMETRY_CORRECTIONS: u8 = 3;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WindowIdentity {
    pub handle: WindowHandle,
    pub pid: u32,
    pub thread_id: u32,
    pub process_created_100ns: u64,
}

#[derive(Clone, Debug)]
pub struct RailWindowCriteria {
    marker: String,
    distro_title: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct RailWindow<'a> {
    pub process_image: &'a str,
    pub class_name: &'a str,
    pub title: &'a str,
    pub app_id: Option<&'a str>,
}

impl RailWindowCriteria {
    pub fn new(window_token: &str) -> Option<Self> {
        valid_window_token(window_token).then(|| Self {
            marker: format!("{WINDOW_MARKER_PREFIX}{window_token}"),
            distro_title: None,
        })
    }

    pub fn for_distro(window_token: &str, distro: &str) -> Option<Self> {
        let mut criteria = Self::new(window_token)?;
        criteria.distro_title = Some(format!("{} ({distro})", criteria.marker));
        Some(criteria)
    }

    pub fn marker(&self) -> &str {
        &self.marker
    }

    pub fn matches_title(&self, title: &str) -> bool {
        title == self.marker || self.distro_title.as_deref() == Some(title)
    }

    /// Set capture_active after compositor_spawned in WaitingWindow, or
    /// while explicitly recapturing a previously identified session.
    pub fn matches(&self, window: RailWindow<'_>, capture_active: bool) -> bool {
        capture_active
            && process_basename(window.process_image).eq_ignore_ascii_case("msrdc.exe")
            && window.class_name == "RAIL_WINDOW"
            && (self.matches_title(window.title) || window.app_id == Some(self.marker()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RailCaptureState {
    WaitingForCompositor,
    Searching { deadline: Instant },
    Captured(WindowIdentity),
    Recapturing { deadline: Instant },
}

#[derive(Debug)]
pub struct RailCapture {
    criteria: RailWindowCriteria,
    state: RailCaptureState,
}

impl RailCapture {
    pub fn new(window_token: &str) -> Option<Self> {
        Some(Self {
            criteria: RailWindowCriteria::new(window_token)?,
            state: RailCaptureState::WaitingForCompositor,
        })
    }

    pub fn criteria(&self) -> &RailWindowCriteria {
        &self.criteria
    }

    pub fn state(&self) -> RailCaptureState {
        self.state
    }

    pub fn compositor_spawned(&mut self, window_token: &str, deadline: Instant) -> bool {
        if self.state != RailCaptureState::WaitingForCompositor
            || self.criteria.marker.strip_prefix(WINDOW_MARKER_PREFIX) != Some(window_token)
        {
            return false;
        }
        self.state = RailCaptureState::Searching { deadline };
        true
    }

    pub fn searching(&self, now: Instant) -> bool {
        match self.state {
            RailCaptureState::Searching { deadline }
            | RailCaptureState::Recapturing { deadline } => now < deadline,
            _ => false,
        }
    }

    pub fn consider(
        &mut self,
        identity: WindowIdentity,
        window: RailWindow<'_>,
        now: Instant,
    ) -> bool {
        let matches = self.criteria.matches(window, self.searching(now));
        matches && self.claim_verified(identity, now)
    }

    /// The native probe may collect window properties before entering the
    /// reducer. The caller supplies a fresh identity from that matching probe.
    pub fn claim_verified(&mut self, identity: WindowIdentity, now: Instant) -> bool {
        if !self.searching(now) {
            return false;
        }
        self.state = RailCaptureState::Captured(identity);
        true
    }

    /// For the currently hosted identity after a destroy event or a failed
    /// identity readback. A late event for another identity is harmless.
    pub fn window_lost(&mut self, identity: WindowIdentity, now: Instant) -> bool {
        if self.state != RailCaptureState::Captured(identity) {
            return false;
        }
        self.state = RailCaptureState::Recapturing {
            deadline: now + RAIL_RECAPTURE_TIMEOUT,
        };
        true
    }
}

/// One instance per hosted identity and display revision. The owner reads the
/// actual window geometry on the timer and applies any correction separately.
#[derive(Debug, Default)]
pub struct GeometryDebounce {
    burst_start: Option<Instant>,
    deadline: Option<Instant>,
    corrections: u8,
}

impl GeometryDebounce {
    pub fn location_changed(&mut self, now: Instant) -> Option<Instant> {
        if self.corrections == MAX_GEOMETRY_CORRECTIONS {
            return None;
        }
        let start = *self.burst_start.get_or_insert(now);
        let deadline = (now + GEOMETRY_DEBOUNCE).min(start + GEOMETRY_MAX_DELAY);
        self.deadline = Some(deadline);
        Some(deadline)
    }

    pub fn needs_correction(&mut self, now: Instant, matches_target: bool) -> bool {
        if self.deadline.is_none_or(|deadline| now < deadline) {
            return false;
        }
        self.deadline = None;
        self.burst_start = None;
        if matches_target {
            return false;
        }
        self.corrections += 1;
        true
    }
}

pub(crate) fn process_basename(image: &str) -> &str {
    image.rsplit(['\\', '/']).next().unwrap_or(image)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub fn borderless_fullscreen_geometry(monitor: &MonitorMetrics) -> Option<WindowGeometry> {
    let rect: Rect = monitor.physical_rect;
    let width = i32::try_from(rect.width()).ok()?;
    let height = i32::try_from(rect.height()).ok()?;
    (width > 0 && height > 0).then_some(WindowGeometry {
        x: rect.left,
        y: rect.top,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_all_four_capture_checks() {
        let criteria = RailWindowCriteria::new("session-123").unwrap();
        let good = RailWindow {
            process_image: r"C:\Program Files\WSL\MSRDC.EXE",
            class_name: "RAIL_WINDOW",
            title: "WSLDESK_HOST::session-123",
            app_id: None,
        };
        assert!(criteria.matches(good, true));
        assert!(!criteria.matches(good, false));
        for window in [
            RailWindow {
                process_image: "other-msrdc.exe",
                ..good
            },
            RailWindow {
                class_name: "OtherClass",
                ..good
            },
            RailWindow {
                title: "WSLDESK_HOST::session-1234",
                ..good
            },
            RailWindow {
                title: "Other WSLDESK_HOST::session-123",
                ..good
            },
            RailWindow {
                title: "other",
                app_id: Some("WSLDESK_HOST::SESSION-123"),
                ..good
            },
        ] {
            assert!(!criteria.matches(window, true), "{window:?}");
        }
        assert!(criteria.matches(
            RailWindow {
                title: "",
                app_id: Some(criteria.marker()),
                ..good
            },
            true
        ));
        assert!(RailWindowCriteria::new("").is_none());
        assert!(RailWindowCriteria::new("invalid:token").is_none());
    }

    #[test]
    fn accepts_only_the_exact_marker_with_an_optional_matching_distro() {
        let criteria = RailWindowCriteria::for_distro("session-123", "Ubuntu-26.04").unwrap();
        let window = RailWindow {
            process_image: "msrdc.exe",
            class_name: "RAIL_WINDOW",
            title: "WSLDESK_HOST::session-123 (Ubuntu-26.04)",
            app_id: None,
        };
        assert!(criteria.matches_title("WSLDESK_HOST::session-123"));
        assert!(criteria.matches_title(window.title));
        assert!(criteria.matches(window, true));
        for title in [
            "WSLDESK_HOST::session-123 (OtherDistro)",
            "WSLDESK_HOST::session-1234",
            "WSLDESK_HOST::session-1234 (Ubuntu-26.04)",
        ] {
            assert!(!criteria.matches_title(title), "{title}");
            assert!(!criteria.matches(RailWindow { title, ..window }, true));
        }
        let marker_only = RailWindowCriteria::new("session-123").unwrap();
        assert!(marker_only.matches_title(criteria.marker()));
        assert!(!marker_only.matches_title(window.title));
    }

    #[test]
    fn negative_monitor_origin_uses_rcmonitor() {
        let physical = Rect {
            left: -2560,
            top: -100,
            right: 0,
            bottom: 1500,
        };
        let work = Rect {
            bottom: 1440,
            ..physical
        };
        let monitor = MonitorMetrics::from_physical_rects(physical, work, 144).unwrap();
        assert_eq!(
            borderless_fullscreen_geometry(&monitor),
            Some(WindowGeometry {
                x: -2560,
                y: -100,
                width: 2560,
                height: 1600
            })
        );
    }

    #[test]
    fn rail_capture_starts_after_matching_spawn_and_recaptures_by_identity() {
        let now = Instant::now();
        let mut capture = RailCapture::new("test").unwrap();
        let rail = RailWindow {
            process_image: "msrdc.exe",
            class_name: "RAIL_WINDOW",
            title: "WSLDESK_HOST::test",
            app_id: None,
        };
        let first = WindowIdentity {
            handle: WindowHandle(1),
            pid: 2,
            thread_id: 3,
            process_created_100ns: 10,
        };
        let reused = WindowIdentity {
            process_created_100ns: 20,
            ..first
        };
        assert!(!capture.consider(first, rail, now));
        assert!(!capture.compositor_spawned("old", now + Duration::from_secs(15)));
        assert!(capture.compositor_spawned("test", now + Duration::from_secs(15)));
        assert!(capture.consider(first, rail, now));
        assert!(!capture.consider(reused, rail, now));
        assert!(capture.window_lost(first, now));
        assert!(!capture.consider(reused, rail, now + RAIL_RECAPTURE_TIMEOUT));
        assert!(capture.consider(reused, rail, now + Duration::from_secs(1)));
        assert!(!capture.window_lost(first, now));
        assert_eq!(capture.state(), RailCaptureState::Captured(reused));
    }

    #[test]
    fn geometry_debounce_caps_the_burst_and_ignores_a_matching_readback() {
        let now = Instant::now();
        let mut debounce = GeometryDebounce::default();
        assert_eq!(
            debounce.location_changed(now),
            Some(now + GEOMETRY_DEBOUNCE)
        );
        let cap = now + GEOMETRY_MAX_DELAY;
        assert_eq!(
            debounce.location_changed(cap - Duration::from_millis(1)),
            Some(cap)
        );
        assert!(!debounce.needs_correction(cap - Duration::from_millis(1), false));
        assert!(!debounce.needs_correction(cap, true));
        for _ in 0..MAX_GEOMETRY_CORRECTIONS {
            let due = debounce.location_changed(cap).unwrap();
            assert!(debounce.needs_correction(due, false));
        }
        assert_eq!(debounce.location_changed(cap), None);
    }
}
