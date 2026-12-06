use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_FAILED, WPARAM,
};
use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HCURSOR,
    KillTimer, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
    PostMessageW, PostThreadMessageW, QS_ALLINPUT, RegisterClassW, RegisterWindowMessageW,
    SetTimer, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_COPYDATA,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_NULL, WM_POWERBROADCAST, WM_QUIT, WM_TIMER, WNDCLASSW,
    WNDPROC, WS_OVERLAPPED,
};
use windows::core::{BOOL, Error, PCWSTR, w};
use wsldesk_vdesk::WindowHandle;

use crate::{NativeError, win32_error};

pub const COORDINATOR_CLASS: PCWSTR = w!("WSLDesktopSpace.Coordinator");
pub const COPYDATA_MAGIC: u64 = 0x5753_4C44_434D_4431;
pub const COPYDATA_MAX_BYTES: usize = 4096;

pub const WM_APP_WORKER_EVENT: u32 = WM_APP + 1;
pub const WM_APP_VDESK_NOTIFY: u32 = WM_APP + 2;
pub const WM_APP_WINEVENT: u32 = WM_APP + 3;
pub const WM_APP_HOOK_ACTION: u32 = WM_APP + 4;
pub const WM_APP_TRAY_CALLBACK: u32 = WM_APP + 5;
pub const WM_APP_SPLASH_ACTION: u32 = WM_APP + 6;
const WM_APP_CLIPBOARD_UPDATE: u32 = WM_APP + 7;

const MAX_PENDING_EVENTS: usize = 128;
static CANCELLED: AtomicBool = AtomicBool::new(false);
static CONSOLE_THREAD: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static WINDOWS: RefCell<HashMap<WindowHandle, Rc<CoordinatorState>>> = RefCell::default();
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum WakeKind {
    WorkerEvent = WM_APP_WORKER_EVENT,
    VDeskNotify = WM_APP_VDESK_NOTIFY,
    WinEvent = WM_APP_WINEVENT,
    HookAction = WM_APP_HOOK_ACTION,
    TrayCallback = WM_APP_TRAY_CALLBACK,
    SplashAction = WM_APP_SPLASH_ACTION,
    ClipboardUpdate = WM_APP_CLIPBOARD_UPDATE,
}

impl WakeKind {
    fn from_message(message: u32) -> Option<Self> {
        Some(match message {
            WM_APP_WORKER_EVENT => Self::WorkerEvent,
            WM_APP_VDESK_NOTIFY => Self::VDeskNotify,
            WM_APP_WINEVENT => Self::WinEvent,
            WM_APP_HOOK_ACTION => Self::HookAction,
            WM_APP_TRAY_CALLBACK => Self::TrayCallback,
            WM_APP_SPLASH_ACTION => Self::SplashAction,
            WM_CLIPBOARDUPDATE | WM_APP_CLIPBOARD_UPDATE => Self::ClipboardUpdate,
            _ => return None,
        })
    }

