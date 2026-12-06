use std::time::{Duration, Instant};

use wsldesk_core::config::InputConfig;
use wsldesk_vdesk::{BuildAdapter, DesktopId, VirtualDesktopBackend};
use wsldesk_win32::input::{Key, KeyAction, KeyEdge, KeyRemapTable, KeyState, KeyboardArbiter};
use wsldesk_win32::keyboard_hook::{HookUpdate, InputInjector, KeyboardHook, modifiers_down};
use wsldesk_win32::message_pump::MessagePump;
use wsldesk_win32::native_window::NativeWindow;

use super::{DiagResult, PUMP_INTERVAL, combine};

pub(super) fn run(
    adapter: &BuildAdapter,
    pump: &MessagePump,
    window: NativeWindow,
    timeout: Duration,
    synthetic_test: bool,
    alt_tab_key: &str,
    fallback_desktop: Option<&str>,
) -> DiagResult {
    let current = adapter.current_desktop()?;
    let target_desktop = adapter.get_window_desktop(window.handle)?;
    let fallback = fallback_desktop
        .map(|guid| guid.parse().map(DesktopId))
        .transpose()?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("--timeout-secs is too large")?;
    let remap = KeyRemapTable {
        alt_tab_target: if alt_tab_key == "f14" {
            Key::F14
        } else {
            Key::F19
        },
        ..Default::default()
    };
    let mut run = HookRun {
        adapter,
        window,
        target_desktop,
        fallback,
        previous: (Some(current) != target_desktop).then_some(current),
        remap,
        synthetic_edges: Vec::new(),
    };
    let mut test = synthetic_test.then(SyntheticTest::new);
    let mut hook = None;
    println!(
        "keyboard-hook HWND={:#x} timeout={}s Alt+Tab={alt_tab_key} delay_super_down={}",
        window.handle.0,
        timeout.as_secs(),
        remap.delay_super_down
    );
    let operation = run.drive(pump, deadline, &mut hook, test.as_mut());
    let uninstall = hook.as_mut().map_or(Ok(()), |hook| {
        let installed = hook.is_installed();
        let result = hook.uninstall().map_err(Into::into);
        if installed && result.is_ok() {
            println!("WH_KEYBOARD_LL uninstalled");
        }
        result
    });
    let test_cleanup = test
        .as_mut()
        .map_or(Ok(()), |test| test.input.release_all().map_err(Into::into));
    let result = operation.and_then(|reason| {
        println!("keyboard-hook exit={reason}");
        if reason == "emergency" {
            run.switch_back()?;
        }
        if synthetic_test && (reason != "emergency" || run.synthetic_edges != expected_edges(remap))
        {
            return Err(format!(
                "synthetic test expected {:?} and emergency exit, observed {:?}",
                expected_edges(remap),
                run.synthetic_edges,
            )
            .into());
        }
        Ok(())
    });
    combine([result, uninstall, test_cleanup])?;
    println!("keyboard-hook PASS");
    Ok(())
}

struct HookRun<'a> {
    adapter: &'a BuildAdapter,
    window: NativeWindow,
    target_desktop: Option<DesktopId>,
    fallback: Option<DesktopId>,
    previous: Option<DesktopId>,
    remap: KeyRemapTable,
    synthetic_edges: Vec<KeyEdge>,
}

