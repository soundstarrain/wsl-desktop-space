use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use wsldesk_vdesk::{
    BuildAdapter, ComStaGuard, DesktopId, DesktopInfo, Direction, NotificationCookie,
    OsBuildVersion, PinStatus, VirtualDesktopBackend, VirtualDesktopEvent, WindowHandle,
};
use wsldesk_win32::display::{MonitorMetrics, Rect, query_primary_monitor};
use wsldesk_win32::message_pump::MessagePump;
use wsldesk_win32::native_window::{NativeWindow, WindowPresentation, visible_windows};
use wsldesk_win32::window::borderless_fullscreen_geometry;

use crate::{Command, DEFAULT_DESKTOP_NAME, DiagResult};

#[path = "hook.rs"]
mod hook;

const PUMP_INTERVAL: Duration = Duration::from_millis(20);
const DESKTOP_SETTLE: Duration = Duration::from_millis(750);

pub(super) fn run(command: Command) -> DiagResult {
    let version = OsBuildVersion::detect()?;
    let _sta = ComStaGuard::initialize(version)?;
    let monitor = query_primary_monitor()?;
    let pump = MessagePump::install()?;
    let adapter = BuildAdapter::select(version)?;
    adapter.reconnect()?;
    match command {
        Command::VirtualDesktop {
            move_hwnd,
            auto_msrdc,
            no_switch,
        } => {
            println!("Windows {version}, PerMonitorV2");
            let window = if auto_msrdc {
                Some(only_msrdc_window()?)
            } else {
                move_hwnd.map(NativeWindow::from_handle).transpose()?
            };
            virtual_desktop(&adapter, &pump, window, no_switch)
        }
        Command::InspectWindows { include_rail } => inspect_windows(&adapter, include_rail),
        Command::HostWindow {
            hwnd,
            desktop_name,
            hold_secs,
            restore,
        } => host_window(
            &adapter,
            &pump,
            &monitor,
            NativeWindow::from_handle(hwnd)?,
            &desktop_name,
            Duration::from_secs(hold_secs),
            restore,
        ),
        Command::KeyboardHook {
            hwnd,
            timeout_secs,
            synthetic_test,
            alt_tab_key,
            fallback_desktop,
        } => hook::run(
            &adapter,
            &pump,
            NativeWindow::from_handle(hwnd)?,
            Duration::from_secs(timeout_secs),
            synthetic_test,
            &alt_tab_key,
            fallback_desktop.as_deref(),
        ),
    }
}

