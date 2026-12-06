use thiserror::Error;

const DEFAULT_DPI: f64 = 96.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(self) -> u32 {
        (i64::from(self.right) - i64::from(self.left)).max(0) as u32
    }

    pub fn height(self) -> u32 {
        (i64::from(self.bottom) - i64::from(self.top)).max(0) as u32
    }
}

#[cfg(windows)]
impl From<windows::Win32::Foundation::RECT> for Rect {
    fn from(rect: windows::Win32::Foundation::RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorMetrics {
    pub physical_rect: Rect,
    pub logical_work_rect: Rect,
    pub dpi: u32,
    pub dpi_scale: f64,
}

#[derive(Debug, Error)]
pub enum DisplayError {
    #[error("monitor queries require Windows")]
    PlatformUnavailable,
    #[error("primary monitor query requires a PerMonitorV2 thread (check the embedded manifest)")]
    DpiAwarenessRequired,
    #[error("the primary monitor provided no usable bounds or DPI")]
    InvalidMonitor,
    #[cfg(windows)]
    #[error("{operation} failed: {source}")]
    Win32 {
        operation: &'static str,
        #[source]
        source: windows::core::Error,
    },
}

#[cfg(windows)]
pub fn query_primary_monitor() -> Result<MonitorMetrics, DisplayError> {
    native::query_primary_monitor()
}

#[cfg(not(windows))]
pub fn query_primary_monitor() -> Result<MonitorMetrics, DisplayError> {
    Err(DisplayError::PlatformUnavailable)
}

impl MonitorMetrics {
    /// Convert the work area to logical pixels relative to the monitor origin.
    pub fn from_physical_rects(
        physical_rect: Rect,
        work: Rect,
        dpi: u32,
    ) -> Result<Self, DisplayError> {
        if dpi == 0 || physical_rect.width() == 0 || physical_rect.height() == 0 {
            return Err(DisplayError::InvalidMonitor);
        }
        let dpi_scale = f64::from(dpi) / DEFAULT_DPI;
        let logical_offset =
            |edge, origin| ((f64::from(edge) - f64::from(origin)) / dpi_scale).round() as i32;
        let logical_work_rect = Rect {
            left: logical_offset(work.left, physical_rect.left),
            top: logical_offset(work.top, physical_rect.top),
            right: logical_offset(work.right, physical_rect.left),
            bottom: logical_offset(work.bottom, physical_rect.top),
        };
        Ok(Self {
            physical_rect,
            logical_work_rect,
            dpi,
            dpi_scale,
        })
    }
}

#[cfg(windows)]
mod native {
    use std::mem::size_of;

    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::UI::HiDpi::{
        AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
        GetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };
    use windows::core::{Error, PCWSTR, w};

    use super::{DisplayError, MonitorMetrics, Rect};

    pub(super) fn query_primary_monitor() -> Result<MonitorMetrics, DisplayError> {
        // SAFETY: These APIs only read the calling thread's DPI context and
        // compare two opaque values obtained from Win32.
        let per_monitor_v2 = unsafe {
            AreDpiAwarenessContextsEqual(
                GetThreadDpiAwarenessContext(),
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            )
        };
        if !per_monitor_v2.as_bool() {
            return Err(DisplayError::DpiAwarenessRequired);
        }

        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: (0, 0) is on the primary monitor. info is a writable
        // MONITORINFO with the required size and is valid for the call.
        unsafe {
            let primary = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            if primary.is_invalid() || !GetMonitorInfoW(primary, &mut info).as_bool() {
                return Err(win32("GetMonitorInfoW", Error::from_thread()));
            }
        }
        let rect = Rect::from(info.rcMonitor);
        // SAFETY: STATIC is a registered system class. The hidden popup is
        // created on this thread at the primary monitor origin. No user pointer
        // or foreign HWND is supplied, and the literals remain valid.
        let probe = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                rect.left,
                rect.top,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|error| win32("CreateWindowExW (DPI probe)", error))?;
        // SAFETY: probe is a live window created and owned by this thread.
        let dpi = unsafe { GetDpiForWindow(probe) };
        // SAFETY: No other code owns probe. We destroy it on its creating thread.
        unsafe { DestroyWindow(probe) }
            .map_err(|error| win32("DestroyWindow (DPI probe)", error))?;
        MonitorMetrics::from_physical_rects(rect, info.rcWork.into(), dpi)
    }

    fn win32(operation: &'static str, source: Error) -> DisplayError {
        DisplayError::Win32 { operation, source }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_area_is_logical_and_monitor_bounds_are_physical() {
        let physical = Rect {
            right: 2560,
            bottom: 1600,
            ..Rect::default()
        };
        let work = Rect {
            top: 60,
            ..physical
        };
        let metrics = MonitorMetrics::from_physical_rects(physical, work, 144).unwrap();
        assert_eq!(metrics.physical_rect, physical);
        assert_eq!(metrics.dpi_scale, 1.5);
        assert_eq!(
            metrics.logical_work_rect,
            Rect {
                left: 0,
                top: 40,
                right: 1707,
                bottom: 1067
            }
        );
    }

    #[test]
    fn zero_dpi_and_empty_primary_are_rejected() {
        let rect = Rect {
            right: 100,
            bottom: 100,
            ..Rect::default()
        };
        assert!(MonitorMetrics::from_physical_rects(rect, rect, 0).is_err());
        assert!(MonitorMetrics::from_physical_rects(Rect::default(), rect, 96).is_err());
    }
}
