use std::cell::Cell;
use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::{
    CloseHandle, FILETIME, GetLastError, HANDLE, HWND, LPARAM, PROPERTYKEY, RECT, SetLastError,
    WIN32_ERROR,
};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_CLOAKED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOP,
    HWND_TOPMOST, IsIconic, IsWindowVisible, IsZoomed, SET_WINDOW_POS_FLAGS, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowLongPtrW, SetWindowPlacement,
    SetWindowPos, WINDOW_LONG_PTR_INDEX, WINDOWPLACEMENT, WPF_ASYNCWINDOWPLACEMENT, WS_CAPTION,
    WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_THICKFRAME, WS_VISIBLE,
};
use windows::core::{BOOL, Error, GUID, HRESULT, PWSTR};
use wsldesk_vdesk::WindowHandle;

use crate::display::Rect;
use crate::exclusivity::WindowAttributes;
use crate::window::{
    RailWindow, RailWindowCriteria, WindowGeometry, WindowIdentity, process_basename,
};
use crate::{NativeError, win32_error};

const DECORATIONS: u32 =
    WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0;
const APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeWindow {
    pub handle: WindowHandle,
    pub pid: u32,
    thread_id: u32,
    process_created_100ns: u64,
}

#[derive(Debug)]
pub struct WindowDetails {
    pub title: String,
    pub rect: Rect,
    pub client_rect: Rect,
    pub style: u32,
    pub exstyle: u32,
    pub dpi: u32,
}

pub struct WindowPresentation {
    window: NativeWindow,
    rect: Rect,
    style: u32,
    corner: DWM_WINDOW_CORNER_PREFERENCE,
    placement: WINDOWPLACEMENT,
    normal: bool,
    foreground_topmost: Cell<bool>,
}

pub fn visible_windows() -> Result<Vec<NativeWindow>, NativeError> {
    Ok(visible_window_handles()?
        .into_iter()
        .filter_map(|handle| NativeWindow::from_handle(handle).ok())
        .collect())
}

pub fn visible_window_handles() -> Result<Vec<WindowHandle>, NativeError> {
    let mut windows = Vec::new();
    // SAFETY: EnumWindows synchronously calls the declared WNDENUMPROC on this
    // thread. LPARAM is the exclusive address of a Vec that lives for the call.
    unsafe {
        EnumWindows(
            Some(collect_visible),
            LPARAM(&mut windows as *mut Vec<WindowHandle> as isize),
        )
    }
    .map_err(|error| win32_error("EnumWindows", error))?;
    Ok(windows)
}

unsafe extern "system" fn collect_visible(hwnd: HWND, context: LPARAM) -> BOOL {
    // SAFETY: EnumWindows supplies an opaque HWND and the original LPARAM.
    // The enumerator alone borrows its same-thread stack Vec during the call.
    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            (*(context.0 as *mut Vec<WindowHandle>)).push(hwnd.into());
        }
    }
    BOOL(1)
}

impl NativeWindow {
    pub fn from_handle(handle: WindowHandle) -> Result<Self, NativeError> {
        if !is_root(handle) {
            if Self::owner(handle).is_none() {
                return Err(NativeError::StaleWindow(handle.0));
            }
            return Err(NativeError::NotTopLevel(handle.0));
        }
        Self::read_identity(handle).map(Self::from_identity)
    }

    pub fn from_identity(identity: WindowIdentity) -> Self {
        Self {
            handle: identity.handle,
            pid: identity.pid,
            thread_id: identity.thread_id,
            process_created_100ns: identity.process_created_100ns,
        }
    }

    pub fn identity(self) -> WindowIdentity {
        WindowIdentity {
            handle: self.handle,
            pid: self.pid,
            thread_id: self.thread_id,
            process_created_100ns: self.process_created_100ns,
        }
    }

    fn owner(handle: WindowHandle) -> Option<(u32, u32)> {
        let mut pid = 0;
        // SAFETY: The HWND is opaque and pid is valid writable DWORD storage.
        let thread_id = unsafe { GetWindowThreadProcessId(handle.into(), Some(&mut pid)) };
        (thread_id != 0 && pid != 0).then_some((pid, thread_id))
    }