fn virtual_desktop(
    adapter: &BuildAdapter,
    pump: &MessagePump,
    window: Option<NativeWindow>,
    no_switch: bool,
) -> DiagResult {
    for diagnostic in adapter.com_diagnostics()? {
        println!("IID {}={}", diagnostic.name, diagnostic.iid);
    }
    let original = adapter.list_desktops()?;
    let mut trial = DesktopTrial::new(adapter, pump)?;
    print_desktops("initial", &original, trial.original);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut logged = 0;

    let operation = (|| -> DiagResult {
        let queue = events.clone();
        let cookie = adapter
            .subscribe_notifications(Box::new(move |event| queue.borrow_mut().push(event)))?;
        trial.cookie = Some(cookie);
        println!("subscribed cookie={}", cookie.0);

        let desktop = trial.create()?;
        println!("created {} name={:?}", desktop.id, desktop.name);
        adapter.set_desktop_name(desktop.id, DEFAULT_DESKTOP_NAME)?;
        let renamed = adapter.list_desktops()?;
        print_desktops("renamed", &renamed, adapter.current_desktop()?);
        let index = renamed
            .iter()
            .position(|entry| entry.id == desktop.id && entry.name == DEFAULT_DESKTOP_NAME)
            .ok_or("created desktop GUID and name missing from enumeration")?;
        let expected_left = index.checked_sub(1).map(|neighbor| renamed[neighbor].id);
        let expected_right = renamed.get(index + 1).map(|neighbor| neighbor.id);
        let left = adapter.get_adjacent_desktop(desktop.id, Direction::Left)?;
        let right = adapter.get_adjacent_desktop(desktop.id, Direction::Right)?;
        if (left, right) != (expected_left, expected_right) {
            return Err("GetAdjacentDesktop disagrees with desktop enumeration".into());
        }
        println!(
            "adjacent left={} right={}",
            desktop_label(left),
            desktop_label(right)
        );

        if let Some(window) = window {
            trial.move_window(window, desktop.id)?;
        }
        if !no_switch {
            trial.switch(desktop.id)?;
            pump_for(pump, DESKTOP_SETTLE, true, || {
                adapter.dispatch_notifications().map_err(Into::into)
            })?;
            print_notifications(&events.borrow(), &mut logged);
            require_current(adapter, desktop.id)?;
            println!("current {}", desktop.id);
            trial.restore_active()?;
            pump_for(pump, DESKTOP_SETTLE, true, || {
                adapter.dispatch_notifications().map_err(Into::into)
            })?;
            print_notifications(&events.borrow(), &mut logged);
            require_current(adapter, trial.original)?;
            println!("current {}", trial.original);
        } else {
            pump_for(pump, DESKTOP_SETTLE, true, || {
                adapter.dispatch_notifications().map_err(Into::into)
            })?;
            print_notifications(&events.borrow(), &mut logged);
        }
        verify_notifications(&events.borrow(), trial.original, desktop.id, no_switch)
    })();

    print_notifications(&events.borrow(), &mut logged);
    let cleanup = trial.cleanup();
    let verified = (|| -> DiagResult {
        let restored = adapter.list_desktops()?;
        let current = adapter.current_desktop()?;
        print_desktops("restored", &restored, current);
        if restored != original || current != trial.original {
            return Err(
                "desktop order, GUIDs, names or active desktop differ from the initial snapshot"
                    .into(),
            );
        }
        Ok(())
    })();
    combine([operation, cleanup, verified])?;
    println!("virtual-desktop PASS");
    Ok(())
}

fn verify_notifications(
    events: &[VirtualDesktopEvent],
    original: DesktopId,
    desktop: DesktopId,
    no_switch: bool,
) -> DiagResult {
    let created = events.iter().position(
        |event| matches!(event, VirtualDesktopEvent::Created(info) if info.id == desktop),
    );
    let renamed = events.iter().position(|event| {
        matches!(event, VirtualDesktopEvent::Renamed(info)
        if info.id == desktop && info.name == DEFAULT_DESKTOP_NAME)
    });
    let (Some(created), Some(renamed)) = (created, renamed) else {
        return Err(
            "did not receive both creation and rename notifications for the diagnostic desktop"
                .into(),
        );
    };
    if created >= renamed {
        return Err("the diagnostic creation and rename notifications arrived out of order".into());
    }
    if !no_switch {
        let mut changes = events[renamed + 1..].iter();
        let entered = changes.any(|event| {
            *event
                == VirtualDesktopEvent::CurrentChanged {
                    previous: original,
                    current: desktop,
                }
        });
        let returned = changes.any(|event| {
            *event
                == VirtualDesktopEvent::CurrentChanged {
                    previous: desktop,
                    current: original,
                }
        });
        if !entered || !returned {
            return Err("did not receive both ordered current-desktop notifications".into());
        }
    }
    Ok(())
}

fn print_notifications(events: &[VirtualDesktopEvent], logged: &mut usize) {
    for event in &events[*logged..] {
        match event {
            VirtualDesktopEvent::Created(info) => {
                println!("notification created {} name={:?}", info.id, info.name)
            }
            VirtualDesktopEvent::Renamed(info) => {
                println!("notification renamed {} name={:?}", info.id, info.name)
            }
            VirtualDesktopEvent::CurrentChanged { previous, current } => {
                println!("notification current-changed {previous} -> {current}")
            }
            VirtualDesktopEvent::Destroyed { target, fallback } => {
                println!("notification destroyed {target} fallback={fallback}")
            }
        }
    }
    *logged = events.len();
}