    fn bit(self) -> u32 {
        1 << (self as u32 - WM_APP - 1)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TimerId {
    GeometryDebounce,
    CaptureRescan,
    RecoveryRetry,
    ExplorerReconnect,
    TrayRetry,
    DisplayDebounce,
    ExclusivitySweep,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerMode {
    Once,
    Periodic,
}

#[derive(Debug, Eq, PartialEq)]
pub enum CoordinatorEvent {
    Wake(WakeKind),
    VDeskNotify { shell_gen: u64 },
    TrayCallback { wparam: usize, lparam: isize },
    TaskbarCreated,
    PowerBroadcast(u32),
    DisplayChanged,
    CopyData(Vec<u8>),
    Timer(TimerId),
}

#[derive(Debug, Eq, PartialEq)]
enum PendingEvent {
    Ready(CoordinatorEvent),
    Timer(usize),
}

struct WakeState {
    hwnd: Mutex<Option<WindowHandle>>,
    pending: AtomicU32,
    shell_gen: AtomicU64,
}

/// A worker may clone this and post plain data wakeups to the owning STA.
#[derive(Clone)]
pub struct WakeSender(Arc<WakeState>);

impl WakeSender {
    pub fn post(&self, kind: WakeKind) -> Result<(), NativeError> {
        let target = self
            .0
            .hwnd
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let hwnd = (*target).ok_or(NativeError::CoordinatorClosed)?;
        if self.0.pending.fetch_or(kind.bit(), Ordering::AcqRel) & kind.bit() != 0 {
            return Ok(());
        }
        // SAFETY: Ownership cannot be revoked while target is locked. This
        // asynchronous message carries no caller pointers or borrowed data.
        let result = unsafe { PostMessageW(Some(hwnd.into()), kind as u32, WPARAM(0), LPARAM(0)) };
        if let Err(error) = result {
            self.clear(kind);
            return Err(win32_error("PostMessageW (coordinator wake)", error));
        }
        Ok(())
    }

    pub fn post_vdesk(&self, shell_gen: u64) -> Result<(), NativeError> {
        self.0.shell_gen.fetch_max(shell_gen, Ordering::Release);
        self.post(WakeKind::VDeskNotify)
    }

    pub(crate) fn post_display_change(&self) -> Result<(), NativeError> {
        let target = self
            .0
            .hwnd
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let hwnd = (*target).ok_or(NativeError::CoordinatorClosed)?;
        // SAFETY: The lock keeps this top-level window live for the
        // pointer-free, asynchronous display refresh request.
        unsafe { PostMessageW(Some(hwnd.into()), WM_DISPLAYCHANGE, WPARAM(0), LPARAM(0)) }
            .map_err(|error| win32_error("PostMessageW (splash DPI changed)", error))
    }

    fn clear(&self, kind: WakeKind) {
        self.0.pending.fetch_and(!kind.bit(), Ordering::AcqRel);
    }

    pub(crate) fn live_handle(&self) -> Result<WindowHandle, NativeError> {
        self.0
            .hwnd
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .ok_or(NativeError::CoordinatorClosed)
    }
}

#[derive(Clone, Copy)]
struct Timer {
    native_id: usize,
    mode: TimerMode,
}

struct CoordinatorState {
    taskbar_created: u32,
    events: RefCell<VecDeque<PendingEvent>>,
    wake: WakeSender,
    timers: RefCell<HashMap<TimerId, Timer>>,
    next_timer: Cell<usize>,
}

impl CoordinatorState {
    fn push(&self, hwnd: HWND, event: PendingEvent, coalesce: bool) -> bool {
        let mut events = self.events.borrow_mut();
        let duplicate = match event {
            PendingEvent::Ready(CoordinatorEvent::PowerBroadcast(_)) => {
                events.back() == Some(&event)
            }
            _ => events.contains(&event),
        };
        if coalesce && duplicate {
            return true;
        }
        if events.len() >= MAX_PENDING_EVENTS
            && matches!(
                event,
                PendingEvent::Ready(
                    CoordinatorEvent::CopyData(_) | CoordinatorEvent::TrayCallback { .. }
                )
            )
        {
            return false;
        }
        let was_empty = events.is_empty();
        events.push_back(event);
        drop(events);
        if was_empty {
            // SAFETY: The coordinator HWND is live on its own thread. A
            // pointer-free posted message also wakes GetMessage after sent
            // messages (such as WM_COPYDATA) have returned from this callback.
            drop(unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) });
        }
        true
    }
}

pub struct MessagePump {
    hwnd: HWND,
    state: Rc<CoordinatorState>,
    console: bool,
}

impl MessagePump {
    /// Create the coordinator on the STA. The top-level window stays hidden.
    pub fn new() -> Result<Self, NativeError> {
        // SAFETY: The registered name is a static NUL-terminated string.
        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        if taskbar_created == 0 {
            return Err(win32_error(
                "RegisterWindowMessageW (TaskbarCreated)",
                Error::from_thread(),
            ));
        }
        let instance = register_window_class(
            COORDINATOR_CLASS,
            Some(coordinator_proc),
            HCURSOR::default(),
        )?;
        // SAFETY: The class has the correct WNDPROC ABI and the executable
        // module stays loaded. No parent, menu or creation pointer is supplied.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                COORDINATOR_CLASS,
                w!("WSL Desktop Space"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|error| win32_error("CreateWindowExW (coordinator)", error))?;
        let state = Rc::new(CoordinatorState {
            taskbar_created,
            events: RefCell::default(),
            wake: WakeSender(Arc::new(WakeState {
                hwnd: Mutex::new(Some(hwnd.into())),
                pending: AtomicU32::new(0),
                shell_gen: AtomicU64::new(0),
            })),
            timers: RefCell::default(),
            next_timer: Cell::new(0),
        });
        WINDOWS.with(|windows| windows.borrow_mut().insert(hwnd.into(), state.clone()));
        Ok(Self {
            hwnd,
            state,
            console: false,
        })
    }