    fn read_identity(handle: WindowHandle) -> Result<WindowIdentity, NativeError> {
        let (pid, thread_id) = Self::owner(handle).ok_or(NativeError::StaleWindow(handle.0))?;
        let process = ProcessHandle::open(pid)?;
        let process_created_100ns = process.creation_time()?;
        if Self::owner(handle) != Some((pid, thread_id)) {
            return Err(NativeError::StaleWindow(handle.0));
        }
        Ok(WindowIdentity {
            handle,
            pid,
            thread_id,
            process_created_100ns,
        })
    }

    pub fn is_alive(self) -> bool {
        self.ensure_alive().is_ok()
    }

    pub fn ensure_alive(self) -> Result<(), NativeError> {
        if Self::read_identity(self.handle)? != self.identity() {
            return Err(NativeError::StaleWindow(self.handle.0));
        }
        Ok(())
    }

    pub fn is_foreground(self) -> bool {
        // SAFETY: GetForegroundWindow returns a borrowed opaque HWND. The
        // fast owner check also runs in the diagnostic keyboard hook. Capture and
        // external window mutations separately verify the full identity.
        (unsafe { GetForegroundWindow() == HWND::from(self.handle) })
            && Self::owner(self.handle) == Some((self.pid, self.thread_id))
    }

    /// Attempt to activate the RAIL window when the shell or this host has focus.
    /// The caller observes the actual foreground after the attempt.
    pub fn activate_from_shell_or_host(self, host_pid: u32) -> Result<(), NativeError> {
        // SAFETY: The Win32 ABI returns an opaque HWND by value on the STA.
        let foreground = unsafe { GetForegroundWindow() };
        let can_activate = foreground.is_invalid()
            || Self::owner(foreground.into()).is_some_and(|(pid, _)| pid == host_pid)
            || window_class(foreground.into()).is_ok_and(|class| {
                matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd")
            });
        if can_activate {
            self.ensure_alive()?;
            // SAFETY: The Win32 calls take opaque HWNDs by value on the STA
            // and retain no pointers. The target identity was verified above.
            unsafe {
                if GetForegroundWindow() == foreground {
                    let _ = SetForegroundWindow(self.handle.into());
                }
            }
        }
        Ok(())
    }

    pub fn class_name(self) -> Result<String, NativeError> {
        self.ensure_alive()?;
        window_class(self.handle)
    }

    pub fn process_image(self) -> Result<String, NativeError> {
        let handle = ProcessHandle::open(self.pid)?;
        if handle.creation_time()? != self.process_created_100ns
            || Self::owner(self.handle) != Some((self.pid, self.thread_id))
        {
            return Err(NativeError::StaleWindow(self.handle.0));
        }
        let mut path = vec![0_u16; 32_768];
        let mut length = path.len() as u32;
        // SAFETY: handle is live, length equals the initialized buffer
        // capacity, and both remain valid during the synchronous query.
        unsafe {
            QueryFullProcessImageNameW(
                handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut length,
            )
        }
        .map_err(|error| win32_error("QueryFullProcessImageNameW", error))?;
        Ok(String::from_utf16_lossy(&path[..length as usize]))
    }

    pub fn is_msrdc(image: &str) -> bool {
        process_basename(image).eq_ignore_ascii_case("msrdc.exe")
    }

    /// Read only the attributes required for the exclusivity prefilter.
    /// This also works when a protected process denies query access.
    pub fn attributes(handle: WindowHandle) -> Result<WindowAttributes, NativeError> {
        let hwnd = handle.into();
        let style = window_long(hwnd, GWL_STYLE)?;
        let exstyle = window_long(hwnd, GWL_EXSTYLE)?;
        // SAFETY: IsWindowVisible takes an opaque HWND by value and borrows
        // no caller buffers on this thread.
        let visible = style & WS_VISIBLE.0 != 0 && unsafe { IsWindowVisible(hwnd).as_bool() };
        let top_level = style & WS_CHILD.0 == 0 && is_root(handle);
        Ok(WindowAttributes {
            top_level,
            visible,
            cloaked: visible && top_level && is_window_cloaked(handle)?,
            tool_window: exstyle & WS_EX_TOOLWINDOW.0 != 0,
            no_activate: exstyle & WS_EX_NOACTIVATE.0 != 0,
        })
    }

