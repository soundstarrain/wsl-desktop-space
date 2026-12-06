use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::mem::size_of;
use std::rc::Rc;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AD_CLOCKWISE, Arc as GdiArc, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint,
    BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection,
    CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DIB_RGB_COLORS, DRAW_TEXT_FORMAT,
    DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, FrameRect, GetStockObject, HBRUSH, HDC,
    HGDIOBJ, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, SelectObject,
    SetArcDirection, SetBkMode, SetTextColor, SetViewportOrgEx, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GetClientRect, HWND_BOTTOM,
    IDC_ARROW, KillTimer, LoadCursorW, MA_NOACTIVATEANDEAT, SIZE_MINIMIZED, SWP_HIDEWINDOW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetTimer, SetWindowPos,
    WM_CANCELMODE, WM_CLOSE, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_PAINT, WM_SETFOCUS, WM_SIZE, WM_TIMER,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{Error, w};
use wsldesk_core::rpc::CheckStatus;
use wsldesk_vdesk::WindowHandle;

use crate::message_pump::{MessagePump, WakeKind, WakeSender, register_window_class};
use crate::native_window::{refresh_frame, set_window_long, window_long};
use crate::splash::{SplashAction, SplashErrorDetails, SplashHost, SplashStatus, SplashViewModel};
use crate::window::WindowGeometry;
use crate::{NativeError, win32_error};

const ANIMATION_TIMER: usize = 1;
const ANIMATION_INTERVAL_MS: u32 = 33;
const MAX_BACK_BUFFER_ROWS: i32 = 128;
const MAX_PENDING_ACTIONS: usize = 16;

thread_local! {
    static WINDOWS: RefCell<HashMap<WindowHandle, Rc<SplashState>>> = RefCell::default();
}

pub struct NativeSplash {
    hwnd: HWND,
    state: Rc<SplashState>,
}

struct SplashState {
    wake: WakeSender,
    view: RefCell<Rc<SplashViewModel>>,
    dpi: Cell<u32>,
    visible: Cell<bool>,
    minimized: Cell<bool>,
    linux_desktop_active: Cell<bool>,
    covered: Cell<bool>,
    animation_started: Cell<Option<Instant>>,
    focus: Cell<usize>,
    has_focus: Cell<bool>,
    pressed: Cell<Option<usize>>,
    actions: RefCell<VecDeque<SplashAction>>,
    cache: RefCell<Option<PaintCache>>,
    paint_error: RefCell<Option<NativeError>>,
}

impl SplashState {
    fn exposed(&self) -> bool {
        self.visible.get()
            && !self.minimized.get()
            && self.linux_desktop_active.get()
            && !self.covered.get()
    }

    fn sync_timer(&self, hwnd: HWND) -> Result<(), NativeError> {
        let animate =
            self.exposed() && matches!(self.view.borrow().status, SplashStatus::Progress(_));
        if animate && self.animation_started.get().is_none() {
            // SAFETY: The timer belongs to this STA's splash HWND and only
            // posts WM_TIMER with the supplied numeric ID.
            if unsafe { SetTimer(Some(hwnd), ANIMATION_TIMER, ANIMATION_INTERVAL_MS, None) } == 0 {
                return Err(win32_error("SetTimer (splash)", Error::from_thread()));
            }
            self.animation_started.set(Some(Instant::now()));
        } else if !animate && self.animation_started.get().is_some() {
            // SAFETY: This ID is the animation timer registered for this
            // live HWND. Already queued ticks are ignored by the callback.
            unsafe { KillTimer(Some(hwnd), ANIMATION_TIMER) }
                .map_err(|error| win32_error("KillTimer (splash)", error))?;
            self.animation_started.set(None);
        }
        Ok(())
    }

    fn report(&self, result: Result<(), NativeError>) {
        if let Err(error) = result {
            self.paint_error.replace(Some(error));
        }
    }

    fn queue_action(&self, action: SplashAction) {
        {
            let mut actions = self.actions.borrow_mut();
            if actions.back() != Some(&action) && actions.len() < MAX_PENDING_ACTIONS {
                actions.push_back(action);
            }
        }
        drop(self.wake.post(WakeKind::SplashAction));
    }

    fn layout(&self, hwnd: HWND, action_count: usize) -> Result<Layout, NativeError> {
        let mut rect = RECT::default();
        // SAFETY: The current splash HWND belongs to this thread. The RECT
        // is writable for the duration of the synchronous query.
        unsafe { GetClientRect(hwnd, &mut rect) }
            .map_err(|error| win32_error("GetClientRect (splash)", error))?;
        Ok(Layout::new(
            rect.right,
            rect.bottom,
            self.dpi.get(),
            action_count,
        ))
    }
}

