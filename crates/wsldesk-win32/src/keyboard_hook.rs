use std::cell::RefCell;
use std::mem::{size_of, take};
use std::rc::{Rc, Weak};

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED,
    LLKHF_INJECTED, LLKHF_UP, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
};
use windows::core::Error;
use wsldesk_core::rpc::SessionInput;

use crate::input::{
    CaptureContext, DeliveredKeys, HookDisposition, Key, KeyAction, KeyEdge, KeyEvent, KeyState,
    KeyboardArbiter,
};
use crate::native_window::NativeWindow;
use crate::{NativeError, win32_error};

const ARBITER_TAG: usize = 0x57534c44;
const TEST_TAG: usize = 0x57534c54;
const MODIFIERS: [Key; 8] = [
    Key::LEFT_CTRL,
    Key::RIGHT_CTRL,
    Key::LEFT_ALT,
    Key::RIGHT_ALT,
    Key::LEFT_SHIFT,
    Key::RIGHT_SHIFT,
    Key::LEFT_WIN,
    Key::RIGHT_WIN,
];

thread_local! {
    static HOOK_STATE: RefCell<Weak<RefCell<HookState>>> = const { RefCell::new(Weak::new()) };
}

#[derive(Debug)]
pub enum HookUpdate {
    Action(KeyAction),
    Intercepted {
        event: KeyEvent,
        synthetic_test: bool,
        injected: Vec<KeyEdge>,
    },
    Failed(NativeError),
}

struct HookState {
    target: Option<NativeWindow>,
    arbiter: KeyboardArbiter,
    observe: bool,
    updates: Vec<HookUpdate>,
    wake: Rc<dyn Fn()>,
}

impl HookState {
    fn set_foreground(&mut self, rail_foreground: bool) -> Vec<KeyAction> {
        if !rail_foreground {
            self.updates.retain(|update| {
                !matches!(
                    update,
                    HookUpdate::Action(
                        KeyAction::SwitchDesktop(_) | KeyAction::ActivateShortcut(_)
                    )
                )
            });
        }
        self.arbiter.set_context(CaptureContext {
            linux_desktop_active: true,
            rail_foreground,
        })
    }
}

/// Mount on the coordinator's STA while the Linux desktop is current.
/// The wake callback only posts a message to the owner pump.
pub struct KeyboardHook {
    handle: Option<HHOOK>,
    state: Rc<RefCell<HookState>>,
}

impl KeyboardHook {
    /// Calling this affirms that the Linux desktop is current. Set a target
    /// for RAIL takeover and uninstall on desktop loss on the same STA.
    pub fn install(
        target: Option<NativeWindow>,
        mut arbiter: KeyboardArbiter,
        wake: impl Fn() + 'static,
    ) -> Result<Self, NativeError> {
        let target = target.filter(|window| window.is_alive());
        // SAFETY: Win32 returns a borrowed handle to the current executable.
        // It outlives this hook and is used only on the installing STA.
        let module = unsafe { GetModuleHandleW(None) }
            .map_err(|error| win32_error("GetModuleHandleW", error))?;
        for key in MODIFIERS {
            if key_is_down(key) {
                arbiter.handle(KeyEvent {
                    key,
                    state: KeyState::Down,
                    injected_by_arbiter: false,
                });
            }
        }
        arbiter.set_context(CaptureContext {
            linux_desktop_active: true,
            rail_foreground: target.is_some_and(NativeWindow::is_foreground),
        });
        let state = Rc::new(RefCell::new(HookState {
            target,
            arbiter,
            observe: false,
            updates: Vec::new(),
            wake: Rc::new(wake),
        }));
        HOOK_STATE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.upgrade().is_some() {
                return Err(NativeError::HookAlreadyInstalled);
            }
            *slot = Rc::downgrade(&state);
            Ok(())
        })?;

        // SAFETY: The callback has the system HOOKPROC ABI and lives in this
        // executable. Win32 calls it on the installing STA with live hook arguments.
        let handle = unsafe {
            SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(low_level_keyboard),
                Some(HINSTANCE(module.0)),
                0,
            )
        };
        match handle {
            Ok(handle) => Ok(Self {
                handle: Some(handle),
                state,
            }),
            Err(error) => {
                HOOK_STATE.with(|slot| *slot.borrow_mut() = Weak::new());
                Err(win32_error("SetWindowsHookExW(WH_KEYBOARD_LL)", error))
            }
        }
    }

    /// Enable per-intercept observations for the bounded diagnostic helper.
    pub fn observe_intercepts(&self) {
        self.state.borrow_mut().observe = true;
    }

    pub fn is_installed(&self) -> bool {
        self.handle.is_some()
    }

    /// Retarget without losing the history of keys held across a focus change.
    pub fn set_target(
        &mut self,
        target: Option<NativeWindow>,
        input: SessionInput,
    ) -> Result<(), NativeError> {
        let releases = {
            let mut state = self.state.borrow_mut();
            state.set_foreground(false);
            state.target = None;
            state.arbiter.delivered.releases()
        };
        send_hook_edges(&self.state, &releases)?;
        let foreground = target.is_some_and(NativeWindow::is_foreground);
        let mut state = self.state.borrow_mut();
        state.target = target;
        state.arbiter.set_session_input(input);
        state.set_foreground(foreground);
        Ok(())
    }

    pub fn updates(&mut self) -> Vec<HookUpdate> {
        take(&mut self.state.borrow_mut().updates)
    }

    pub fn uninstall(&mut self) -> Result<(), NativeError> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        let delivered = {
            let mut state = self.state.borrow_mut();
            state.target = None;
            state.set_foreground(false);
            state.arbiter.set_context(CaptureContext::default());
            take(&mut state.arbiter.delivered)
        };
        HOOK_STATE.with(|slot| *slot.borrow_mut() = Weak::new());
        // SAFETY: This Win32 hook handle is consumed once by its owner STA.
        // No callback pointer or captured state is borrowed across the call.
        let unhooked = unsafe { UnhookWindowsHookEx(handle) }
            .map_err(|error| win32_error("UnhookWindowsHookEx", error));
        let mut injector = InputInjector {
            tag: ARBITER_TAG,
            delivered,
        };
        let released = injector.release_all();
        unhooked.and(released)
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        drop(self.uninstall());
    }
}