    pub fn is_cloaked(self) -> Result<bool, NativeError> {
        self.ensure_alive()?;
        is_window_cloaked(self.handle)
    }

    pub fn set_no_rounded_corners(self) -> Result<(), NativeError> {
        self.ensure_alive()?;
        set_corner_preference(self.handle, DWMWCP_DONOTROUND)
    }

    pub fn title(self) -> Result<String, NativeError> {
        self.ensure_alive()?;
        let hwnd = self.handle.into();
        // SAFETY: The HWND is opaque and the initialized title buffer is
        // exclusive to this same-thread Win32 query for its duration.
        let mut title = vec![0_u16; unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize + 1];
        // SAFETY: GetWindowTextW writes at most the advertised slice length
        // and does not retain the pointer to the window's title buffer.
        let length = unsafe { GetWindowTextW(hwnd, &mut title) }.max(0) as usize;
        Ok(String::from_utf16_lossy(&title[..length]))
    }

    /// Probe a candidate outside the capture reducer. The caller first checks
    /// the capture interval, then submits the returned identity to the reducer.
    /// The optional AppUserModelID probe uses the caller's COM STA.
    pub fn capture_candidate(
        self,
        criteria: &RailWindowCriteria,
    ) -> Result<Option<WindowIdentity>, NativeError> {
        let class_name = self.class_name()?;
        if class_name != "RAIL_WINDOW" {
            return Ok(None);
        }
        let process_image = self.process_image()?;
        if !Self::is_msrdc(&process_image) {
            return Ok(None);
        }
        let title = self.title()?;
        let app_id = (!criteria.matches_title(&title))
            .then(|| app_user_model_id(self.handle))
            .flatten();
        let matched = criteria.matches(
            RailWindow {
                process_image: &process_image,
                class_name: &class_name,
                title: &title,
                app_id: app_id.as_deref(),
            },
            true,
        );
        self.ensure_alive()?;
        Ok(matched.then_some(self.identity()))
    }

    pub fn details(self) -> Result<WindowDetails, NativeError> {
        self.ensure_alive()?;
        let hwnd = self.handle.into();
        let mut client = RECT::default();
        // SAFETY: hwnd is opaque and client is valid writable RECT storage.
        unsafe { GetClientRect(hwnd, &mut client) }
            .map_err(|error| win32_error("GetClientRect", error))?;
        // SAFETY: The DPI query takes a borrowed, opaque HWND by value.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        Ok(WindowDetails {
            title: self.title()?,
            rect: self.rect()?,
            client_rect: client.into(),
            style: window_long(hwnd, GWL_STYLE)?,
            exstyle: window_long(hwnd, GWL_EXSTYLE)?,
            dpi,
        })
    }

    pub fn rect(self) -> Result<Rect, NativeError> {
        self.ensure_alive()?;
        let mut rect = RECT::default();
        // SAFETY: GetWindowRect writes into the live RECT. A PerMonitorV2
        // caller gets physical virtual-screen coordinates for the opaque HWND.
        unsafe { GetWindowRect(self.handle.into(), &mut rect) }
            .map_err(|error| win32_error("GetWindowRect", error))?;
        Ok(rect.into())
    }

    pub fn presentation(self) -> Result<WindowPresentation, NativeError> {
        let rect = self.rect()?;
        let hwnd = self.handle.into();
        let style = window_long(hwnd, GWL_STYLE)?;
        let corner = corner_preference(self.handle)?;
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: placement has the API's initialized length and is writable
        // for GetWindowPlacement. The other calls only inspect this HWND.
        let normal = unsafe {
            GetWindowPlacement(hwnd, &mut placement)
                .map_err(|error| win32_error("GetWindowPlacement", error))?;
            !IsIconic(hwnd).as_bool() && !IsZoomed(hwnd).as_bool()
        };
        Ok(WindowPresentation {
            window: self,
            rect,
            style,
            corner,
            placement,
            normal,
            foreground_topmost: Cell::new(false),
        })
    }
}