fn only_msrdc_window() -> DiagResult<NativeWindow> {
    let candidates: Vec<_> = visible_windows()?
        .into_iter()
        .filter(|window| {
            window
                .class_name()
                .is_ok_and(|class| class == "RAIL_WINDOW")
                && window
                    .process_image()
                    .is_ok_and(|image| NativeWindow::is_msrdc(&image))
        })
        .collect();
    match &candidates[..] {
        [window] => Ok(*window),
        [] => Err("no visible msrdc.exe RAIL_WINDOW".into()),
        _ => Err(format!(
            "multiple msrdc.exe RAIL_WINDOWs ({}). Select one with --move-hwnd",
            candidates
                .iter()
                .map(|window| format!("{:#x}", window.handle.0))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into()),
    }
}

fn inspect_windows(adapter: &BuildAdapter, include_rail: bool) -> DiagResult {
    let mut matches = 0;
    let mut errors = Vec::new();
    for window in visible_windows()? {
        let image = window.process_image();
        let class = window.class_name();
        if !image
            .as_ref()
            .is_ok_and(|image| NativeWindow::is_msrdc(image))
            && !(include_rail && class.as_ref().is_ok_and(|class| class == "RAIL_WINDOW"))
        {
            continue;
        }
        matches += 1;
        let result = (|| -> DiagResult {
            let details = window.details()?;
            let desktop = adapter.get_window_desktop(window.handle);
            println!(
                "HWND={:#x} ({}) PID={} class={:?} title={:?} exe={:?} GetWindowRect={} GetClientRect={} style={:#010x} exstyle={:#010x} DPI={} desktop_id={}",
                window.handle.0,
                window.handle.0 as usize,
                window.pid,
                class?,
                details.title,
                image.as_deref().unwrap_or("<unavailable>"),
                rect_label(details.rect),
                rect_label(details.client_rect),
                details.style,
                details.exstyle,
                details.dpi,
                desktop
                    .as_ref()
                    .map_or_else(|error| error.to_string(), |id| desktop_label(*id)),
            );
            desktop?;
            Ok(())
        })();
        if let Err(error) = result {
            errors.push(format!("HWND={:#x}: {error}", window.handle.0));
        }
    }
    println!("visible matches={matches}");
    error_list(errors)
}

fn host_window(
    adapter: &BuildAdapter,
    pump: &MessagePump,
    monitor: &MonitorMetrics,
    window: NativeWindow,
    name: &str,
    hold: Duration,
    restore: bool,
) -> DiagResult {
    if name.trim().is_empty() {
        return Err("--desktop-name must contain a visible name".into());
    }
    let geometry =
        borderless_fullscreen_geometry(monitor).ok_or("invalid primary monitor dimensions")?;
    let before = window.details()?;
    let original_desktops = adapter.list_desktops()?;
    let mut trial = DesktopTrial::new(adapter, pump)?;
    let operation = (|| -> DiagResult {
        let mut matches = original_desktops
            .iter()
            .filter(|desktop| desktop.name == name);
        let desktop = if let Some(existing) = matches.next() {
            if matches.next().is_some() {
                return Err(format!("multiple desktops named {name:?}").into());
            }
            println!("using {} name={name:?}", existing.id);
            existing.id
        } else {
            let created = trial.create()?;
            adapter.set_desktop_name(created.id, name)?;
            println!("created {} name={name:?}", created.id);
            created.id
        };
        let presentation = window.presentation()?;
        trial.move_window(window, desktop)?;
        let presentation = trial.presentation.insert(presentation);
        presentation.set_borderless(geometry)?;
        trial.switch(desktop)?;
        pump_for(pump, DESKTOP_SETTLE, true, || Ok(()))?;
        require_current(adapter, desktop)?;
        let actual = window.details()?;
        println!(
            "before GetWindowRect={} style={:#010x}",
            rect_label(before.rect),
            before.style
        );
        println!(
            "expected rcMonitor={} DPI={}",
            rect_label(monitor.physical_rect),
            monitor.dpi
        );
        println!(
            "actual GetWindowRect={} style={:#010x} DPI={}",
            rect_label(actual.rect),
            actual.style,
            actual.dpi
        );
        if actual.rect != monitor.physical_rect {
            return Err("window did not fill the physical primary monitor".into());
        }
        pump_for(pump, hold, true, || Ok(()))?;
        Ok(())
    })();
    if operation.is_ok() && !restore {
        trial.retain_changes();
        println!("host-window PASS (retained hosting state)");
        return Ok(());
    }
    let cleanup = trial.cleanup();
    let verified = (|| -> DiagResult {
        require_current(adapter, trial.original)?;
        if adapter.list_desktops()? != original_desktops {
            return Err("desktop list differs from the initial snapshot".into());
        }
        if window.is_alive() {
            let after = window.details()?;
            println!(
                "restored GetWindowRect={} style={:#010x}",
                rect_label(after.rect),
                after.style
            );
            if (after.rect, after.style, after.exstyle)
                != (before.rect, before.style, before.exstyle)
            {
                return Err("window presentation differs from the initial snapshot".into());
            }
        }
        Ok(())
    })();
    combine([operation, cleanup, verified])?;
    println!("host-window PASS");
    Ok(())
}

struct DesktopTrial<'a> {
    adapter: &'a BuildAdapter,
    pump: &'a MessagePump,
    original: DesktopId,
    created: Option<DesktopId>,
    switched: bool,
    moved: Option<(NativeWindow, DesktopId)>,
    presentation: Option<WindowPresentation>,
    cookie: Option<NotificationCookie>,
}