impl HookRun<'_> {
    fn drive(
        &mut self,
        pump: &MessagePump,
        deadline: Instant,
        hook: &mut Option<KeyboardHook>,
        mut test: Option<&mut SyntheticTest>,
    ) -> DiagResult<&'static str> {
        loop {
            if let Some(active_hook) = hook.as_mut() {
                let was_installed = active_hook.is_installed();
                if !self.window.is_foreground() {
                    active_hook.uninstall()?;
                }
                let outcome = self.apply(active_hook);
                if was_installed && !active_hook.is_installed() {
                    println!("WH_KEYBOARD_LL uninstalled");
                }
                if outcome? {
                    return Ok("emergency");
                }
                if !active_hook.is_installed() {
                    if test.as_ref().is_some_and(|test| test.next != 0) {
                        return Err("the target lost capture during synthetic input".into());
                    }
                    *hook = None;
                }
            }
            if pump.cancelled() {
                return Ok("console cancel");
            }
            if !self.window.is_alive() {
                return Ok("target closed");
            }
            if Instant::now() >= deadline {
                return Ok("timeout");
            }
            if hook.is_none() && self.window.is_foreground() {
                let current = self.adapter.current_desktop()?;
                if self.target_desktop.is_none_or(|target| target == current) {
                    let arbiter = KeyboardArbiter::with_remap(InputConfig::default(), self.remap);
                    let active_hook = KeyboardHook::install(Some(self.window), arbiter, || {})?;
                    if active_hook.is_installed() {
                        active_hook.observe_intercepts();
                        *hook = Some(active_hook);
                        println!("WH_KEYBOARD_LL installed; emergency Ctrl+Alt+Shift+Esc");
                    }
                } else {
                    self.previous = Some(current);
                }
            }
            if hook.is_some()
                && let Some(test) = test.as_mut()
            {
                test.tick(self.window)?;
            }
            if !pump.step(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(PUMP_INTERVAL),
            )? {
                return Ok("WM_QUIT");
            }
        }
    }

    fn apply(&mut self, hook: &mut KeyboardHook) -> DiagResult<bool> {
        let mut emergency = false;
        let mut errors = Vec::new();
        for update in hook.updates() {
            match update {
                HookUpdate::Intercepted {
                    event,
                    synthetic_test,
                    injected,
                } => {
                    println!(
                        "intercept VK={:#04x} {:?} synthetic={synthetic_test}",
                        event.key.virtual_key(),
                        event.state,
                    );
                    for (key, state) in injected {
                        println!(
                            "SendInput VK={:#04x} {state:?} (arbiter)",
                            key.virtual_key()
                        );
                        if synthetic_test && matches!(key, Key::F14 | Key::F19 | Key::F24) {
                            self.synthetic_edges.push((key, state));
                        }
                    }
                }
                HookUpdate::Failed(error) => errors.push(error.to_string()),
                HookUpdate::Action(KeyAction::EmergencyEscape | KeyAction::ReturnToWindows) => {
                    emergency = true;
                }
                HookUpdate::Action(KeyAction::SwitchDesktop(direction)) if hook.is_installed() => {
                    let current = self.adapter.current_desktop()?;
                    if self.target_desktop.is_some_and(|target| target != current) {
                        hook.uninstall()?;
                        continue;
                    }
                    if let Some(adjacent) = self.adapter.get_adjacent_desktop(current, direction)? {
                        hook.uninstall()?;
                        self.adapter.switch_desktop(adjacent)?;
                        self.previous = Some(adjacent);
                        println!("COM Ctrl+Win+{direction:?} {current} -> {adjacent}");
                    } else {
                        println!("COM Ctrl+Win+{direction:?} {current} edge");
                    }
                }
                HookUpdate::Action(_) => {}
            }
        }
        if emergency {
            // An injection or uninstall error must not prevent the emergency switch.
            for error in errors {
                eprintln!("{error}");
            }
        } else {
            super::error_list(errors)?;
        }
        Ok(emergency)
    }

    fn switch_back(&self) -> DiagResult {
        if let Some(target) = self.fallback.or(self.previous) {
            let current = self.adapter.current_desktop()?;
            if current != target {
                self.adapter.switch_desktop(target)?;
                println!("COM emergency {current} -> {target}");
            }
        }
        Ok(())
    }
}

const E: Key = Key::from_virtual_key(0x45);
use KeyState::{Down, Up};

fn expected_edges(remap: KeyRemapTable) -> Vec<KeyEdge> {
    let mut edges = Vec::new();
    for _ in 0..3 {
        edges.extend([(remap.alt_tab_target, Down), (remap.alt_tab_target, Up)]);
    }
    for _ in 0..3 {
        edges.extend([(Key::F24, Down), (Key::F24, Up)]);
    }
    edges
}

const SYNTHETIC_INPUT: &[KeyEdge] = &[
    (Key::LEFT_ALT, Down),
    (Key::TAB, Down),
    (Key::TAB, Up),
    (Key::TAB, Down),
    (Key::TAB, Up),
    (Key::TAB, Down),
    (Key::TAB, Up),
    (Key::LEFT_ALT, Up),
    (Key::LEFT_WIN, Down),
    (Key::LEFT_WIN, Up),
    (Key::LEFT_WIN, Down),
    (E, Down),
    (E, Up),
    (Key::LEFT_WIN, Up),
    (Key::LEFT_WIN, Down),
    (Key::RIGHT_WIN, Down),
    (Key::LEFT_WIN, Up),
    (Key::RIGHT_WIN, Up),
];

const EMERGENCY_INPUT: &[KeyEdge] = &[
    (Key::LEFT_CTRL, Down),
    (Key::RIGHT_SHIFT, Down),
    (Key::LEFT_ALT, Down),
    (Key::ESCAPE, Down),
];

struct SyntheticTest {
    input: InputInjector,
    next: usize,
    after: Instant,
}

impl SyntheticTest {
    fn new() -> Self {
        Self {
            input: InputInjector::synthetic_test(),
            next: 0,
            after: Instant::now(),
        }
    }

    fn tick(&mut self, target: NativeWindow) -> DiagResult {
        if self.next > SYNTHETIC_INPUT.len() || Instant::now() < self.after {
            return Ok(());
        }
        let foreground = target.is_foreground();
        if self.next == 0 && (!foreground || modifiers_down()) {
            return Ok(());
        }
        if !foreground {
            return Err("the target lost foreground during synthetic input".into());
        }
        if let Some(&(key, state)) = SYNTHETIC_INPUT.get(self.next) {
            self.input.send(key, state)?;
            println!(
                "SendInput VK={:#04x} {state:?} (synthetic test input)",
                key.virtual_key()
            );
        } else {
            self.input.send_batch(EMERGENCY_INPUT)?;
            println!("SendInput Ctrl+Alt+Shift+Esc (synthetic test input)");
        }
        self.next += 1;
        self.after = Instant::now() + Duration::from_millis(55);
        Ok(())
    }
}