impl WindowPresentation {
    pub fn set_borderless(&self, geometry: WindowGeometry) -> Result<(), NativeError> {
        self.place_borderless(geometry, true)
    }

    pub fn is_foreground_topmost(&self) -> bool {
        self.foreground_topmost.get()
    }

    pub fn set_foreground_topmost(&self, enabled: bool) -> Result<(), NativeError> {
        if self.is_foreground_topmost() == enabled {
            return Ok(());
        }
        self.window.ensure_alive()?;
        let after = if enabled {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        // SAFETY: The coordinator STA verified the foreign HWND's identity.
        // Win32 receives only by-value arguments and queues across input threads.
        unsafe {
            SetWindowPos(
                self.window.handle.into(),
                Some(after),
                0,
                0,
                0,
                0,
                SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER,
            )
        }
        .map_err(|error| win32_error("SetWindowPos (RAIL topmost)", error))?;
        self.foreground_topmost.set(enabled);
        Ok(())
    }

    /// Used after location-change debounce. Corrections preserve the current
    /// z-order, even if another window has become foreground in the meantime.
    pub fn correct_borderless(&self, geometry: WindowGeometry) -> Result<(), NativeError> {
        self.place_borderless(geometry, false)
    }

    fn place_borderless(&self, geometry: WindowGeometry, raise: bool) -> Result<(), NativeError> {
        if geometry.width <= 0 || geometry.height <= 0 {
            return Err(NativeError::InvalidGeometry("RAIL window"));
        }
        self.window.ensure_alive()?;
        let hwnd = self.window.handle.into();
        // SAFETY: These queries inspect the opaque, identity-checked HWND.
        let show_normal = unsafe { IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() };
        if raise && show_normal {
            let placement = WINDOWPLACEMENT {
                flags: WPF_ASYNCWINDOWPLACEMENT,
                showCmd: SW_SHOWNOACTIVATE.0 as u32,
                ..self.placement
            };
            // SAFETY: The initialized placement and its size live through the
            // call on this STA. Win32 copies the asynchronous request.
            unsafe { SetWindowPlacement(hwnd, &placement) }
                .map_err(|error| win32_error("SetWindowPlacement (show normal)", error))?;
        }
        self.window.ensure_alive()?;
        let current_style = window_long(hwnd, GWL_STYLE)?;
        if current_style & DECORATIONS != 0 {
            set_window_long(hwnd, GWL_STYLE, current_style & !DECORATIONS)?;
        }
        self.window.set_no_rounded_corners()?;
        self.window.ensure_alive()?;
        let mut flags = SWP_ASYNCWINDOWPOS | SWP_FRAMECHANGED | SWP_NOACTIVATE;
        let insert_after = raise.then_some(HWND_TOP);
        if !raise {
            flags |= SWP_NOZORDER;
        }
        // SAFETY: The HWND was checked just above. Geometry is physical
        // rcMonitor and all parameters are by value. Win32 queues foreign
        // window placement when the input queues differ.
        unsafe {
            SetWindowPos(
                hwnd,
                insert_after,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
                flags,
            )
        }
        .map_err(|error| win32_error("SetWindowPos (borderless)", error))
    }

    pub fn borderless_matches(&self, geometry: WindowGeometry) -> Result<bool, NativeError> {
        let rect = self.window.rect()?;
        let style = window_long(self.window.handle.into(), GWL_STYLE)?;
        Ok(rect.left == geometry.x
            && rect.top == geometry.y
            && i32::try_from(rect.width()) == Ok(geometry.width)
            && i32::try_from(rect.height()) == Ok(geometry.height)
            && style & DECORATIONS == 0
            && corner_preference(self.window.handle)? == DWMWCP_DONOTROUND)
    }

    pub fn restore(&self) -> Result<(), NativeError> {
        let z_order = self.set_foreground_topmost(false);
        self.window.ensure_alive()?;
        let hwnd = self.window.handle.into();
        let style = set_window_long(hwnd, GWL_STYLE, self.style);
        self.window.ensure_alive()?;
        let corner = set_corner_preference(self.window.handle, self.corner);
        // SAFETY: The opaque HWND was identity-checked for this STA operation.
        let normal_now = unsafe { !IsIconic(hwnd).as_bool() && !IsZoomed(hwnd).as_bool() };
        let placement = if self.normal && normal_now {
            Ok(())
        } else {
            self.window.ensure_alive()?;
            let placement = WINDOWPLACEMENT {
                flags: self.placement.flags | WPF_ASYNCWINDOWPLACEMENT,
                showCmd: if self.normal {
                    SW_SHOWNOACTIVATE.0 as u32
                } else {
                    self.placement.showCmd
                },
                ..self.placement
            };
            // SAFETY: The complete initialized GetWindowPlacement result and
            // size are on the STA stack. Win32 copies the asynchronous request.
            unsafe { SetWindowPlacement(hwnd, &placement) }
                .map_err(|error| win32_error("SetWindowPlacement (restore)", error))
        };
        self.window.ensure_alive()?;
        let mut flags = SWP_ASYNCWINDOWPOS | SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER;
        if !self.normal {
            flags |= SWP_NOMOVE | SWP_NOSIZE;
        }
        // SAFETY: The original physical coordinates and valid HWND are passed
        // by value. For a minimized or maximized window only the frame is refreshed.
        let frame = unsafe {
            SetWindowPos(
                hwnd,
                None,
                self.rect.left,
                self.rect.top,
                self.rect.width() as i32,
                self.rect.height() as i32,
                flags,
            )
        }
        .map_err(|error| win32_error("SetWindowPos (restore)", error));
        z_order.and(style).and(corner).and(placement).and(frame)
    }
}

struct ProcessHandle(HANDLE);

impl ProcessHandle {
    fn open(pid: u32) -> Result<Self, NativeError> {
        // SAFETY: This uses only the HWND owner's PID and limited query access.
        // An owned process handle is returned to the calling thread.
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map(Self)
            .map_err(|error| win32_error("OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)", error))
    }