unsafe extern "system" fn low_level_keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: For HC_ACTION, Win32 provides a readable KBDLLHOOKSTRUCT
        // for the duration of this system-ABI call on the installing STA.
        let data = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if !(data.flags.contains(LLKHF_INJECTED) && data.dwExtraInfo == ARBITER_TAG)
            && let Ok(Some(state)) = HOOK_STATE.try_with(|slot| slot.borrow().upgrade())
            && intercept(&state, data)
        {
            return LRESULT(1);
        }
    }
    // SAFETY: The original arguments are still valid for the Win32 HOOKPROC
    // chain, which is called on the installing STA. Win32 ignores the handle.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn intercept(slot: &RefCell<HookState>, data: KBDLLHOOKSTRUCT) -> bool {
    let target = slot.borrow().target;
    let foreground = target.is_some_and(NativeWindow::is_foreground);
    let event = KeyEvent {
        key: normalize_modifier(data),
        state: if data.flags.contains(LLKHF_UP) {
            KeyState::Up
        } else {
            KeyState::Down
        },
        injected_by_arbiter: false,
    };
    let synthetic_test = data.flags.contains(LLKHF_INJECTED) && data.dwExtraInfo == TEST_TAG;
    let (mut releases, mut decision) = {
        let mut state = slot.borrow_mut();
        let releases = state.set_foreground(foreground);
        let decision = state
            .arbiter
            .handle_with_alt_context(event, data.flags.contains(LLKHF_ALTDOWN));
        (releases, decision)
    };

    // Recheck focus before sending mapped keys. Desktop escape and its key
    // cleanup remain valid throughout the Linux desktop.
    let current = foreground
        && (decision.actions.is_empty() || target.is_some_and(NativeWindow::is_foreground));
    {
        let mut state = slot.borrow_mut();
        if foreground && !current {
            releases = state.set_foreground(false);
        }
        state
            .arbiter
            .retain_current_actions(&mut decision.actions, current);
    }
    let edges: Vec<_> = decision
        .actions
        .iter()
        .chain(
            releases
                .iter()
                .filter(|edge| !decision.actions.contains(edge)),
        )
        .filter_map(|action| match *action {
            KeyAction::Inject { key, state } => Some((key, state)),
            _ => None,
        })
        .collect();

    let result = send_hook_edges(slot, &edges);
    let delivered = result.is_ok();
    let suppress = decision.disposition == HookDisposition::Suppress;
    let wake = {
        let mut state = slot.borrow_mut();
        if let Err(error) = result {
            state.target = None;
            state.set_foreground(false);
            state.updates.push(HookUpdate::Failed(error));
        }
        state.updates.extend(
            decision
                .actions
                .into_iter()
                .filter_map(|action| match action {
                    KeyAction::EmergencyEscape | KeyAction::ReturnToWindows => {
                        Some(HookUpdate::Action(action))
                    }
                    KeyAction::SwitchDesktop(_) | KeyAction::ActivateShortcut(_)
                        if current && delivered =>
                    {
                        Some(HookUpdate::Action(action))
                    }
                    _ => None,
                }),
        );
        if state.observe && suppress {
            state.updates.push(HookUpdate::Intercepted {
                event,
                synthetic_test,
                injected: if delivered { edges } else { Vec::new() },
            });
        }
        (!state.updates.is_empty()).then(|| Rc::clone(&state.wake))
    };
    if let Some(wake) = wake {
        wake();
    }
    suppress
}