impl NativeSplash {
    /// Create a hidden, unowned top-level popup. Move it to the Linux desktop
    /// through the virtual-desktop adapter before showing it.
    pub fn new(pump: &MessagePump, geometry: WindowGeometry) -> Result<Self, NativeError> {
        validate_geometry(geometry)?;
        let _dpi = DpiContext::per_monitor_v2()?;
        // SAFETY: IDC_ARROW identifies a shared system cursor. The class
        // borrows the handle for the lifetime of this process.
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }
            .map_err(|error| win32_error("LoadCursorW", error))?;
        let class = w!("WSLDesktopSpace.Splash");
        let instance = register_window_class(class, Some(splash_proc), cursor)?;
        // SAFETY: The registered static class and title live for the call.
        // The popup has no parent, menu or user-data pointer.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                w!("WSL Desktop Space"),
                WS_POPUP,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|error| win32_error("CreateWindowExW (splash)", error))?;
        // SAFETY: This is the live popup created on this PerMonitorV2 thread.
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let state = Rc::new(SplashState {
            wake: pump.wake_sender(),
            view: RefCell::new(Rc::new(SplashViewModel {
                distro: "WSL".into(),
                status: SplashStatus::Idle,
                actions: Vec::new(),
            })),
            dpi: Cell::new(dpi),
            visible: Cell::new(false),
            minimized: Cell::new(false),
            linux_desktop_active: Cell::new(false),
            covered: Cell::new(false),
            animation_started: Cell::new(None),
            focus: Cell::new(0),
            has_focus: Cell::new(false),
            pressed: Cell::new(None),
            actions: RefCell::default(),
            cache: RefCell::default(),
            paint_error: RefCell::default(),
        });
        WINDOWS.with(|windows| windows.borrow_mut().insert(hwnd.into(), state.clone()));
        Ok(Self { hwnd, state })
    }

    /// Update on virtual-desktop and hosted-RAIL visibility changes.
    pub fn set_exposure(
        &self,
        linux_desktop_active: bool,
        covered_by_rail: bool,
    ) -> Result<(), NativeError> {
        let was_exposed = self.state.exposed();
        self.state.linux_desktop_active.set(linux_desktop_active);
        self.state.covered.set(covered_by_rail);
        let timer = self.state.sync_timer(self.hwnd);
        if self.state.exposed() && !was_exposed {
            invalidate(self.hwnd, None);
        } else if !self.state.exposed() && was_exposed {
            self.state.cache.take();
        }
        timer
    }

    pub fn drain_actions(&self) -> Vec<SplashAction> {
        self.state.actions.borrow_mut().drain(..).collect()
    }

    pub fn take_paint_error(&self) -> Option<NativeError> {
        self.state.paint_error.take()
    }
}

impl SplashHost for NativeSplash {
    type Error = NativeError;

    fn hwnd(&self) -> WindowHandle {
        self.hwnd.into()
    }

    fn set_geometry(&mut self, geometry: WindowGeometry) -> Result<(), Self::Error> {
        validate_geometry(geometry)?;
        let _dpi = DpiContext::per_monitor_v2()?;
        // SAFETY: This STA owns the popup. Positions are physical monitor
        // coordinates and no pointers cross this placement call.
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        }
        .map_err(|error| win32_error("SetWindowPos (splash geometry)", error))
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), Self::Error> {
        if self.state.visible.get() == visible {
            return self.state.sync_timer(self.hwnd);
        }
        let (after, flags) = if visible {
            (Some(HWND_BOTTOM), SWP_SHOWWINDOW)
        } else {
            (None, SWP_HIDEWINDOW | SWP_NOZORDER)
        };
        // SAFETY: The popup belongs to the owner thread. Win32 uses only
        // value arguments and keeps any hosted RAIL above the backdrop.
        unsafe {
            SetWindowPos(
                self.hwnd,
                after,
                0,
                0,
                0,
                0,
                flags | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
        }
        .map_err(|error| win32_error("SetWindowPos (splash visibility)", error))?;
        self.state.visible.set(visible);
        if visible {
            invalidate(self.hwnd, None);
        } else {
            self.state.cache.take();
        }
        self.state.sync_timer(self.hwnd)
    }

    fn render(&mut self, view: &SplashViewModel) -> Result<(), Self::Error> {
        let exstyle = window_long(self.hwnd, GWL_EXSTYLE)?;
        let interactive_style = if view.status.is_interactive() {
            exstyle & !WS_EX_NOACTIVATE.0
        } else {
            exstyle | WS_EX_NOACTIVATE.0
        };
        let changed = self.state.view.borrow().as_ref() != view;
        if changed {
            let actions_changed =
                self.state.view.borrow().visible_actions() != view.visible_actions();
            if actions_changed {
                self.state.focus.set(0);
                self.state.pressed.set(None);
            }
            self.state.view.replace(Rc::new(view.clone()));
        }
        if interactive_style != exstyle {
            set_window_long(self.hwnd, GWL_EXSTYLE, interactive_style)?;
            refresh_frame(self.hwnd)?;
        }
        if changed && self.state.visible.get() {
            invalidate(self.hwnd, None);
        }
        self.state.sync_timer(self.hwnd)
    }
}