    fn creation_time(&self) -> Result<u64, NativeError> {
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: The process handle is owned and each FILETIME points to
        // separate writable storage on this thread for this call.
        unsafe { GetProcessTimes(self.0, &mut created, &mut exited, &mut kernel, &mut user) }
            .map_err(|error| win32_error("GetProcessTimes", error))?;
        Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: Only successful OpenProcess results construct this guard
        // and it closes the owned handle exactly once.
        drop(unsafe { CloseHandle(self.0) });
    }
}

pub(crate) fn window_long(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX) -> Result<u32, NativeError> {
    // SAFETY: The accessor reads a LONG_PTR field selected by a Win32 index.
    // The last-error slot is local to the calling thread.
    let (value, status) = unsafe {
        SetLastError(WIN32_ERROR(0));
        let value = GetWindowLongPtrW(hwnd, index);
        (value, GetLastError())
    };
    if value == 0 && status.0 != 0 {
        Err(win32_error(
            "GetWindowLongPtrW",
            HRESULT::from_win32(status.0).into(),
        ))
    } else {
        Ok(value as u32)
    }
}

pub(crate) fn set_window_long(
    hwnd: HWND,
    index: WINDOW_LONG_PTR_INDEX,
    style: u32,
) -> Result<(), NativeError> {
    // SAFETY: GWL_STYLE and GWL_EXSTYLE are 32-bit bitfields even on x64.
    // Win32 borrows no pointers and GetLastError reads this thread's slot.
    let (previous, status) = unsafe {
        SetLastError(WIN32_ERROR(0));
        let previous = SetWindowLongPtrW(hwnd, index, style as i32 as isize);
        (previous, GetLastError())
    };
    if previous == 0 && status.0 != 0 {
        Err(win32_error(
            "SetWindowLongPtrW",
            HRESULT::from_win32(status.0).into(),
        ))
    } else {
        Ok(())
    }
}

fn is_root(handle: WindowHandle) -> bool {
    // SAFETY: GetAncestor only borrows the opaque HWND for a synchronous query.
    handle.0 != 0 && unsafe { GetAncestor(handle.into(), GA_ROOT) } == HWND::from(handle)
}

pub(crate) fn window_class(handle: WindowHandle) -> Result<String, NativeError> {
    let mut class = [0_u16; 256];
    // SAFETY: The UTF-16 buffer is live and the binding passes its exact
    // length to GetClassNameW on the calling thread.
    let length = unsafe { GetClassNameW(handle.into(), &mut class) };
    if length == 0 {
        return Err(win32_error("GetClassNameW", Error::from_thread()));
    }
    Ok(String::from_utf16_lossy(&class[..length as usize]))
}

fn is_window_cloaked(handle: WindowHandle) -> Result<bool, NativeError> {
    let mut flags = 0_u32;
    // SAFETY: DWMWA_CLOAKED writes one DWORD into the initialized stack
    // value. The borrowed HWND and output pointer are valid for this query.
    unsafe {
        DwmGetWindowAttribute(
            handle.into(),
            DWMWA_CLOAKED,
            (&mut flags as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    }
    .map_err(|error| win32_error("DwmGetWindowAttribute(DWMWA_CLOAKED)", error))?;
    Ok(flags != 0)
}

fn corner_preference(handle: WindowHandle) -> Result<DWM_WINDOW_CORNER_PREFERENCE, NativeError> {
    let mut preference = DWM_WINDOW_CORNER_PREFERENCE::default();
    // SAFETY: This attribute reads one 32-bit DWM_WINDOW_CORNER_PREFERENCE
    // into the calling thread's writable stack slot.
    unsafe {
        DwmGetWindowAttribute(
            handle.into(),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&mut preference as *mut DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        )
    }
    .map_err(|error| {
        win32_error(
            "DwmGetWindowAttribute(DWMWA_WINDOW_CORNER_PREFERENCE)",
            error,
        )
    })?;
    Ok(preference)
}

fn set_corner_preference(
    handle: WindowHandle,
    preference: DWM_WINDOW_CORNER_PREFERENCE,
) -> Result<(), NativeError> {
    // SAFETY: DWM copies this 32-bit preference from live stack storage.
    // The identity of the opaque HWND is checked by the calling STA.
    unsafe {
        DwmSetWindowAttribute(
            handle.into(),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&preference as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        )
    }
    .map_err(|error| {
        win32_error(
            "DwmSetWindowAttribute(DWMWA_WINDOW_CORNER_PREFERENCE)",
            error,
        )
    })
}

fn app_user_model_id(handle: WindowHandle) -> Option<String> {
    // SAFETY: The SDK returns an owned IPropertyStore reference for the
    // opaque HWND. The probe uses and drops it on the caller's STA.
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(handle.into()) }.ok()?;
    // SAFETY: APP_USER_MODEL_ID has the SDK PROPERTYKEY layout. GetValue
    // returns an owned PROPVARIANT which this STA clears before return.
    let mut value = unsafe { store.GetValue(&APP_USER_MODEL_ID) }.ok()?;
    // SAFETY: The initialized PROPVARIANT lives through conversion. Any
    // non-null output is a COM-allocated NUL-terminated UTF-16 string.
    let text = unsafe { PropVariantToStringAlloc(&value) }.ok();
    // SAFETY: The value is owned by this thread and is cleared once here.
    drop(unsafe { PropVariantClear(&mut value) });
    let text = text.filter(|text| !text.is_null())?;
    // SAFETY: The allocation remains live through conversion, then the
    // owner returns it to the COM task allocator.
    unsafe {
        let result = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast::<c_void>()));
        result
    }
}

pub(crate) fn refresh_frame(hwnd: HWND) -> Result<(), NativeError> {
    let flags: SET_WINDOW_POS_FLAGS =
        SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER;
    // SAFETY: The caller owns hwnd on this thread. All placement arguments
    // are passed by value, and these flags preserve position and activation.
    unsafe { SetWindowPos(hwnd, None, 0, 0, 0, 0, flags) }
        .map_err(|error| win32_error("SetWindowPos (frame refresh)", error))
}