    /// Diagnostic entry point with Ctrl+C/Ctrl+Break cancellation.
    pub fn install() -> Result<Self, NativeError> {
        let mut pump = Self::new()?;
        // SAFETY: Only the current thread's ID is read, after creating its queue.
        let thread = unsafe { GetCurrentThreadId() };
        CONSOLE_THREAD
            .compare_exchange(0, thread, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| NativeError::ConsolePumpAlreadyInstalled)?;
        CANCELLED.store(false, Ordering::Relaxed);
        // SAFETY: This static console callback has the Win32 handler ABI and
        // accesses only atomics and a thread message queue. Drop unregisters it.
        if let Err(error) = unsafe { SetConsoleCtrlHandler(Some(console_control), true) } {
            CONSOLE_THREAD.store(0, Ordering::Release);
            return Err(win32_error("SetConsoleCtrlHandler", error));
        }
        pump.console = true;
        Ok(pump)
    }

    pub fn hwnd(&self) -> WindowHandle {
        self.hwnd.into()
    }

    pub fn wake_sender(&self) -> WakeSender {
        self.state.wake.clone()
    }

    pub fn taskbar_created_message(&self) -> u32 {
        self.state.taskbar_created
    }

    pub fn cancelled(&self) -> bool {
        self.console && CANCELLED.load(Ordering::Relaxed)
    }

    pub fn set_timer(
        &self,
        id: TimerId,
        interval: Duration,
        mode: TimerMode,
    ) -> Result<(), NativeError> {
        self.kill_timer(id)?;
        let native_id = self.state.next_timer.get().wrapping_add(1).max(1);
        self.state.next_timer.set(native_id);
        // Round up fractional milliseconds so a debounce timer cannot fire
        // before its monotonic deadline because of conversion.
        let millis = interval
            .as_nanos()
            .div_ceil(1_000_000)
            .clamp(1, i32::MAX as u128) as u32;
        // SAFETY: The timer belongs to the live owner-thread HWND. With no
        // callback, Win32 only sends a numeric ID in a WM_TIMER message.
        if unsafe { SetTimer(Some(self.hwnd), native_id, millis, None) } == 0 {
            return Err(win32_error("SetTimer", Error::from_thread()));
        }
        self.state
            .timers
            .borrow_mut()
            .insert(id, Timer { native_id, mode });
        Ok(())
    }

    pub fn kill_timer(&self, id: TimerId) -> Result<(), NativeError> {
        let timer = self.state.timers.borrow().get(&id).copied();
        if let Some(timer) = timer {
            // SAFETY: This is a live timer ID registered for this HWND on the
            // owning STA. Stale queued WM_TIMER messages have distinct IDs.
            unsafe { KillTimer(Some(self.hwnd), timer.native_id) }
                .map_err(|error| win32_error("KillTimer", error))?;
            self.state.timers.borrow_mut().remove(&id);
        }
        Ok(())
    }

    /// Wait for the next coordinator event. WndProcs can queue work during a
    /// nested COM or menu loop, but effects only run after this method returns.
    pub fn next_event(&self) -> Result<Option<CoordinatorEvent>, NativeError> {
        loop {
            if self.cancelled() {
                return Ok(None);
            }
            if let Some(event) = self.queued_event()? {
                return Ok(Some(event));
            }
            let mut msg = MSG::default();
            // SAFETY: The stack MSG is writable and GetMessage reads the
            // current STA's queue, including the splash and thread messages.
            match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
                -1 => return Err(win32_error("GetMessageW", Error::from_thread())),
                0 => return Ok(None),
                _ => dispatch(&msg),
            }
        }
    }

    fn queued_event(&self) -> Result<Option<CoordinatorEvent>, NativeError> {
        loop {
            let pending = self.state.events.borrow_mut().pop_front();
            match pending {
                Some(PendingEvent::Ready(CoordinatorEvent::Wake(kind))) => {
                    self.state.wake.clear(kind);
                    return Ok(Some(if kind == WakeKind::VDeskNotify {
                        CoordinatorEvent::VDeskNotify {
                            shell_gen: self.state.wake.0.shell_gen.load(Ordering::Acquire),
                        }
                    } else {
                        CoordinatorEvent::Wake(kind)
                    }));
                }
                Some(PendingEvent::Ready(event)) => return Ok(Some(event)),
                Some(PendingEvent::Timer(native_id)) => {
                    let timer = self.state.timers.borrow().iter().find_map(|(name, timer)| {
                        (timer.native_id == native_id).then_some((*name, timer.mode))
                    });
                    if let Some((name, mode)) = timer {
                        if mode == TimerMode::Once {
                            self.kill_timer(name)?;
                        }
                        return Ok(Some(CoordinatorEvent::Timer(name)));
                    }
                }
                None => return Ok(None),
            }
        }
    }