fn send_hook_edges(slot: &RefCell<HookState>, edges: &[KeyEdge]) -> Result<(), NativeError> {
    if edges.is_empty() {
        return Ok(());
    }
    // SendInput can call this hook synchronously. Tagged events bypass it
    // before reaching TLS, and no RefCell borrow survives this call.
    let mut ledger = take(&mut slot.borrow_mut().arbiter.delivered);
    let result = send_edges(ARBITER_TAG, &mut ledger, edges);
    slot.borrow_mut().arbiter.delivered = ledger;
    result
}

fn normalize_modifier(data: KBDLLHOOKSTRUCT) -> Key {
    match data.vkCode {
        0x10 if data.scanCode == 0x36 => Key::RIGHT_SHIFT,
        0x10 => Key::LEFT_SHIFT,
        0x11 if data.flags.contains(LLKHF_EXTENDED) => Key::RIGHT_CTRL,
        0x11 => Key::LEFT_CTRL,
        0x12 if data.flags.contains(LLKHF_EXTENDED) => Key::RIGHT_ALT,
        0x12 => Key::LEFT_ALT,
        key => Key::from_virtual_key(key as u16),
    }
}

pub fn modifiers_down() -> bool {
    MODIFIERS.into_iter().any(key_is_down)
}

fn key_is_down(key: Key) -> bool {
    // SAFETY: Win32 takes a virtual key by value without pointers. The STA
    // calls it outside WH_KEYBOARD_LL, after async key state has been updated.
    unsafe { GetAsyncKeyState(i32::from(key.virtual_key())) < 0 }
}

pub struct InputInjector {
    tag: usize,
    delivered: DeliveredKeys,
}

impl InputInjector {
    pub fn arbiter() -> Self {
        Self {
            tag: ARBITER_TAG,
            delivered: DeliveredKeys::default(),
        }
    }

    pub fn synthetic_test() -> Self {
        Self {
            tag: TEST_TAG,
            delivered: DeliveredKeys::default(),
        }
    }

    pub fn send(&mut self, key: Key, state: KeyState) -> Result<(), NativeError> {
        self.send_batch(&[(key, state)])
    }

    pub fn send_batch(&mut self, edges: &[KeyEdge]) -> Result<(), NativeError> {
        send_edges(self.tag, &mut self.delivered, edges)
    }

    pub fn held_keys(&self) -> Vec<Key> {
        self.delivered.keys()
    }

    /// Bypass takeover during cleanup, including for a synthetic source.
    pub fn release_all(&mut self) -> Result<(), NativeError> {
        let releases = self.delivered.releases();
        let result = send_edges(ARBITER_TAG, &mut self.delivered, &releases);
        if result.is_err() {
            for edge in self.delivered.releases() {
                drop(send_edges(ARBITER_TAG, &mut self.delivered, &[edge]));
            }
        }
        result
    }
}

impl Drop for InputInjector {
    fn drop(&mut self) {
        drop(self.release_all());
    }
}

fn send_edges(
    tag: usize,
    delivered: &mut DeliveredKeys,
    edges: &[KeyEdge],
) -> Result<(), NativeError> {
    let mut first_error = None;
    delivered
        .send(edges, |batch| {
            let inputs: Vec<_> = batch
                .iter()
                .map(|&(key, state)| native_input(tag, key, state))
                .collect();
            // SAFETY: The initialized INPUT array has the Win32 ABI size and an
            // active keyboard union member. It remains live for this synchronous
            // call on the caller's input thread.
            let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize;
            if sent != inputs.len() && first_error.is_none() {
                first_error = Some(Error::from_thread());
            }
            sent
        })
        .map_err(|index| {
            let (key, state) = edges[index];
            NativeError::KeyboardInjection {
                key: key.virtual_key(),
                state,
                source: first_error.unwrap_or_else(Error::from_thread),
            }
        })
}

fn native_input(tag: usize, key: Key, state: KeyState) -> INPUT {
    let (scan, extended) = match key {
        Key::F14 => (0x65, false),
        Key::F19 => (0x6a, false),
        Key::F20 => (0x6b, false),
        Key::F24 => (0x76, false),
        _ => {
            // SAFETY: Win32 maps by-value inputs using the caller's keyboard
            // layout. No pointer or other thread's state is borrowed.
            let scan = unsafe { MapVirtualKeyW(u32::from(key.virtual_key()), MAPVK_VK_TO_VSC_EX) };
            let extended = matches!(
                key,
                Key::RIGHT_CTRL | Key::RIGHT_ALT | Key::LEFT_WIN | Key::RIGHT_WIN
            ) || matches!(key.virtual_key(), 0x21..=0x28 | 0x2d | 0x2e)
                || scan >> 8 == 0xe0;
            ((scan & 0xff) as u16, extended)
        }
    };
    let mut flags = KEYBD_EVENT_FLAGS::default();
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if state == KeyState::Up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(key.virtual_key()),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: tag,
            },
        },
    }
}
