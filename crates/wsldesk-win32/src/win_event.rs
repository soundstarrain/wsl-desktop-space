use std::cell::RefCell;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::mem::take;
use std::rc::Rc;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    OBJID_WINDOW, WINEVENT_OUTOFCONTEXT,
};
use windows::core::Error;
use wsldesk_vdesk::WindowHandle;

use crate::message_pump::{WakeKind, WakeSender};
use crate::{NativeError, win32_error};

const HOOK_RANGES: [(u32, u32); 5] = [
    (EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW), // includes EVENT_OBJECT_DESTROY
    (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
    (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
    (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
    (EVENT_OBJECT_UNCLOAKED, EVENT_OBJECT_UNCLOAKED),
];
const MAX_PENDING_EVENTS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum WinEventKind {
    Created,
    Destroyed,
    Shown,
    Foreground,
    LocationChanged,
    NameChanged,
    Uncloaked,
}

impl WinEventKind {
    const ALL: [Self; 7] = [
        Self::Created,
        Self::Destroyed,
        Self::Shown,
        Self::Foreground,
        Self::LocationChanged,
        Self::NameChanged,
        Self::Uncloaked,
    ];

    fn from_native(event: u32) -> Option<Self> {
        Some(match event {
            EVENT_OBJECT_CREATE => Self::Created,
            EVENT_OBJECT_DESTROY => Self::Destroyed,
            EVENT_OBJECT_SHOW => Self::Shown,
            EVENT_SYSTEM_FOREGROUND => Self::Foreground,
            EVENT_OBJECT_LOCATIONCHANGE => Self::LocationChanged,
            EVENT_OBJECT_NAMECHANGE => Self::NameChanged,
            EVENT_OBJECT_UNCLOAKED => Self::Uncloaked,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WinEvent {
    pub kind: WinEventKind,
    pub hwnd: WindowHandle,
    pub event_time_ms: u32,
}

#[derive(Debug, Default)]
pub struct WinEventBatch {
    pub events: Vec<WinEvent>,
    /// Rescan and revalidate hosted windows and clear bounce caches when set.
    pub overflowed: bool,
}

#[derive(Default)]
struct EventQueue {
    batch: WinEventBatch,
    pending: HashSet<(WindowHandle, WinEventKind)>,
    foreground: Option<WinEvent>,
}

impl EventQueue {
    fn push(&mut self, event: WinEvent) {
        if event.kind == WinEventKind::Foreground {
            self.foreground = Some(event);
            return;
        }
        let key = (event.hwnd, event.kind);
        if self.pending.contains(&key) {
            return;
        }
        if self.batch.events.len() == MAX_PENDING_EVENTS - 1 {
            self.batch.overflowed = true;
            self.batch.events.clear();
            self.pending.clear();
        }
        if event.kind == WinEventKind::Destroyed {
            for kind in WinEventKind::ALL {
                self.pending.remove(&(event.hwnd, kind));
            }
            if self
                .foreground
                .is_some_and(|foreground| foreground.hwnd == event.hwnd)
            {
                self.foreground = None;
            }
        } else {
            self.pending.remove(&(event.hwnd, WinEventKind::Destroyed));
        }
        self.pending.insert(key);
        self.batch.events.push(event);
    }

    fn drain(&mut self) -> WinEventBatch {
        let mut batch = take(&mut self.batch);
        self.pending.clear();
        // Cancel observations of a previous lifetime before publishing a
        // destruction. Keep events after the latest destroy for reused HWNDs.
        let mut destroyed = HashSet::new();
        batch.events.reverse();
        batch.events.retain(|event| {
            if event.kind == WinEventKind::Destroyed {
                destroyed.insert(event.hwnd)
            } else {
                !destroyed.contains(&event.hwnd)
            }
        });
        batch.events.reverse();
        batch.events.extend(self.foreground.take());
        batch
    }
}

struct HookState {
    wake: WakeSender,
    queue: EventQueue,
    hosted: Option<WindowHandle>,
    capture_active: bool,
}

impl HookState {
    fn accepts(&self, kind: WinEventKind, hwnd: WindowHandle) -> bool {
        match kind {
            WinEventKind::LocationChanged => self.hosted == Some(hwnd),
            WinEventKind::NameChanged => self.capture_active,
            _ => true,
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

/// Registers the five WinEvent slots on the same thread as the message pump.
pub struct WinEventHooks {
    hooks: Vec<HWINEVENTHOOK>,
    _thread: PhantomData<Rc<()>>,
}

impl WinEventHooks {
    pub fn install(wake: WakeSender) -> Result<Self, NativeError> {
        STATE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_some() {
                return Err(NativeError::WinEventHooksAlreadyInstalled);
            }
            *slot = Some(HookState {
                wake,
                queue: EventQueue::default(),
                hosted: None,
                capture_active: false,
            });
            Ok(())
        })?;
        let mut guard = Self {
            hooks: Vec::with_capacity(HOOK_RANGES.len()),
            _thread: PhantomData,
        };
        for (first, last) in HOOK_RANGES {
            // SAFETY: The static WINEVENTPROC uses the documented ABI and
            // OUTOFCONTEXT delivery calls it on the registering message thread.
            let hook = unsafe {
                SetWinEventHook(
                    first,
                    last,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook.is_invalid() {
                return Err(win32_error("SetWinEventHook", Error::from_thread()));
            }
            guard.hooks.push(hook);
        }
        Ok(guard)
    }

    pub fn set_capture_active(&self, active: bool) {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.capture_active = active;
            }
        });
    }

    pub fn set_hosted_rail(&self, hwnd: Option<WindowHandle>) {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.hosted = hwnd;
            }
        });
    }

    pub fn drain(&self) -> WinEventBatch {
        STATE.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .map_or_else(WinEventBatch::default, |state| state.queue.drain())
        })
    }
}

impl Drop for WinEventHooks {
    fn drop(&mut self) {
        let retired = STATE.with(|slot| slot.borrow_mut().take());
        for hook in self.hooks.drain(..).rev() {
            // SAFETY: Each registration belongs to this guard and this STA.
            // The callback sees empty thread-local state during removal.
            let _ = unsafe { UnhookWinEvent(hook) };
        }
        drop(retired);
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object_id: i32,
    child_id: i32,
    _thread_id: u32,
    event_time_ms: u32,
) {
    if hwnd.is_invalid() || object_id != OBJID_WINDOW.0 || child_id != CHILDID_SELF as i32 {
        return;
    }
    let Some(kind) = WinEventKind::from_native(event) else {
        return;
    };
    let hwnd = hwnd.into();
    let wake = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let state = slot.as_mut()?;
        if !state.accepts(kind, hwnd) {
            return None;
        }
        state.queue.push(WinEvent {
            kind,
            hwnd,
            event_time_ms,
        });
        Some(state.wake.clone())
    });
    if let Some(wake) = wake {
        drop(wake.post(WakeKind::WinEvent));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win_event(kind: WinEventKind, hwnd: isize, time: u32) -> WinEvent {
        WinEvent {
            kind,
            hwnd: WindowHandle(hwnd),
            event_time_ms: time,
        }
    }

    #[test]
    fn lifecycle_coalescing_keeps_the_latest_destroy_before_reuse() {
        let mut queue = EventQueue::default();
        let old = win_event(WinEventKind::Shown, 1, 1);
        let destroy = win_event(WinEventKind::Destroyed, 1, 2);
        let reused = win_event(WinEventKind::Shown, 1, 3);
        let latest_foreground = win_event(WinEventKind::Foreground, 1, 5);
        for event in [
            old,
            old,
            destroy,
            reused,
            win_event(WinEventKind::Foreground, 2, 4),
            latest_foreground,
        ] {
            queue.push(event);
        }
        assert_eq!(queue.drain().events, [destroy, reused, latest_foreground]);
        assert!(queue.drain().events.is_empty());
    }

    #[test]
    fn overflow_remains_bounded_and_requests_rescan() {
        let mut queue = EventQueue::default();
        for handle in 1..=MAX_PENDING_EVENTS as isize {
            queue.push(win_event(WinEventKind::Shown, handle, 0));
        }
        let batch = queue.drain();
        assert!(batch.overflowed);
        assert!(batch.events.len() < MAX_PENDING_EVENTS);
    }
}