    pub fn pump_once(&self, max_wait: Duration) -> Result<bool, NativeError> {
        self.step(max_wait)
    }

    /// Wait and dispatch a bounded batch for the diagnostic helper. False means WM_QUIT.
    pub fn step(&self, max_wait: Duration) -> Result<bool, NativeError> {
        let millis = max_wait.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: There is no handle array. This waits on the calling
        // thread's message queue up to the given finite timeout.
        let wait =
            unsafe { MsgWaitForMultipleObjectsEx(None, millis, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
        if wait == WAIT_FAILED {
            return Err(win32_error(
                "MsgWaitForMultipleObjectsEx",
                Error::from_thread(),
            ));
        }
        for _ in 0..32 {
            let mut msg = MSG::default();
            // SAFETY: PeekMessage writes one MSG to this STA's live stack slot.
            if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                break;
            }
            if msg.message == WM_QUIT {
                return Ok(false);
            }
            dispatch(&msg);
        }
        Ok(true)
    }
}

impl Drop for MessagePump {
    fn drop(&mut self) {
        if self.console {
            // SAFETY: This guard registered the static callback. It has no
            // references to guard data after removal.
            drop(unsafe { SetConsoleCtrlHandler(Some(console_control), false) });
            CONSOLE_THREAD.store(0, Ordering::Release);
        }
        self.state
            .wake
            .0
            .hwnd
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        WINDOWS.with(|windows| windows.borrow_mut().remove(&self.hwnd.into()));
        // SAFETY: The pump exclusively owns this HWND on its creator thread.
        // Win32 also destroys timers associated with the window.
        drop(unsafe { DestroyWindow(self.hwnd) });
    }
}

fn dispatch(msg: &MSG) {
    // SAFETY: Win32 initialized this MSG on the current STA. The reference
    // stays live through translation and synchronous dispatch.
    unsafe {
        let _ = TranslateMessage(msg);
        DispatchMessageW(msg);
    }
}

pub(crate) fn register_window_class(
    name: PCWSTR,
    proc: WNDPROC,
    cursor: HCURSOR,
) -> Result<HINSTANCE, NativeError> {
    // SAFETY: Retrieves the current process's live executable module handle.
    let module = unsafe { GetModuleHandleW(None) }
        .map_err(|error| win32_error("GetModuleHandleW", error))?;
    let class = WNDCLASSW {
        hInstance: module.into(),
        lpfnWndProc: proc,
        hCursor: cursor,
        lpszClassName: name,
        ..Default::default()
    };
    // SAFETY: The class and its NUL-terminated name live through the Win32
    // call. Callers supply static names and window-procedure ABI functions.
    if unsafe { RegisterClassW(&class) } == 0 {
        let error = Error::from_thread();
        if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
            return Err(win32_error("RegisterClassW", error));
        }
    }
    Ok(class.hInstance)
}