impl<'a> DesktopTrial<'a> {
    fn new(adapter: &'a BuildAdapter, pump: &'a MessagePump) -> DiagResult<Self> {
        Ok(Self {
            adapter,
            pump,
            original: adapter.current_desktop()?,
            created: None,
            switched: false,
            moved: None,
            presentation: None,
            cookie: None,
        })
    }

    fn create(&mut self) -> DiagResult<DesktopInfo> {
        ensure_running(self.pump)?;
        let desktop = self.adapter.create_desktop()?;
        self.created = Some(desktop.id);
        Ok(desktop)
    }

    fn switch(&mut self, target: DesktopId) -> DiagResult {
        ensure_running(self.pump)?;
        self.switched = true;
        self.adapter.switch_desktop(target)?;
        Ok(())
    }

    fn move_window(&mut self, window: NativeWindow, desktop: DesktopId) -> DiagResult {
        ensure_running(self.pump)?;
        window.ensure_alive()?;
        let original = require_window_desktop(self.adapter, window.handle)?;
        let pin_status = self.adapter.pin_status(window.handle)?;
        println!(
            "HWND={:#x} desktop before={original} pin_status={pin_status:?}",
            window.handle.0
        );
        match pin_status {
            PinStatus::Pinned => return Err("the target window is pinned to all desktops".into()),
            PinStatus::Unknown => {
                return Err("could not determine whether the target window is pinned".into());
            }
            PinStatus::Unpinned => {}
        }
        if original != desktop {
            self.moved = Some((window, original));
            self.adapter
                .move_window_to_desktop(window.handle, desktop)?;
        }
        let after = require_window_desktop(self.adapter, window.handle)?;
        println!("HWND={:#x} desktop after={after}", window.handle.0);
        if after != desktop {
            return Err(format!("move targeted desktop {desktop}, read back {after}").into());
        }
        Ok(())
    }

    fn restore_active(&mut self) -> DiagResult {
        if self.switched {
            if self.adapter.current_desktop()? != self.original {
                self.adapter.switch_desktop(self.original)?;
            }
            require_current(self.adapter, self.original)?;
            self.switched = false;
        }
        Ok(())
    }

    fn restore_move(&mut self) -> DiagResult<Option<(WindowHandle, DesktopId)>> {
        let Some((window, original)) = self.moved else {
            return Ok(None);
        };
        if !window.is_alive() {
            self.moved = None;
            return Ok(None);
        }
        if self.adapter.get_window_desktop(window.handle)? != Some(original) {
            self.adapter
                .move_window_to_desktop(window.handle, original)?;
        }
        let actual = require_window_desktop(self.adapter, window.handle)?;
        if actual != original {
            return Err(format!(
                "failed to restore HWND {:#x} to {original}, read back {actual}",
                window.handle.0
            )
            .into());
        }
        self.moved = None;
        Ok(Some((window.handle, actual)))
    }