impl Drop for NativeSplash {
    fn drop(&mut self) {
        WINDOWS.with(|windows| windows.borrow_mut().remove(&self.hwnd.into()));
        // SAFETY: This STA owns the window and any remaining animation timer.
        // Removing the callback state first prevents access during teardown.
        drop(unsafe { DestroyWindow(self.hwnd) });
    }
}

struct DpiContext(DPI_AWARENESS_CONTEXT);

impl DpiContext {
    fn per_monitor_v2() -> Result<Self, NativeError> {
        // SAFETY: Changes only this STA's DPI context; the guard restores the
        // previous opaque context on the same thread.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.is_invalid() {
            return Err(win32_error(
                "SetThreadDpiAwarenessContext",
                Error::from_thread(),
            ));
        }
        Ok(Self(previous))
    }
}

impl Drop for DpiContext {
    fn drop(&mut self) {
        // SAFETY: This context was returned by Win32 on the same STA.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

fn validate_geometry(geometry: WindowGeometry) -> Result<(), NativeError> {
    if geometry.width > 0 && geometry.height > 0 {
        Ok(())
    } else {
        Err(NativeError::InvalidGeometry("splash"))
    }
}

fn invalidate(hwnd: HWND, rect: Option<RECT>) {
    // SAFETY: The RECT, if provided, is copied synchronously while live
    // on this thread. The splash handles background painting in its DIB.
    let _ = unsafe { InvalidateRect(Some(hwnd), rect.as_ref().map(std::ptr::from_ref), false) };
}

unsafe extern "system" fn splash_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state = WINDOWS.with(|windows| windows.borrow().get(&hwnd.into()).cloned());
    if let Some(state) = state {
        match msg {
            WM_CLOSE => return LRESULT(0),
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                state.report(paint(hwnd, &state));
                return LRESULT(0);
            }
            WM_TIMER if wparam.0 == ANIMATION_TIMER => {
                if state.animation_started.get().is_some() && state.exposed() {
                    match state.layout(hwnd, 0) {
                        Ok(layout) => invalidate(hwnd, Some(layout.spinner_dirty())),
                        Err(error) => state.report(Err(error)),
                    }
                }
                return LRESULT(0);
            }
            WM_SIZE => {
                state.minimized.set(wparam.0 as u32 == SIZE_MINIMIZED);
                state.report(state.sync_timer(hwnd));
                invalidate(hwnd, None);
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                state.dpi.set((wparam.0 as u16).max(1).into());
                invalidate(hwnd, None);
                drop(state.wake.post_display_change());
                return LRESULT(0);
            }
            WM_MOUSEACTIVATE if !state.view.borrow().status.is_interactive() => {
                return LRESULT(MA_NOACTIVATEANDEAT as isize);
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                state.has_focus.set(msg == WM_SETFOCUS);
                state.pressed.set(None);
                invalidate(hwnd, None);
            }
            WM_CANCELMODE => state.pressed.set(None),
            WM_KEYDOWN => {
                if handle_key(hwnd, &state, wparam.0 as u16, lparam.0 & (1 << 30) != 0) {
                    return LRESULT(0);
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP => {
                handle_click(hwnd, &state, msg == WM_LBUTTONDOWN, lparam);
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: These arguments were supplied by User32 to this WNDPROC.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn handle_key(hwnd: HWND, state: &SplashState, key: u16, repeat: bool) -> bool {
    let view = state.view.borrow().clone();
    let actions = view.visible_actions();
    if actions.is_empty() {
        return false;
    }
    match key {
        key if key == VK_TAB.0 => {
            // SAFETY: Reads the state of Shift for the calling window thread.
            let reverse = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
            let step = if reverse { actions.len() - 1 } else { 1 };
            state.focus.set((state.focus.get() + step) % actions.len());
            invalidate(hwnd, None);
        }
        key if key == VK_RETURN.0 || key == VK_SPACE.0 => {
            if !repeat && let Some(action) = actions.get(state.focus.get()) {
                state.queue_action(*action);
            }
        }
        key if key == VK_ESCAPE.0 => {
            if !repeat {
                state.queue_action(SplashAction::ReturnToWindows);
            }
        }
        _ => return false,
    }
    true
}

fn handle_click(hwnd: HWND, state: &SplashState, down: bool, position: LPARAM) {
    let view = state.view.borrow().clone();
    let actions = view.visible_actions();
    if actions.is_empty() {
        return;
    }
    let Ok(layout) = state.layout(hwnd, actions.len()) else {
        return;
    };
    let x = i32::from(position.0 as i16);
    let y = i32::from((position.0 >> 16) as i16);
    let button = (0..actions.len()).find(|index| {
        let rect = layout.button(*index);
        x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
    });
    if down {
        state.pressed.set(button);
        if let Some(index) = button {
            state.focus.set(index);
            invalidate(hwnd, None);
        }
    } else if let Some(index) = state.pressed.take()
        && button == Some(index)
    {
        state.queue_action(actions[index]);
    }
}

struct Layout {
    card: RECT,
    title: RECT,
    heading: RECT,
    body: RECT,
    spinner: RECT,
    bottom: i32,
    columns: usize,
    button_width: i32,
    button_height: i32,
    gap: i32,
}

impl Layout {
    fn new(width: i32, height: i32, dpi: u32, actions: usize) -> Self {
        let px = |value| scale(value, dpi);
        let margin = px(24).min(width / 12).min(height / 12);
        let card_width = px(680).min(width - 2 * margin);
        let inset = px(34).min(card_width / 8);
        let inner = card_width - 2 * inset;
        let gap = px(10);
        let columns = ((inner + gap) / (px(138) + gap)).max(1) as usize;
        let columns = columns.min(actions.max(1));
        let button_height = px(42);
        let button_rows = actions.div_ceil(columns) as i32;
        let buttons_height = button_rows * (button_height + gap);
        let card_height = (if actions == 0 {
            px(216)
        } else {
            px(330) + buttons_height
        })
        .min(height - 2 * margin);
        let left = (width - card_width) / 2;
        let top = (height - card_height) / 2;
        let right = left + card_width;
        let bottom = top + card_height;
        let x = left + inset;
        let line_right = right - inset;
        let title_top = top + inset;
        let heading_top = title_top + px(55);
        let body_top = heading_top + px(39);
        let spinner_top = heading_top - px(3);
        Self {
            card: rect(left, top, right, bottom),
            title: rect(x, title_top, line_right, title_top + px(43)),
            heading: rect(
                x,
                heading_top,
                line_right - if actions == 0 { px(42) } else { 0 },
                heading_top + px(36),
            ),
            body: rect(
                x,
                body_top,
                line_right,
                bottom - inset - buttons_height - gap,
            ),
            spinner: rect(
                line_right - px(28),
                spinner_top,
                line_right,
                spinner_top + px(28),
            ),
            bottom: bottom - inset - buttons_height + if button_rows > 0 { gap } else { 0 },
            columns,
            button_width: ((inner + gap) / columns as i32 - gap).max(1),
            button_height,
            gap,
        }
    }

    fn button(&self, index: usize) -> RECT {
        let x = self.title.left + (index % self.columns) as i32 * (self.button_width + self.gap);
        let y = self.bottom + (index / self.columns) as i32 * (self.button_height + self.gap);
        rect(x, y, x + self.button_width, y + self.button_height)
    }

    fn spinner_dirty(&self) -> RECT {
        let border = (self.spinner.right - self.spinner.left) / 8 + 1;
        rect(
            self.spinner.left - border,
            self.spinner.top - border,
            self.spinner.right + border,
            self.spinner.bottom + border,
        )
    }
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

fn intersects(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn scale(value: i32, dpi: u32) -> i32 {
    ((i64::from(value) * i64::from(dpi) + 48) / 96) as i32
}

struct Paint<'a> {
    hwnd: HWND,
    info: &'a PAINTSTRUCT,
}

impl Drop for Paint<'_> {
    fn drop(&mut self) {
        // SAFETY: Matches this thread's successful BeginPaint call and uses
        // its initialized PAINTSTRUCT before the stack slot expires.
        let _ = unsafe { EndPaint(self.hwnd, self.info) };
    }
}

fn paint(hwnd: HWND, state: &SplashState) -> Result<(), NativeError> {
    let mut info = PAINTSTRUCT::default();
    // SAFETY: The window is in its owner-thread WM_PAINT callback. This
    // writable structure lives through BeginPaint and EndPaint.
    let dc = unsafe { BeginPaint(hwnd, &mut info) };
    if dc.is_invalid() {
        return Err(win32_error("BeginPaint", Error::from_thread()));
    }
    let _paint = Paint { hwnd, info: &info };
    let dirty = info.rcPaint;
    if dirty.right <= dirty.left || dirty.bottom <= dirty.top {
        return Ok(());
    }
    let view = state.view.borrow().clone();
    let layout = state.layout(hwnd, view.visible_actions().len())?;
    let mut cache = state.cache.take();
    let result = (|| {
        if cache
            .as_ref()
            .is_none_or(|cache| cache.dpi != state.dpi.get())
        {
            cache = Some(PaintCache::new(state.dpi.get())?);
        }
        let cache = cache.as_mut().expect("created the DPI paint cache above");
        let animation = state.animation_started.get().map_or(0.0, |start| {
            start.elapsed().as_secs_f64().fract() * std::f64::consts::TAU
        });
        cache.draw(
            dc,
            dirty,
            &layout,
            &view,
            state.has_focus.get().then(|| state.focus.get()),
            animation,
        )
    })();
    if state.exposed() {
        state.cache.replace(cache);
    }
    if result.is_err() {
        // SAFETY: The paint DC and dirty RECT are live until the guard calls
        // EndPaint. The stock brush is shared and requires no deletion.
        unsafe { FillRect(dc, &dirty, HBRUSH(GetStockObject(BLACK_BRUSH).0)) };
    }
    result
}

struct GdiObject(HGDIOBJ);

impl GdiObject {
    fn checked(handle: HGDIOBJ, operation: &'static str) -> Result<Self, NativeError> {
        if handle.is_invalid() {
            return Err(win32_error(operation, Error::from_thread()));
        }
        Ok(Self(handle))
    }

    fn brush(color: COLORREF) -> Result<Self, NativeError> {
        // SAFETY: The color is passed by value and GDI returns an owned brush.
        Self::checked(
            unsafe { CreateSolidBrush(color) }.into(),
            "CreateSolidBrush",
        )
    }

    fn font(height: i32, weight: i32) -> Result<Self, NativeError> {
        // SAFETY: The font face is a static, NUL-terminated name. The returned
        // font is owned by the calling thread and never outlives selection.
        let font = unsafe {
            CreateFontW(
                -height.max(1),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            )
        };
        Self::checked(font.into(), "CreateFontW")
    }
}

impl Drop for GdiObject {
    fn drop(&mut self) {
        // SAFETY: GDI created this owned object. It has been deselected or
        // its memory DC has already been destroyed on the same STA.
        let _ = unsafe { DeleteObject(self.0) };
    }
}

struct MemoryDc(HDC);

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: This thread owns the compatible memory DC exclusively.
        let _ = unsafe { DeleteDC(self.0) };
    }
}

struct Selection<'a> {
    dc: HDC,
    previous: HGDIOBJ,
    _object: &'a GdiObject,
}

impl<'a> Selection<'a> {
    fn new(dc: HDC, object: &'a GdiObject) -> Result<Self, NativeError> {
        // SAFETY: The DC and GDI object are live on the same thread. The
        // returned selection is restored before either can be destroyed.
        let previous = unsafe { SelectObject(dc, object.0) };
        if previous.is_invalid() {
            return Err(win32_error("SelectObject", Error::from_thread()));
        }
        Ok(Self {
            dc,
            previous,
            _object: object,
        })
    }
}

impl Drop for Selection<'_> {
    fn drop(&mut self) {
        // SAFETY: This restores the original handle in the live memory DC.
        unsafe { SelectObject(self.dc, self.previous) };
    }
}

struct BackBuffer {
    // The DC drops first so the bitmap is no longer selected when freed.
    dc: MemoryDc,
    _bitmap: GdiObject,
    width: i32,
    height: i32,
}

impl BackBuffer {
    fn new(width: i32, height: i32) -> Result<Self, NativeError> {
        // SAFETY: A null source creates a memory-compatible DC owned by this STA.
        let dc = MemoryDc(unsafe { CreateCompatibleDC(None) });
        if dc.0.is_invalid() {
            return Err(win32_error("CreateCompatibleDC", Error::from_thread()));
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: The initialized top-down BITMAPINFO and writable pointer
        // slot remain on the stack until GDI returns the owned DIB section.
        let bitmap =
            unsafe { CreateDIBSection(Some(dc.0), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
                .map_err(|error| win32_error("CreateDIBSection", error))?;
        let bitmap = GdiObject(bitmap.into());
        // SAFETY: Both handles are owned by this STA. The DC is destroyed
        // first, releasing the selection before the bitmap's destructor.
        if unsafe { SelectObject(dc.0, bitmap.0) }.is_invalid() {
            return Err(win32_error(
                "SelectObject (back buffer)",
                Error::from_thread(),
            ));
        }
        Ok(Self {
            dc,
            _bitmap: bitmap,
            width,
            height,
        })
    }
}

struct PaintCache {
    dpi: u32,
    title_font: GdiObject,
    heading_font: GdiObject,
    body_font: GdiObject,
    background: GdiObject,
    card: GdiObject,
    outline: GdiObject,
    button: GdiObject,
    accent: GdiObject,
    arc: GdiObject,
    buffer: Option<BackBuffer>,
}

impl PaintCache {
    fn new(dpi: u32) -> Result<Self, NativeError> {
        let arc_color = rgb(129, 184, 255);
        // SAFETY: Style, pixel width and color are by value. GDI returns a
        // new pen owned by the drawing thread.
        let pen = unsafe { CreatePen(PS_SOLID, scale(2, dpi).max(1), arc_color) };
        Ok(Self {
            dpi,
            arc: GdiObject::checked(pen.into(), "CreatePen")?,
            title_font: GdiObject::font(scale(32, dpi), FW_SEMIBOLD.0 as i32)?,
            heading_font: GdiObject::font(scale(21, dpi), FW_SEMIBOLD.0 as i32)?,
            body_font: GdiObject::font(scale(16, dpi), FW_NORMAL.0 as i32)?,
            background: GdiObject::brush(rgb(13, 17, 25))?,
            card: GdiObject::brush(rgb(23, 30, 43))?,
            outline: GdiObject::brush(rgb(55, 69, 90))?,
            button: GdiObject::brush(rgb(37, 51, 72))?,
            accent: GdiObject::brush(arc_color)?,
            buffer: None,
        })
    }

    fn draw(
        &mut self,
        dc: HDC,
        dirty: RECT,
        layout: &Layout,
        view: &SplashViewModel,
        focus: Option<usize>,
        angle: f64,
    ) -> Result<(), NativeError> {
        let width = dirty.right - dirty.left;
        let height = (dirty.bottom - dirty.top).min(MAX_BACK_BUFFER_ROWS);
        if self
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.width < width || buffer.height < height)
        {
            self.buffer = Some(BackBuffer::new(width, height)?);
        }
        let mem = self
            .buffer
            .as_ref()
            .expect("allocated the back buffer above")
            .dc
            .0;
        let spinner = layout.spinner_dirty();
        let arc_only = matches!(view.status, SplashStatus::Progress(_))
            && spinner.left <= dirty.left
            && spinner.top <= dirty.top
            && spinner.right >= dirty.right
            && spinner.bottom >= dirty.bottom;
        let content = (!arc_only).then(|| Content::from_view(view, focus, angle));
        let mut top = dirty.top;
        while top < dirty.bottom {
            let bottom = (top + height).min(dirty.bottom);
            let tile = rect(dirty.left, top, dirty.right, bottom);
            // SAFETY: This STA owns the DIB DC. Translations and modes are
            // values and this call requests no output buffer.
            unsafe {
                let _ = SetViewportOrgEx(mem, -tile.left, -tile.top, None);
                SetBkMode(mem, TRANSPARENT);
            }
            if let Some(content) = &content {
                self.draw_tile(mem, tile, layout, content)?;
            } else {
                fill(mem, tile, &self.card);
                self.draw_arc(mem, layout.spinner, angle)?;
            }
            // SAFETY: Both DCs are live on this thread and the blit source
            // region maps to the initialized tile of the selected DIB.
            unsafe {
                BitBlt(
                    dc,
                    tile.left,
                    tile.top,
                    width,
                    tile.bottom - tile.top,
                    Some(mem),
                    tile.left,
                    tile.top,
                    SRCCOPY,
                )
            }
            .map_err(|error| win32_error("BitBlt (splash)", error))?;
            top = bottom;
        }
        Ok(())
    }

    fn draw_tile(
        &self,
        dc: HDC,
        tile: RECT,
        layout: &Layout,
        content: &Content<'_>,
    ) -> Result<(), NativeError> {
        fill(dc, tile, &self.background);
        if !intersects(tile, layout.card) {
            return Ok(());
        }
        fill(dc, layout.card, &self.card);
        frame(dc, layout.card, &self.outline);
        for (area, font, color, text_value, format) in [
            (
                layout.title,
                &self.title_font,
                rgb(240, 245, 252),
                content.title,
                DT_SINGLELINE,
            ),
            (
                layout.heading,
                &self.heading_font,
                content.heading_color,
                content.heading.as_str(),
                DT_SINGLELINE,
            ),
            (
                layout.body,
                &self.body_font,
                rgb(195, 207, 226),
                content.body.as_ref(),
                DT_WORDBREAK,
            ),
        ] {
            if intersects(tile, area) {
                draw_text(dc, font, color, text_value, area, format)?;
            }
        }
        if let Some(angle) = content.animation
            && intersects(tile, layout.spinner_dirty())
        {
            self.draw_arc(dc, layout.spinner, angle)?;
        }
        for (index, action) in content.actions.iter().enumerate() {
            let button = layout.button(index);
            if !intersects(tile, button) {
                continue;
            }
            fill(dc, button, &self.button);
            frame(
                dc,
                button,
                if content.focus == Some(index) {
                    &self.accent
                } else {
                    &self.outline
                },
            );
            let pad = scale(10, self.dpi);
            let text_rect = rect(
                button.left + pad,
                button.top,
                button.right - pad,
                button.bottom,
            );
            let label = match action {
                SplashAction::OpenEnvironmentWizard => "Environment setup",
                SplashAction::Retry => "Retry",
                SplashAction::ReturnToWindows => "Return to Windows",
                SplashAction::OpenLogs => "Open logs",
            };
            draw_text(
                dc,
                &self.body_font,
                rgb(240, 245, 252),
                label,
                text_rect,
                DT_SINGLELINE | DT_VCENTER,
            )?;
        }
        Ok(())
    }

    fn draw_arc(&self, dc: HDC, area: RECT, angle: f64) -> Result<(), NativeError> {
        let radius = f64::from(area.right - area.left) / 2.0;
        let point = |angle: f64| {
            (
                area.left + (radius * (1.0 + angle.cos())).round() as i32,
                area.top + (radius * (1.0 + angle.sin())).round() as i32,
            )
        };
        let (start_x, start_y) = point(angle);
        let (end_x, end_y) = point(angle + 4.5);
        let _pen = Selection::new(dc, &self.arc)?;
        // SAFETY: The pen is selected on this live back buffer DC and Arc
        // draws with value coordinates on the owning thread.
        unsafe {
            SetArcDirection(dc, AD_CLOCKWISE);
            let _ = GdiArc(
                dc,
                area.left,
                area.top,
                area.right,
                area.bottom,
                start_x,
                start_y,
                end_x,
                end_y,
            );
        }
        Ok(())
    }
}

struct Content<'a> {
    title: &'a str,
    heading: String,
    body: std::borrow::Cow<'a, str>,
    heading_color: COLORREF,
    animation: Option<f64>,
    actions: &'a [SplashAction],
    focus: Option<usize>,
}

impl<'a> Content<'a> {
    fn from_view(view: &'a SplashViewModel, focus: Option<usize>, angle: f64) -> Self {
        let (heading, body, heading_color, animation) = match &view.status {
            SplashStatus::Idle => (
                "Linux desktop".into(),
                "Waiting for the Linux session to start.".into(),
                rgb(240, 245, 252),
                None,
            ),
            SplashStatus::Progress(progress) => (
                match progress.phase.as_str() {
                    "checking_env" => "Checking the environment".into(),
                    "waiting_wslg" => "Waiting for WSLg".into(),
                    "starting_dbus" => "Starting the session bus".into(),
                    "launching_kwin" => "Launching KWin".into(),
                    "configuring_display" => "Configuring the display".into(),
                    "starting_plasma" => "Starting Plasma".into(),
                    "starting_clipboard" => "Starting clipboard sync".into(),
                    "waiting_plasma" => "Waiting for Plasma".into(),
                    "" => "Starting Linux".into(),
                    other => other.replace('_', " "),
                },
                progress.message.as_str().into(),
                rgb(129, 184, 255),
                Some(angle),
            ),
            SplashStatus::PreflightBlocked(details) => (
                "Environment setup required".into(),
                error_text(details).into(),
                rgb(255, 202, 122),
                None,
            ),
            SplashStatus::ErrorOverlay(details) | SplashStatus::Error(details) => (
                "The Linux session needs attention".into(),
                error_text(details).into(),
                rgb(255, 147, 156),
                None,
            ),
        };
        Self {
            title: &view.distro,
            heading,
            body,
            heading_color,
            animation,
            actions: view.visible_actions(),
            focus,
        }
    }
}

fn error_text(details: &SplashErrorDetails) -> String {
    let mut text = details.summary.clone();
    for check in &details.checks {
        let status = match check.status {
            CheckStatus::Ok => "Ready",
            CheckStatus::MissingRequired => "Required",
            CheckStatus::MissingOptional => "Optional",
            CheckStatus::Unavailable => "Unavailable",
        };
        text.push_str(&format!("\n{status} · {}", check.message));
        if let Some(remedy) = &check.remedy {
            text.push_str(&format!("\n{remedy}"));
        }
    }
    for detail in &details.details {
        text.push('\n');
        text.push_str(detail);
    }
    text
}

fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    COLORREF(u32::from(red) | (u32::from(green) << 8) | (u32::from(blue) << 16))
}

fn fill(dc: HDC, area: RECT, brush: &GdiObject) {
    // SAFETY: The initialized RECT and owned brush are live through this
    // owner's memory DC fill operation.
    unsafe { FillRect(dc, &area, HBRUSH(brush.0.0)) };
}

fn frame(dc: HDC, area: RECT, brush: &GdiObject) {
    // SAFETY: The RECT and brush remain valid through the memory DC operation.
    unsafe { FrameRect(dc, &area, HBRUSH(brush.0.0)) };
}

fn draw_text(
    dc: HDC,
    font: &GdiObject,
    color: COLORREF,
    text: &str,
    mut area: RECT,
    format: DRAW_TEXT_FORMAT,
) -> Result<(), NativeError> {
    if area.left >= area.right || area.top >= area.bottom || text.is_empty() {
        return Ok(());
    }
    let mut text: Vec<_> = text.encode_utf16().collect();
    let _font = Selection::new(dc, font)?;
    // SAFETY: The initialized text and RECT remain live on the owning STA.
    // The format does not include DT_MODIFYSTRING and the font is selected.
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            &mut text,
            &mut area,
            format | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message_pump::CoordinatorEvent;
    use wsldesk_core::rpc::decode_line;

    fn geometry() -> WindowGeometry {
        WindowGeometry {
            x: 0,
            y: 0,
            width: 960,
            height: 680,
        }
    }

    #[test]
    fn progress_timer_runs_only_when_splash_is_exposed() {
        let pump = MessagePump::new().unwrap();
        let mut splash = NativeSplash::new(&pump, geometry()).unwrap();
        let progress =
            decode_line(r#"{"window_token":"smoke","phase":"waiting_wslg","message":"Starting"}"#)
                .unwrap();
        splash
            .render(&SplashViewModel {
                distro: "Ubuntu".into(),
                status: SplashStatus::Progress(progress),
                actions: Vec::new(),
            })
            .unwrap();
        splash.set_exposure(true, false).unwrap();
        assert!(splash.state.animation_started.get().is_none());
        // Exercise the real HWND timer without showing a fullscreen test window.
        splash.state.visible.set(true);
        splash.set_exposure(true, false).unwrap();
        assert!(splash.state.animation_started.get().is_some());
        splash.set_exposure(true, true).unwrap();
        assert!(splash.state.animation_started.get().is_none());
        splash.set_exposure(true, false).unwrap();
        assert!(splash.state.animation_started.get().is_some());
        splash.set_exposure(false, false).unwrap();
        assert!(splash.state.animation_started.get().is_none());
    }

    #[test]
    fn error_overlay_draws_at_150_percent_and_queues_keyboard_actions() {
        let pump = MessagePump::new().unwrap();
        let mut splash = NativeSplash::new(&pump, geometry()).unwrap();
        let view = SplashViewModel {
            distro: "Ubuntu".into(),
            status: SplashStatus::ErrorOverlay(SplashErrorDetails {
                summary: "The session ended unexpectedly.".into(),
                details: Vec::new(),
                checks: Vec::new(),
            }),
            actions: vec![SplashAction::Retry, SplashAction::ReturnToWindows],
        };
        splash.render(&view).unwrap();
        assert_eq!(
            window_long(splash.hwnd, GWL_EXSTYLE).unwrap() & WS_EX_NOACTIVATE.0,
            0
        );
        assert!(handle_key(splash.hwnd, &splash.state, VK_TAB.0, false));
        assert!(handle_key(splash.hwnd, &splash.state, VK_RETURN.0, false));
        assert!(handle_key(splash.hwnd, &splash.state, VK_ESCAPE.0, false));
        assert_eq!(
            pump.next_event().unwrap(),
            Some(CoordinatorEvent::Wake(WakeKind::SplashAction))
        );
        assert_eq!(splash.drain_actions(), [SplashAction::ReturnToWindows]);
        let target = BackBuffer::new(960, 680).unwrap();
        let layout = Layout::new(960, 680, 144, view.actions.len());
        let mut cache = PaintCache::new(144).unwrap();
        cache
            .draw(
                target.dc.0,
                rect(0, 0, 960, 680),
                &layout,
                &view,
                Some(0),
                0.0,
            )
            .unwrap();
        assert_eq!(cache.buffer.as_ref().unwrap().height, MAX_BACK_BUFFER_ROWS);
        splash
            .render(&SplashViewModel {
                status: SplashStatus::Idle,
                ..view
            })
            .unwrap();
        assert_ne!(
            window_long(splash.hwnd, GWL_EXSTYLE).unwrap() & WS_EX_NOACTIVATE.0,
            0
        );
    }
}