unsafe extern "system" fn coordinator_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state = WINDOWS.with(|windows| windows.borrow().get(&hwnd.into()).cloned());
    if let Some(state) = state {
        let ready = |event, coalesce| {
            state.push(hwnd, PendingEvent::Ready(event), coalesce);
            LRESULT(0)
        };
        if message == state.taskbar_created {
            return ready(CoordinatorEvent::TaskbarCreated, true);
        }
        match message {
            WM_CLOSE => return LRESULT(0),
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                return ready(CoordinatorEvent::DisplayChanged, true);
            }
            WM_POWERBROADCAST => {
                ready(CoordinatorEvent::PowerBroadcast(wparam.0 as u32), true);
                return LRESULT(1);
            }
            WM_COPYDATA if lparam.0 != 0 => {
                // SAFETY: For WM_COPYDATA Win32 supplies a marshalled
                // COPYDATASTRUCT and keeps the sender's bytes valid until the
                // current WNDPROC returns. We copy the bounded payload now.
                let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
                if data.dwData as u64 == COPYDATA_MAGIC
                    && (1..=COPYDATA_MAX_BYTES).contains(&(data.cbData as usize))
                    && !data.lpData.is_null()
                {
                    // SAFETY: The checked byte count and pointer belong to
                    // this synchronous WM_COPYDATA callback.
                    let payload = unsafe {
                        std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize)
                    };
                    let accepted = state.push(
                        hwnd,
                        PendingEvent::Ready(CoordinatorEvent::CopyData(payload.to_vec())),
                        false,
                    );
                    return LRESULT(isize::from(accepted));
                }
                return LRESULT(0);
            }
            WM_TIMER => {
                if state
                    .timers
                    .borrow()
                    .values()
                    .any(|timer| timer.native_id == wparam.0)
                {
                    state.push(hwnd, PendingEvent::Timer(wparam.0), true);
                }
                return LRESULT(0);
            }
            WM_APP_TRAY_CALLBACK if lparam.0 != 0 => {
                return ready(
                    CoordinatorEvent::TrayCallback {
                        wparam: wparam.0,
                        lparam: lparam.0,
                    },
                    true,
                );
            }
            _ => {}
        }
        if let Some(kind) = WakeKind::from_message(message) {
            return ready(CoordinatorEvent::Wake(kind), true);
        }
    }
    // SAFETY: These parameters are unchanged from the system's WNDPROC call.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn console_control(event: u32) -> BOOL {
    if !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        return BOOL(0);
    }
    CANCELLED.store(true, Ordering::Relaxed);
    let thread = CONSOLE_THREAD.load(Ordering::Acquire);
    if thread != 0 {
        // SAFETY: The installed pump owns a message queue on this thread ID.
        // The wakeup carries only a numeric message and no pointers.
        drop(unsafe { PostThreadMessageW(thread, WM_NULL, WPARAM(0), LPARAM(0)) });
    }
    BOOL(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{GetParent, IsWindowVisible, SendMessageW};

    #[test]
    fn coordinator_is_hidden_and_coalesces_tagged_wakeups() {
        let pump = MessagePump::new().unwrap();
        let hwnd = pump.hwnd().into();
        // SAFETY: Inspects the live HWND owned by this test's message pump.
        unsafe {
            assert!(!IsWindowVisible(hwnd).as_bool());
            assert!(GetParent(hwnd).is_err());
        }
        let wake = pump.wake_sender();
        let sender = wake.clone();
        std::thread::spawn(move || {
            sender.post(WakeKind::WorkerEvent).unwrap();
            sender.post(WakeKind::WorkerEvent).unwrap();
            sender.post_vdesk(2).unwrap();
            sender.post_vdesk(1).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(
            pump.next_event().unwrap(),
            Some(CoordinatorEvent::Wake(WakeKind::WorkerEvent))
        );
        assert_eq!(
            pump.next_event().unwrap(),
            Some(CoordinatorEvent::VDeskNotify { shell_gen: 2 })
        );
        drop(pump);
        assert!(matches!(
            wake.post(WakeKind::WorkerEvent),
            Err(NativeError::CoordinatorClosed)
        ));
    }

    #[test]
    fn coordinator_copies_ipc_data_and_delivers_one_shot_timer() {
        let pump = MessagePump::new().unwrap();
        let mut command = *b"--start";
        let data = COPYDATASTRUCT {
            dwData: COPYDATA_MAGIC as usize,
            cbData: command.len() as u32,
            lpData: command.as_mut_ptr().cast(),
        };
        // SAFETY: The stack record and its payload live through this
        // synchronous same-thread message to the live coordinator.
        let accepted = unsafe {
            SendMessageW(
                pump.hwnd().into(),
                WM_COPYDATA,
                None,
                Some(LPARAM(&raw const data as isize)),
            )
        };
        assert_eq!(accepted, LRESULT(1));
        assert_eq!(
            pump.next_event().unwrap(),
            Some(CoordinatorEvent::CopyData(command.to_vec()))
        );
        pump.set_timer(
            TimerId::GeometryDebounce,
            Duration::from_millis(1),
            TimerMode::Once,
        )
        .unwrap();
        assert_eq!(
            pump.next_event().unwrap(),
            Some(CoordinatorEvent::Timer(TimerId::GeometryDebounce))
        );
        assert!(pump.state.timers.borrow().is_empty());
    }
}