    fn cleanup_inner(&mut self, mut report: impl FnMut(String)) -> DiagResult {
        let mut errors = Vec::new();
        if let Err(error) = self.restore_active() {
            errors.push(error.to_string());
        }
        match self.restore_move() {
            Ok(Some((hwnd, desktop))) => {
                report(format!("HWND={:#x} desktop restored={desktop}", hwnd.0))
            }
            Ok(None) => {}
            Err(error) => errors.push(error.to_string()),
        }
        if let Some(presentation) = self.presentation.as_ref() {
            match presentation.restore() {
                Ok(()) | Err(wsldesk_win32::NativeError::StaleWindow(_)) => {
                    self.presentation = None
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        if let Some(cookie) = self.cookie {
            match self.adapter.unsubscribe_notifications(cookie) {
                Ok(()) => {
                    self.cookie = None;
                    report(format!("unsubscribed cookie={}", cookie.0));
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        if let Some(desktop) = self.created {
            match self.adapter.remove_desktop(desktop, self.original) {
                Ok(()) => {
                    self.created = None;
                    report(format!("removed {desktop} fallback={}", self.original));
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        error_list(errors)
    }

    fn cleanup(&mut self) -> DiagResult {
        self.cleanup_inner(|line| println!("{line}"))
    }

    fn retain_changes(&mut self) {
        self.created = None;
        self.switched = false;
        self.moved = None;
        self.presentation = None;
    }
}

impl Drop for DesktopTrial<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup_inner(|_| {}) {
            let _ = writeln!(io::stderr().lock(), "diagnostic cleanup: {error}");
        }
    }
}

fn print_desktops(label: &str, desktops: &[DesktopInfo], active: DesktopId) {
    println!("{label} count={} active={active}", desktops.len());
    for (index, desktop) in desktops.iter().enumerate() {
        println!("{label}[{index}] {} name={:?}", desktop.id, desktop.name);
    }
}

fn desktop_label(id: Option<DesktopId>) -> String {
    id.map_or_else(|| "none".into(), |id| id.to_string())
}

fn rect_label(rect: Rect) -> String {
    format!(
        "({},{})-({},{}) {}x{}",
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        rect.width(),
        rect.height()
    )
}

fn require_window_desktop(adapter: &BuildAdapter, hwnd: WindowHandle) -> DiagResult<DesktopId> {
    adapter
        .get_window_desktop(hwnd)?
        .ok_or_else(|| format!("HWND {:#x} has no desktop ID", hwnd.0).into())
}

fn require_current(adapter: &BuildAdapter, expected: DesktopId) -> DiagResult {
    let actual = adapter.current_desktop()?;
    if actual != expected {
        return Err(format!("expected current desktop {expected}, read back {actual}").into());
    }
    Ok(())
}

fn ensure_running(pump: &MessagePump) -> DiagResult {
    if pump.cancelled() {
        return Err("cancelled from the console".into());
    }
    Ok(())
}

fn pump_for(
    pump: &MessagePump,
    duration: Duration,
    cancellable: bool,
    mut work: impl FnMut() -> DiagResult,
) -> DiagResult {
    let deadline = Instant::now()
        .checked_add(duration)
        .ok_or("duration is too large")?;
    while Instant::now() < deadline {
        if cancellable {
            ensure_running(pump)?;
        }
        if !pump.step(
            deadline
                .saturating_duration_since(Instant::now())
                .min(PUMP_INTERVAL),
        )? {
            return Err("Win32 posted WM_QUIT".into());
        }
        work()?;
    }
    if cancellable {
        ensure_running(pump)?;
    }
    Ok(())
}

fn combine<const N: usize>(results: [DiagResult; N]) -> DiagResult {
    error_list(
        results
            .into_iter()
            .filter_map(|result| result.err().map(|error| error.to_string()))
            .collect(),
    )
}

fn error_list(errors: Vec<String>) -> DiagResult {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n").into())
    }
}
