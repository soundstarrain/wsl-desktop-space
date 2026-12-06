use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use uuid::Uuid;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
};
use windows::core::BOOL;
use wsldesk_core::config::{Config, MonitorSelection, render_default_toml};
use wsldesk_core::rpc::{ClipboardBridgeStatus, ClipboardStatus};
use wsldesk_core::state::{RuntimeState, STATE_SCHEMA_VERSION};
use wsldesk_vdesk::{
    BuildAdapter, ComStaGuard, DesktopId, DesktopInfo, OsBuildVersion, VDeskError,
    VirtualDesktopBackend, VirtualDesktopEvent, WindowHandle,
};
use wsldesk_win32::NativeError;
use wsldesk_win32::clipboard::ClipboardListenerGuard;
use wsldesk_win32::display::{DisplayError, MonitorMetrics, query_primary_monitor};
use wsldesk_win32::exclusivity::{
    BounceError, ExclusivityDecision, ExclusivityEngine, NativeCandidate,
};
use wsldesk_win32::input::{KeyAction, KeyboardArbiter};
use wsldesk_win32::keyboard_hook::{HookUpdate, KeyboardHook};
use wsldesk_win32::message_pump::{
    CoordinatorEvent, MessagePump, TimerId, TimerMode, WakeKind, WakeSender,
};
use wsldesk_win32::native_splash::NativeSplash;
use wsldesk_win32::native_tray::NativeTray;
use wsldesk_win32::native_window::{NativeWindow, WindowPresentation, visible_window_handles};
use wsldesk_win32::splash::{SplashErrorDetails, SplashHost};
use wsldesk_win32::win_event::{WinEventHooks, WinEventKind};
use wsldesk_win32::window::{
    RailWindowCriteria, WindowGeometry, WindowIdentity, borderless_fullscreen_geometry,
};

use crate::clipboard_bridge::HostClipboardBridge;
use crate::coordinator::{
    DesktopSwitch, Focus, HostCoordinator, HostEffect, HostEvent, KeyboardCapture, OpenPath,
    SplashPresentation, TimerKind, TimerTicket,
};
use crate::deploy::{BundleDeployer, DeployError};
use crate::setup_ui::{SetupUiError, prepare_wizard};
use crate::single_instance::{MAGIC, RemoteCommand};
use crate::state_store::{StateStore, can_remove_desktop, owned_desktop};
use crate::transport::{
    TransportFailure, TransportFailureKind, TransportWorker, WorkerCommand, WorkerCommandKind,
    WorkerEvent, WorkerEventKind,
};
use crate::wsl::WslTarget;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Desktop(#[from] VDeskError),
    #[error(transparent)]
    Window(#[from] NativeError),
    #[error(transparent)]
    Display(#[from] DisplayError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub fn run(
    config: Config,
    config_file: PathBuf,
    logs_dir: PathBuf,
    state_file: PathBuf,
) -> Result<(), RuntimeError> {
    let (disk, saved) = StateWorker::open(state_file)?;
    let version = OsBuildVersion::detect()?;
    let adapter = BuildAdapter::select(version)?;
    let sta = ComStaGuard::initialize(version)?;
    let monitor = query_primary_monitor()?;
    if config.display.monitor != MonitorSelection::Primary {
        tracing::warn!(requested = ?config.display.monitor, "Using the primary monitor for this release");
    }
    let pump = MessagePump::new()?;
    let wake = pump.wake_sender();
    let vdesk_wake = wake.clone();
    adapter.set_notification_wake(Rc::new(move |epoch| {
        drop(vdesk_wake.post_vdesk(epoch));
    }))?;
    adapter.reconnect()?;
    let desktop_events = DesktopEvents::default();
    subscribe(&adapter, &desktop_events)?;
    let hooks = WinEventHooks::install(wake.clone())?;
    let (sender, background) = mpsc::channel();
    let publisher = Publisher { sender, wake };
    let coordinator = HostCoordinator::new(config.clone(), monitor);
    let tray = NativeTray::new(&pump, coordinator.tray_menu());
    if let Some(prior) = saved
        .as_ref()
        .filter(|state| state.active_session_id.is_some())
    {
        tracing::info!(distro = %prior.distro, "Previous session recorded. The agent will check its scope ledger on admission");
    }
    let mut state = RuntimeState {
        schema_version: STATE_SCHEMA_VERSION,
        revision: saved.as_ref().map_or(0, |state| state.revision),
        host_pid: std::process::id(),
        linux_desktop_id: saved
            .as_ref()
            .and_then(|state| state.linux_desktop_id.clone()),
        linux_desktop_name: saved
            .as_ref()
            .and_then(|state| state.linux_desktop_name.clone()),
        distro: config.wsl.distro.clone(),
        wsl_user: config.wsl.user.clone(),
        active_session_id: None,
        active_window_token: None,
        updated_at_unix_ms: 0,
    };
    let managed = ensure_desktop(&adapter, &disk, &mut state, &config.virtual_desktop.name)?;
    let exclusivity = ExclusivityEngine::new(&config.virtual_desktop, managed);
    let mut host = StaHost {
        config,
        config_file,
        logs_dir,
        adapter,
        coordinator,
        tray: Some(tray),
        splash: None,
        hooks: Some(hooks),
        keyboard: None,
        hosted: None,
        last_rail: None,
        transport: None,
        clipboard: None,
        clipboard_workers: Vec::new(),
        disk,
        state,
        publisher,
        background,
        desktop_events,
        managed,
        last_windows: None,
        exclusivity,
        monitor,
        timers: [None; 7],
        connected: true,
        wizard_pending: false,
        exiting: false,
        exit_verified: false,
        pump,
    };
    let result = match host.initialize_desktop() {
        Ok(focus) => {
            host.dispatch([HostEvent::Initialized(focus)]);
            tracing::info!(%version, desktop = %host.managed, "Resident host ready");
            host.run_loop()
        }
        Err(error) => {
            tracing::error!(%error, "Could not initialize the managed desktop");
            host.dispatch([HostEvent::Command(RemoteCommand::Exit)]);
            host.run_loop().and(Err(error))
        }
    };
    let transport = host.transport.take();
    host.stop_clipboard();
    let clipboard_workers = std::mem::take(&mut host.clipboard_workers);
    let disk = host.disk.take_thread();
    drop(host);
    drop(sta);
    if let Some(transport) = transport
        && transport.join().is_err()
    {
        tracing::error!("WSL supervisor panicked");
    }
    if let Some(disk) = disk
        && disk.join().is_err()
    {
        tracing::error!("State worker panicked");
    }
    for worker in clipboard_workers {
        if worker.join().is_err() {
            tracing::error!("Clipboard worker panicked");
        }
    }
    result
}

struct StaHost {
    config: Config,
    config_file: PathBuf,
    logs_dir: PathBuf,
    adapter: BuildAdapter,
    coordinator: HostCoordinator,
    tray: Option<NativeTray>,
    splash: Option<NativeSplash>,
    hooks: Option<WinEventHooks>,
    keyboard: Option<(KeyboardCapture, KeyboardHook)>,
    hosted: Option<HostedRail>,
    last_rail: Option<WindowIdentity>,
    transport: Option<TransportWorker>,
    clipboard: Option<ActiveClipboard>,
    clipboard_workers: Vec<JoinHandle<()>>,
    disk: StateWorker,
    state: RuntimeState,
    publisher: Publisher,
    background: Receiver<Background>,
    desktop_events: DesktopEvents,
    managed: DesktopId,
    last_windows: Option<DesktopId>,
    exclusivity: ExclusivityEngine,
    monitor: MonitorMetrics,
    timers: [Option<TimerTicket>; 7],
    connected: bool,
    wizard_pending: bool,
    exiting: bool,
    exit_verified: bool,
    pump: MessagePump,
}

struct HostedRail {
    identity: WindowIdentity,
    presentation: Option<WindowPresentation>,
}

struct ActiveClipboard {
    listener: ClipboardListenerGuard,
    bridge: HostClipboardBridge,
}

impl StaHost {
    fn run_loop(&mut self) -> Result<(), RuntimeError> {
        while !self.exit_verified || self.wizard_pending {
            let Some(event) = self.pump.next_event()? else {
                self.dispatch([HostEvent::Command(RemoteCommand::Exit)]);
                continue;
            };
            let mut pending = VecDeque::new();
            if let Err(error) = self.read_event(event, &mut pending) {
                self.report_error(error, &mut pending);
            }
            self.dispatch(pending);
            if let Some(error) = self
                .splash
                .as_ref()
                .and_then(NativeSplash::take_paint_error)
            {
                tracing::warn!(%error, "Could not render the splash");
            }
        }
        tracing::info!("Resident host stopped");
        Ok(())
    }

    fn dispatch(&mut self, incoming: impl IntoIterator<Item = HostEvent>) {
        let mut pending: VecDeque<_> = incoming.into_iter().collect();
        while let Some(event) = pending.pop_front() {
            let mut observations = VecDeque::new();
            let effects = self.coordinator.on_event(event, Instant::now());
            if let Err(error) = self.sync_rail_topmost() {
                self.report_error(error, &mut observations);
            }
            for effect in effects {
                if let Err(error) = self.execute(effect, &mut observations) {
                    self.report_error(error, &mut observations);
                }
            }
            observations.append(&mut pending);
            pending = observations;
        }
    }

    fn read_event(
        &mut self,
        event: CoordinatorEvent,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        match event {
            CoordinatorEvent::Wake(WakeKind::WorkerEvent) => self.read_workers(pending),
            CoordinatorEvent::Wake(WakeKind::ClipboardUpdate) => {
                if let Some(clipboard) = &self.clipboard {
                    clipboard.bridge.notify_windows_clipboard_changed();
                }
            }
            CoordinatorEvent::VDeskNotify { shell_gen }
                if !self.exiting
                    && self.connected
                    && shell_gen == self.adapter.shell_generation() =>
            {
                self.read_desktop_events(shell_gen, pending)?;
            }
            CoordinatorEvent::Wake(WakeKind::WinEvent) if !self.exiting => {
                self.read_window_events(pending)?
            }
            CoordinatorEvent::Wake(WakeKind::HookAction) => self.read_key_actions(pending)?,
            CoordinatorEvent::Wake(WakeKind::SplashAction) => {
                if let Some(splash) = &self.splash {
                    pending.extend(splash.drain_actions().into_iter().map(HostEvent::Splash));
                }
            }
            CoordinatorEvent::TrayCallback { wparam, lparam } => {
                if let Some(tray) = &self.tray
                    && let Some(action) = tray.handle_callback(wparam, lparam)?
                {
                    pending.push_back(HostEvent::Tray(action));
                }
            }
            CoordinatorEvent::TaskbarCreated => pending.push_back(HostEvent::TaskbarCreated),
            CoordinatorEvent::PowerBroadcast(PBT_APMSUSPEND) => {
                pending.push_back(HostEvent::Suspended)
            }
            CoordinatorEvent::PowerBroadcast(PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) => {
                pending.push_back(HostEvent::Resumed);
            }
            CoordinatorEvent::DisplayChanged => pending.push_back(HostEvent::DisplayChanged),
            CoordinatorEvent::CopyData(payload) => {
                if let Some(command) = RemoteCommand::decode(MAGIC, &payload) {
                    pending.push_back(HostEvent::Command(command));
                }
            }
            CoordinatorEvent::Timer(id) => {
                if let Some(ticket) = self.timers[id as usize].take() {
                    pending.push_back(HostEvent::Timer(ticket));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn read_workers(&mut self, pending: &mut VecDeque<HostEvent>) {
        let mut received = 0;
        if let Some(worker) = &self.transport {
            for event in worker.events().try_iter().take(64) {
                pending.push_back(HostEvent::Worker(event));
                received += 1;
            }
        }
        if received == 64 {
            drop(self.publisher.wake.post(WakeKind::WorkerEvent));
        }
        while let Ok(event) = self.background.try_recv() {
            match event {
                Background::Host(event) => pending.push_back(event),
                Background::ExitOwnership(saved) => {
                    let saved = saved.unwrap_or_else(|error| {
                        tracing::warn!(%error, "Could not verify desktop ownership on exit");
                        None
                    });
                    if let Err(error) = self.clean_desktop(saved.as_ref()) {
                        tracing::warn!(%error, desktop = %self.managed, "Managed desktop retained on exit");
                    }
                    self.exit_verified = true;
                }
                Background::WizardDone => self.wizard_pending = false,
            }
        }
    }

    fn execute(
        &mut self,
        effect: HostEffect,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        match effect {
            HostEffect::AllocateNonce(session_gen) => {
                pending.push_back(HostEvent::SessionNonce {
                    session_gen,
                    nonce: Uuid::new_v4(),
                });
            }
            HostEffect::PersistSession(token) => {
                self.state.active_session_id = token.clone();
                self.state.active_window_token = token;
                self.disk.save(&mut self.state)?;
            }
            HostEffect::SyncBundle {
                session_gen,
                target,
            } => self.sync_bundle(session_gen, target, pending),
            HostEffect::Worker(command) => self.send_worker(command, pending),
            HostEffect::StartClipboard {
                session_gen,
                target,
                uid,
                wayland_display,
                window_token,
            } => {
                let publisher = self.publisher.clone();
                let result = (|| -> Result<ActiveClipboard, RuntimeError> {
                    let owner = self.pump.hwnd();
                    let listener = ClipboardListenerGuard::install(owner)?;
                    let bridge = HostClipboardBridge::start(
                        target,
                        uid,
                        wayland_display,
                        window_token.clone(),
                        owner,
                        listener.initial_sequence(),
                        move |status, terminal| {
                            publisher.publish(Background::Host(HostEvent::ClipboardStatus {
                                session_gen,
                                status,
                                terminal,
                            }))
                        },
                    )?;
                    Ok(ActiveClipboard { listener, bridge })
                })();
                match result {
                    Ok(clipboard) => self.clipboard = Some(clipboard),
                    Err(error) => pending.push_back(HostEvent::ClipboardStatus {
                        session_gen,
                        terminal: true,
                        status: ClipboardStatus {
                            window_token,
                            status: ClipboardBridgeStatus::Degraded,
                            reason: Some(error.to_string()),
                        },
                    }),
                }
            }
            HostEffect::StopClipboard => self.stop_clipboard(),
            HostEffect::ReportClipboardStatus(status) => {
                tracing::info!(status = ?status.status, reason = status.reason.as_deref(), "Clipboard bridge status");
            }
            HostEffect::ArmTimer { ticket, deadline } => self.arm_timer(ticket, deadline)?,
            HostEffect::CancelTimer(kind) => self.cancel_timer(kind)?,
            HostEffect::DisconnectShell(epoch) => {
                self.connected = false;
                drop(self.splash.take());
                self.desktop_events.borrow_mut().clear();
                self.adapter.disconnect();
                tracing::info!(shell_gen = epoch, "Reconnecting virtual desktop COM");
            }
            HostEffect::ReconnectShell(shell_gen) => {
                let result = self.reconnect(pending).map_err(|error| {
                    if matches!(&error, RuntimeError::Desktop(error) if error.is_rpc_disconnected())
                    {
                        self.adapter.disconnect();
                        self.desktop_events.borrow_mut().clear();
                    }
                    error.to_string()
                });
                pending.push_back(HostEvent::ShellReconnected { shell_gen, result });
            }
            HostEffect::SyncTray(shell_gen) => {
                if let Some(tray) = &mut self.tray
                    && let Err(error) = tray.sync_shell(shell_gen)
                {
                    pending.push_back(HostEvent::TraySyncFailed {
                        shell_gen,
                        error: error.to_string(),
                    });
                }
            }
            HostEffect::SwitchDesktop(target) => {
                let switched = self.switch_desktop(target);
                if !matches!(switched, Ok(true)) {
                    pending.push_back(HostEvent::DesktopSwitchSkipped);
                }
                switched?;
                self.observe_focus(None, pending)?;
            }
            HostEffect::ObserveFocus => self.observe_focus(None, pending)?,
            HostEffect::ActivateRail(identity) => self.activate_rail(identity, pending)?,
            HostEffect::ProbeRail {
                session_gen,
                shell_gen,
                window_token,
            } => {
                self.probe_rail(session_gen, shell_gen, &window_token, pending)?;
            }
            HostEffect::ReleaseRail => self.release_rail(),
            HostEffect::RefreshMonitor(ticket) => {
                let monitor = query_primary_monitor()?;
                pending.push_back(HostEvent::MonitorRefreshed { ticket, monitor });
                if let Some(tray) = &mut self.tray {
                    tray.refresh_dpi()?;
                }
            }
            HostEffect::PlaceWindows(monitor) => self.place_windows(monitor)?,
            HostEffect::ReadRailGeometry {
                identity,
                tag,
                shell_gen,
            } => {
                if let Some(rail) = self
                    .hosted
                    .as_ref()
                    .filter(|rail| rail.identity == identity)
                    && let Some(presentation) = &rail.presentation
                {
                    if NativeWindow::from_identity(identity).is_alive() {
                        pending.push_back(HostEvent::RailGeometry {
                            session_gen: tag.session_gen,
                            shell_gen,
                            display_rev: tag.display_rev,
                            identity,
                            matches: presentation.borderless_matches(geometry(&self.monitor)?)?,
                        });
                    } else {
                        pending.push_back(HostEvent::RailLost {
                            session_gen: tag.session_gen,
                            identity,
                        });
                    }
                }
            }
            HostEffect::CorrectRailGeometry(identity) => {
                if let Some(rail) = self
                    .hosted
                    .as_ref()
                    .filter(|rail| rail.identity == identity)
                    && let Some(presentation) = &rail.presentation
                {
                    presentation.correct_borderless(geometry(&self.monitor)?)?;
                }
            }
            HostEffect::SweepWindows => self.sweep_windows()?,
            HostEffect::SetKeyboard(capture) => self.set_keyboard(capture, pending)?,
            HostEffect::RenderTray(menu) => {
                if let Some(tray) = &mut self.tray {
                    tray.update_menu(menu)?;
                }
            }
            HostEffect::RenderSplash(splash) => self.render_splash(splash)?,
            HostEffect::Open(path) => self.open_path(path)?,
            HostEffect::LaunchWizard => self.launch_wizard(pending)?,
            HostEffect::TerminateDistro(target) => self.terminate_distro(target, pending),
            HostEffect::Warn(message) => tracing::warn!("{message}"),
            HostEffect::FinishExit => self.begin_exit(pending),
        }
        Ok(())
    }

    fn report_error(&mut self, error: RuntimeError, pending: &mut VecDeque<HostEvent>) {
        if matches!(&error, RuntimeError::Desktop(error) if error.is_rpc_disconnected())
            && self.connected
        {
            pending.push_front(HostEvent::ComDisconnected);
        }
        tracing::warn!(%error, "Host operation failed");
    }

    fn initialize_desktop(&mut self) -> Result<Focus, RuntimeError> {
        let focus = self.read_focus()?;
        if self.last_windows.is_none() {
            let desktops = self.adapter.list_desktops()?;
            if let Some(fallback) = self.fallback(&desktops) {
                self.remember_windows(fallback);
            }
        }
        Ok(focus)
    }

    fn reconnect(&mut self, pending: &mut VecDeque<HostEvent>) -> Result<Focus, RuntimeError> {
        self.adapter.reconnect()?;
        // The adapter releases its subscription when the COM connection is
        // dropped. Reuse the existing subscription across retries within it.
        if !self
            .desktop_events
            .borrow()
            .subscribed(self.adapter.shell_generation())
        {
            subscribe(&self.adapter, &self.desktop_events)?;
        }
        self.refresh_managed()?;
        let focus = self.initialize_desktop()?;
        if let Some(rail) = &self.hosted {
            if NativeWindow::from_identity(rail.identity).is_alive() {
                self.move_to_managed(rail.identity.handle)?;
                if let Some(presentation) = &rail.presentation {
                    presentation.correct_borderless(geometry(&self.monitor)?)?;
                }
            } else {
                pending.push_back(HostEvent::RailLost {
                    session_gen: self.coordinator.session_gen(),
                    identity: rail.identity,
                });
            }
        }
        self.connected = true;
        Ok(focus)
    }

    fn refresh_managed(&mut self) -> Result<(), RuntimeError> {
        let managed = ensure_desktop(
            &self.adapter,
            &self.disk,
            &mut self.state,
            &self.config.virtual_desktop.name,
        )?;
        if self.managed != managed {
            drop(self.splash.take());
            self.managed = managed;
            self.exclusivity = ExclusivityEngine::new(&self.config.virtual_desktop, managed);
            if let Some(rail) = &self.hosted {
                self.exclusivity.track_hosted_window(rail.identity);
            }
        }
        Ok(())
    }

    fn read_desktop_events(
        &mut self,
        epoch: u64,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        self.adapter.dispatch_notifications_for(epoch)?;
        let notifications = self.desktop_events.borrow_mut().drain();
        let mut changed = false;
        let mut destroyed = false;
        for event in notifications {
            match event {
                VirtualDesktopEvent::CurrentChanged { previous, current } => {
                    self.remember_windows(previous);
                    self.remember_windows(current);
                    changed = true;
                }
                VirtualDesktopEvent::Destroyed { target, fallback } => {
                    destroyed |= target == self.managed;
                    if self.last_windows == Some(target) {
                        self.last_windows = None;
                    }
                    self.remember_windows(fallback);
                    changed = true;
                }
                _ => {}
            }
        }
        if destroyed {
            self.refresh_managed()?;
            if let Some(rail) = &self.hosted
                && NativeWindow::from_identity(rail.identity).is_alive()
            {
                self.move_to_managed(rail.identity.handle)?;
            }
        }
        if changed {
            self.observe_focus(None, pending)?;
        }
        Ok(())
    }

    fn read_focus(&mut self) -> Result<Focus, VDeskError> {
        let current = self.adapter.current_desktop()?;
        self.remember_windows(current);
        // SAFETY: This STA queries an opaque HWND by value with the Win32
        // ABI. The handle is only compared with verified window identities.
        let foreground = unsafe { GetForegroundWindow() };
        Ok(Focus {
            linux_desktop_active: current == self.managed,
            foreground: (!foreground.is_invalid()).then(|| foreground.into()),
        })
    }

    fn observe_focus(
        &mut self,
        reported: Option<WindowHandle>,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        if !self.connected {
            return Ok(());
        }
        let session_gen = self.coordinator.session_gen();
        if let Some(rail) = &self.hosted
            && !NativeWindow::from_identity(rail.identity).is_alive()
        {
            pending.push_back(HostEvent::RailLost {
                session_gen,
                identity: rail.identity,
            });
        }
        let actual = self.read_focus()?;
        pending.push_back(HostEvent::FocusObserved {
            session_gen,
            shell_gen: self.coordinator.shell_gen(),
            reported,
            actual,
        });
        if !actual.linux_desktop_active {
            self.unset_keyboard()?;
        }
        Ok(())
    }

    fn activate_rail(
        &mut self,
        identity: WindowIdentity,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        if !self.connected
            || self
                .hosted
                .as_ref()
                .is_none_or(|rail| rail.identity != identity)
        {
            return Ok(());
        }
        let activation = if self.adapter.current_desktop()? == self.managed {
            NativeWindow::from_identity(identity).activate_from_shell_or_host(self.state.host_pid)
        } else {
            Ok(())
        };
        self.observe_focus(None, pending)?;
        activation.map_err(Into::into)
    }

    fn read_window_events(
        &mut self,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        let Some(hooks) = &self.hooks else {
            return Ok(());
        };
        let batch = hooks.drain();
        let hosted = self.hosted.as_ref().map(|rail| rail.identity);
        let session_gen = self.coordinator.session_gen();
        if batch.overflowed {
            self.exclusivity.clear_window_tracking();
            if let Some(identity) = hosted {
                self.exclusivity.track_hosted_window(identity);
                self.observe_focus(None, pending)?;
            }
        }
        let mut activity = batch.overflowed;
        for event in batch.events {
            match event.kind {
                WinEventKind::Destroyed => {
                    self.exclusivity.forget_window(event.hwnd);
                    if let Some(identity) = hosted.filter(|identity| identity.handle == event.hwnd)
                    {
                        if NativeWindow::from_identity(identity).is_alive() {
                            self.exclusivity.track_hosted_window(identity);
                        } else {
                            pending.push_back(HostEvent::RailLost {
                                session_gen,
                                identity,
                            });
                        }
                    }
                }
                WinEventKind::LocationChanged => {
                    if let Some(identity) = hosted.filter(|identity| identity.handle == event.hwnd)
                    {
                        pending.push_back(HostEvent::RailMoved {
                            session_gen,
                            identity,
                        });
                    }
                }
                WinEventKind::Foreground => {
                    if hosted.is_some() {
                        self.observe_focus(Some(event.hwnd), pending)?;
                    }
                    activity = true;
                }
                _ => activity = true,
            }
        }
        if activity && self.coordinator.session_gen() != 0 {
            pending.push_back(HostEvent::WindowActivity);
        }
        Ok(())
    }

    fn probe_rail(
        &mut self,
        session_gen: u64,
        shell_gen: u64,
        token: &str,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        if self.hosted.is_some() || !self.connected {
            return Ok(());
        }
        let Some(criteria) = RailWindowCriteria::for_distro(token, &self.config.wsl.distro) else {
            return Ok(());
        };
        if let Some(hooks) = &self.hooks {
            hooks.set_capture_active(true);
        }
        for hwnd in visible_window_handles()?
            .into_iter()
            .filter(|&hwnd| is_rail_class(hwnd))
        {
            let Ok(window) = NativeWindow::from_handle(hwnd) else {
                continue;
            };
            let Ok(Some(identity)) = window.capture_candidate(&criteria) else {
                continue;
            };
            let presentation = if self.config.display.borderless_fullscreen {
                Some(window.presentation()?)
            } else {
                None
            };
            self.move_to_managed(hwnd)?;
            if let Some(presentation) = &presentation
                && let Err(error) = presentation.set_borderless(geometry(&self.monitor)?)
            {
                drop(presentation.restore());
                return Err(error.into());
            }
            self.exclusivity.track_hosted_window(identity);
            self.last_rail = Some(identity);
            self.hosted = Some(HostedRail {
                identity,
                presentation,
            });
            if let Some(hooks) = &self.hooks {
                hooks.set_hosted_rail(Some(hwnd));
                hooks.set_capture_active(false);
            }
            pending.push_back(HostEvent::RailCaptured {
                session_gen,
                shell_gen,
                window_token: token.into(),
                identity,
            });
            tracing::info!(session_gen, ?hwnd, "Captured Plasma RAIL window");
            break;
        }
        Ok(())
    }

    fn release_rail(&mut self) {
        if let Some(hooks) = &self.hooks {
            hooks.set_hosted_rail(None);
            hooks.set_capture_active(false);
        }
        if let Some(rail) = self.hosted.take() {
            self.exclusivity.forget_window(rail.identity.handle);
            if let Some(presentation) = rail.presentation
                && NativeWindow::from_identity(rail.identity).is_alive()
                && let Err(error) = presentation.restore()
            {
                tracing::warn!(%error, "Could not restore RAIL window presentation");
            }
        }
    }

    fn sync_rail_topmost(&self) -> Result<(), RuntimeError> {
        let Some(rail) = &self.hosted else {
            return Ok(());
        };
        let Some(presentation) = &rail.presentation else {
            return Ok(());
        };
        let target = NativeWindow::from_identity(rail.identity);
        let topmost = self.coordinator.foreground_rail() == Some(rail.identity)
            && target.is_foreground()
            && self.adapter.current_desktop()? == self.managed
            && target.is_cloaked().is_ok_and(|cloaked| !cloaked);
        if presentation.is_foreground_topmost() != topmost && target.is_alive() {
            presentation.set_foreground_topmost(topmost)?;
            tracing::debug!(hwnd = ?rail.identity.handle, topmost, "Changed RAIL z-order");
        }
        Ok(())
    }

    fn move_to_managed(&self, hwnd: WindowHandle) -> Result<(), VDeskError> {
        if self.adapter.get_window_desktop(hwnd)? != Some(self.managed) {
            self.adapter.move_window_to_desktop(hwnd, self.managed)?;
        }
        Ok(())
    }

    fn place_windows(&mut self, monitor: MonitorMetrics) -> Result<(), RuntimeError> {
        let geometry = geometry(&monitor)?;
        self.monitor = monitor;
        if let Some(splash) = &mut self.splash {
            splash.set_geometry(geometry)?;
        }
        if let Some(presentation) = self
            .hosted
            .as_ref()
            .and_then(|rail| rail.presentation.as_ref())
        {
            presentation.correct_borderless(geometry)?;
        }
        Ok(())
    }

    fn render_splash(&mut self, splash: SplashPresentation) -> Result<(), RuntimeError> {
        if !splash.visible {
            if let Some(window) = &mut self.splash {
                window.set_exposure(false, splash.covered)?;
                window.set_visible(false)?;
            }
            if !splash.covered {
                drop(self.splash.take());
            }
            return Ok(());
        }
        // Explorer has no IApplicationView for a hidden tool window. Create
        // and show the backdrop only when its intended desktop is current.
        if !self.connected || self.adapter.current_desktop()? != self.managed {
            drop(self.splash.take());
            return Ok(());
        }
        if self.splash.is_none() {
            self.splash = Some(NativeSplash::new(&self.pump, geometry(&self.monitor)?)?);
        }
        if let Some(window) = &mut self.splash {
            window.render(&splash.view)?;
            window.set_exposure(true, false)?;
            window.set_visible(true)?;
        }
        Ok(())
    }

    fn set_keyboard(
        &mut self,
        capture: Option<KeyboardCapture>,
        pending: &mut VecDeque<HostEvent>,
    ) -> Result<(), RuntimeError> {
        let Some(capture) = capture else {
            return Ok(self.unset_keyboard()?);
        };
        if !self.connected {
            return Ok(());
        }
        if self.keyboard.is_none() && !self.read_focus()?.linux_desktop_active {
            return self.observe_focus(None, pending);
        }
        let target = capture
            .rail
            .map(NativeWindow::from_identity)
            .filter(|target| target.is_foreground() && target.is_alive());
        let result = if let Some((mounted, hook)) = &mut self.keyboard {
            *mounted = capture;
            hook.set_target(target, capture.input)
        } else {
            let wake = self.publisher.wake.clone();
            let delay_super_down = true;
            let arbiter = KeyboardArbiter::for_session(
                self.config.input.clone(),
                capture.input,
                delay_super_down,
            );
            KeyboardHook::install(target, arbiter, move || {
                drop(wake.post(WakeKind::HookAction))
            })
            .map(|hook| {
                tracing::info!(
                    rail = ?target.map(|target| target.handle),
                    alt_tab = ?capture.input.alt_tab,
                    super_key = ?capture.input.super_key,
                    delay_super_down,
                    "KeyboardHook installed"
                );
                self.keyboard = Some((capture, hook));
            })
        };
        if capture.rail.is_some() && (target.is_none() || result.is_err()) {
            pending.push_back(HostEvent::KeyboardLost(capture));
        }
        result.map_err(Into::into)
    }

    fn unset_keyboard(&mut self) -> Result<(), NativeError> {
        if let Some((_, mut hook)) = self.keyboard.take()
            && hook.is_installed()
        {
            hook.uninstall()?;
            tracing::info!("KeyboardHook uninstalled");
        }
        Ok(())
    }

    fn read_key_actions(&mut self, pending: &mut VecDeque<HostEvent>) -> Result<(), RuntimeError> {
        let Some((capture, hook)) = &mut self.keyboard else {
            return Ok(());
        };
        let capture = *capture;
        let updates = hook.updates();
        if !self.connected || updates.is_empty() {
            return Ok(());
        }
        let focus = self.read_focus()?;
        if !focus.linux_desktop_active {
            return self.observe_focus(None, pending);
        }
        let rail_foreground = capture
            .rail
            .is_some_and(|rail| focus.foreground == Some(rail.handle));
        let mut capture_failed = false;
        for update in updates {
            match update {
                HookUpdate::Action(action)
                    if rail_foreground
                        || matches!(
                            action,
                            KeyAction::EmergencyEscape | KeyAction::ReturnToWindows
                        ) =>
                {
                    pending.push_back(HostEvent::KeyAction { capture, action });
                }
                HookUpdate::Failed(error) => {
                    capture_failed = true;
                    tracing::warn!(%error, "Keyboard takeover released");
                }
                _ => {}
            }
        }
        if capture.rail.is_some() && (!rail_foreground || capture_failed) {
            pending.push_back(HostEvent::KeyboardLost(capture));
        }
        Ok(())
    }

    fn switch_desktop(&mut self, target: DesktopSwitch) -> Result<bool, VDeskError> {
        let current = self.adapter.current_desktop()?;
        self.remember_windows(current);
        let target = match target {
            DesktopSwitch::Linux => Some(self.managed),
            DesktopSwitch::Toggle if current != self.managed => Some(self.managed),
            DesktopSwitch::Toggle | DesktopSwitch::Windows if current == self.managed => {
                self.fallback(&self.adapter.list_desktops()?)
            }
            DesktopSwitch::Adjacent(direction) => {
                self.adapter.get_adjacent_desktop(current, direction)?
            }
            _ => None,
        };
        if let Some(target) = target.filter(|&target| target != current) {
            self.adapter.switch_desktop(target)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn remember_windows(&mut self, desktop: DesktopId) {
        if desktop != self.managed {
            self.last_windows = Some(desktop);
            self.exclusivity.observe_desktop(desktop);
        }
    }

    fn fallback(&self, desktops: &[DesktopInfo]) -> Option<DesktopId> {
        self.last_windows
            .filter(|&id| id != self.managed && desktops.iter().any(|desktop| desktop.id == id))
            .or_else(|| {
                desktops
                    .iter()
                    .find(|desktop| desktop.id != self.managed)
                    .map(|desktop| desktop.id)
            })
    }

    fn sweep_windows(&mut self) -> Result<(), RuntimeError> {
        if !self.read_focus()?.linux_desktop_active {
            return Ok(());
        }
        let Some(fallback) = self.fallback(&self.adapter.list_desktops()?) else {
            return Ok(());
        };
        self.remember_windows(fallback);
        let criteria = self
            .state
            .active_window_token
            .as_deref()
            .and_then(|token| RailWindowCriteria::for_distro(token, &self.config.wsl.distro));
        for hwnd in visible_window_handles()? {
            let Some(native) = NativeCandidate::inspect(hwnd).unwrap_or_else(|error| {
                tracing::debug!(%error, ?hwnd, "Could not inspect window for exclusivity");
                None
            }) else {
                continue;
            };
            let candidate = native.candidate();
            if self.exclusivity.filter_attributes(candidate).is_some()
                || ExclusivityEngine::filter_pin_status(self.adapter.pin_status(hwnd)?).is_some()
                || self
                    .exclusivity
                    .filter_whitelist(candidate.process_image)
                    .is_some()
            {
                continue;
            }
            if candidate.class_name == "RAIL_WINDOW"
                && let Some(criteria) = &criteria
                && NativeWindow::from_identity(candidate.identity)
                    .capture_candidate(criteria)
                    .is_ok_and(|window| window.is_some())
            {
                continue;
            }
            let desktop = self.adapter.get_window_desktop(hwnd)?;
            let ExclusivityDecision::Bounce(request) =
                self.exclusivity
                    .prepare_bounce(candidate.identity, desktop, Instant::now())
            else {
                continue;
            };
            let result = request.execute(&self.adapter);
            self.exclusivity.finish_bounce(request, Instant::now());
            match result {
                Ok(()) => {}
                Err(BounceError::Desktop(error)) if error.is_rpc_disconnected() => {
                    return Err(error.into());
                }
                Err(error) => {
                    tracing::debug!(%error, ?hwnd, "Could not return window to the Windows desktop")
                }
            }
        }
        Ok(())
    }

    fn arm_timer(&mut self, ticket: TimerTicket, deadline: Instant) -> Result<(), RuntimeError> {
        if let Some(id) = native_timer(ticket.kind) {
            self.pump.set_timer(
                id,
                deadline.saturating_duration_since(Instant::now()),
                TimerMode::Once,
            )?;
            self.timers[id as usize] = Some(ticket);
        } else {
            self.disk.send(DiskJob::Heartbeat(Some((
                ticket,
                deadline,
                self.publisher.clone(),
            ))))?;
        }
        Ok(())
    }

    fn cancel_timer(&mut self, kind: TimerKind) -> Result<(), RuntimeError> {
        if let Some(id) = native_timer(kind) {
            self.timers[id as usize] = None;
            self.pump.kill_timer(id)?;
        } else {
            self.disk.send(DiskJob::Heartbeat(None))?;
        }
        Ok(())
    }

    fn sync_bundle(&self, session_gen: u64, target: WslTarget, pending: &mut VecDeque<HostEvent>) {
        let publisher = self.publisher.clone();
        let job =
            thread::Builder::new()
                .name("wsldesk-deployer".into())
                .spawn(move || {
                    let result = BundleDeployer::new().sync(&target).map(|outcome| {
                tracing::info!(?outcome, %target.distro, "WSL agent bundle synchronized");
            }).map_err(deploy_details);
                    publisher.publish(Background::Host(HostEvent::BundleSynced {
                        session_gen,
                        result,
                    }));
                });
        if let Err(error) = job {
            pending.push_back(HostEvent::BundleSynced {
                session_gen,
                result: Err(diagnostic(format!(
                    "Could not start bundle worker: {error}"
                ))),
            });
        }
    }

    fn send_worker(&mut self, command: WorkerCommand, pending: &mut VecDeque<HostEvent>) {
        let tag = command.tag;
        if self.transport.is_none() && matches!(command.kind, WorkerCommandKind::Connect { .. }) {
            let wake = self.publisher.wake.clone();
            match TransportWorker::spawn(Some(Box::new(move || {
                drop(wake.post(WakeKind::WorkerEvent))
            }))) {
                Ok(worker) => self.transport = Some(worker),
                Err(error) => {
                    pending.push_back(transport_failed(tag, error.to_string()));
                    return;
                }
            }
        }
        if self
            .transport
            .as_ref()
            .is_none_or(|worker| worker.send(command).is_err())
        {
            drop(self.transport.take());
            pending.push_back(transport_failed(
                tag,
                "WSL supervisor is unavailable".into(),
            ));
        }
    }

    fn launch_wizard(&mut self, pending: &mut VecDeque<HostEvent>) -> Result<(), RuntimeError> {
        if self.wizard_pending {
            return Ok(());
        }
        let wizard = prepare_wizard(WslTarget::from(&self.config.wsl), || {
            self.switch_desktop(DesktopSwitch::Windows).map(|_| ())
        })
        .map_err(|error| match error {
            SetupUiError::SwitchDesktop(error) => RuntimeError::Desktop(error),
            error => io::Error::other(error).into(),
        })?;
        self.observe_focus(None, pending)?;
        let publisher = self.publisher.clone();
        thread::Builder::new()
            .name("wsldesk-wizard".into())
            .spawn(move || {
                if let Err(error) = wizard.launch(&BundleDeployer::new()) {
                    tracing::warn!(%error, "Could not launch setup wizard");
                }
                publisher.publish(Background::WizardDone);
            })?;
        self.wizard_pending = true;
        Ok(())
    }

    fn open_path(&self, what: OpenPath) -> io::Result<()> {
        let path = match what {
            OpenPath::Logs => self.logs_dir.clone(),
            OpenPath::Config => self.config_file.clone(),
        };
        thread::Builder::new()
            .name("wsldesk-open".into())
            .spawn(move || {
                let result = match what {
                    OpenPath::Logs => Command::new("explorer.exe").arg(&path).spawn().map(drop),
                    OpenPath::Config => open_config(&path),
                };
                if let Err(error) = result {
                    tracing::warn!(%error, path = %path.display(), "Could not open path");
                }
            })?;
        Ok(())
    }

    fn terminate_distro(&self, target: WslTarget, pending: &mut VecDeque<HostEvent>) {
        let publisher = self.publisher.clone();
        let job = thread::Builder::new().name("wsldesk-terminate".into()).spawn(move || {
            if let Err(error) = terminate_distro(&target) {
                tracing::warn!(%error, %target.distro, "Could not terminate the configured WSL distro");
            }
            publisher.publish(Background::Host(HostEvent::DistroTerminated));
        });
        if let Err(error) = job {
            tracing::warn!(%error, "Could not start WSL termination worker");
            pending.push_back(HostEvent::DistroTerminated);
        }
    }

    fn begin_exit(&mut self, pending: &mut VecDeque<HostEvent>) {
        self.exiting = true;
        self.stop_clipboard();
        if let Err(error) = self.set_keyboard(None, pending) {
            tracing::warn!(%error, "Could not release the keyboard hook");
        }
        drop(self.hooks.take());
        self.release_rail();
        drop(self.splash.take());
        drop(self.tray.take());
        if let Err(error) = self
            .disk
            .send(DiskJob::ExitOwnership(self.publisher.clone()))
        {
            tracing::warn!(%error, "Could not verify desktop ownership on exit");
            if let Err(error) = self.clean_desktop(None) {
                tracing::warn!(%error, "Could not return to the Windows desktop");
            }
            self.exit_verified = true;
        }
    }

    fn stop_clipboard(&mut self) {
        if let Some(ActiveClipboard { listener, bridge }) = self.clipboard.take() {
            drop(listener);
            self.clipboard_workers
                .retain(|worker| !worker.is_finished());
            self.clipboard_workers.push(bridge.stop());
        }
    }

    fn clean_desktop(&mut self, saved: Option<&RuntimeState>) -> Result<(), RuntimeError> {
        if !self.connected {
            tracing::info!(desktop = %self.managed, "Retaining the managed desktop while Explorer is unavailable");
            return Ok(());
        }
        let desktops = self.adapter.list_desktops()?;
        if !desktops.iter().any(|desktop| desktop.id == self.managed) {
            return self.clear_desktop();
        }
        let Some(fallback) = self.fallback(&desktops) else {
            tracing::info!("Retaining the managed desktop because no Windows fallback exists");
            return Ok(());
        };
        let cleanup = self.config.virtual_desktop.cleanup_on_exit;
        let owned = cleanup && can_remove_desktop(saved, &desktops, self.managed, fallback, false);
        let on_managed = self.adapter.current_desktop()? == self.managed;
        // Explorer cloaks normal windows on the desktop being left. Preserve
        // the observation of any visible user window before that transition.
        let had_user_windows = owned && on_managed && self.has_third_party_windows()?;
        if on_managed {
            self.adapter.switch_desktop(fallback)?;
        }
        if !cleanup {
            return Ok(());
        }
        let settled = owned && self.wait_for_desktop_exit()?;
        let has_user_windows = had_user_windows || (settled && self.has_third_party_windows()?);
        if !settled || has_user_windows {
            tracing::info!(desktop = %self.managed, owned, settled, has_user_windows, "Retaining the managed desktop on exit");
            return Ok(());
        }
        self.adapter.remove_desktop(self.managed, fallback)?;
        tracing::info!(desktop = %self.managed, "Removed empty managed desktop");
        self.clear_desktop()
    }

    fn clear_desktop(&mut self) -> Result<(), RuntimeError> {
        self.state.linux_desktop_id = None;
        self.state.linux_desktop_name = None;
        self.disk.save(&mut self.state)?;
        Ok(())
    }

    fn has_third_party_windows(&self) -> Result<bool, RuntimeError> {
        for hwnd in visible_window_handles()? {
            if self.is_own_rail(hwnd)
                || NativeWindow::attributes(hwnd).is_ok_and(|attr| attr.cloaked)
            {
                continue;
            }
            let mut pid = 0;
            // SAFETY: The Win32 ABI receives an opaque HWND and the STA's
            // live writable DWORD. A destroyed window returns no owner.
            unsafe { GetWindowThreadProcessId(hwnd.into(), Some(&mut pid)) };
            if pid != 0
                && pid != self.state.host_pid
                && self.adapter.get_window_desktop(hwnd)? == Some(self.managed)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_own_rail(&self, hwnd: WindowHandle) -> bool {
        if self
            .last_rail
            .is_some_and(|last| last.handle == hwnd && NativeWindow::from_identity(last).is_alive())
        {
            return true;
        }
        is_rail_class(hwnd)
            && NativeWindow::from_handle(hwnd)
                .and_then(NativeWindow::title)
                .is_ok_and(|title| title.starts_with("WSLDESK_HOST::"))
    }

    fn has_departing_rail(&self) -> Result<bool, RuntimeError> {
        let mut windows: Vec<WindowHandle> = Vec::new();
        // SAFETY: EnumWindows calls the system-ABI enumerator synchronously
        // on this STA; its LPARAM uniquely borrows the Vec until it returns.
        unsafe { EnumWindows(Some(collect_top_level), LPARAM(&raw mut windows as isize)) }
            .map_err(io::Error::other)?;
        for hwnd in windows.into_iter().filter(|&hwnd| self.is_own_rail(hwnd)) {
            if self.adapter.get_window_desktop(hwnd)? == Some(self.managed) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn wait_for_desktop_exit(&self) -> Result<bool, RuntimeError> {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(1500);
        loop {
            if self.adapter.current_desktop()? != self.managed && !self.has_departing_rail()? {
                tracing::debug!(
                    wait_ms = start.elapsed().as_millis(),
                    "Desktop switch and RAIL teardown settled"
                );
                return Ok(true);
            }
            let next = (Instant::now() + Duration::from_millis(50)).min(deadline);
            while Instant::now() < next {
                if !self
                    .pump
                    .step(next.saturating_duration_since(Instant::now()))?
                {
                    return Ok(false);
                }
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
        }
    }
}

impl Drop for StaHost {
    fn drop(&mut self) {
        self.stop_clipboard();
        if let Err(error) = self.unset_keyboard() {
            tracing::warn!(%error, "Could not release the keyboard hook");
        }
        drop(self.hooks.take());
        self.release_rail();
        drop(self.splash.take());
        drop(self.tray.take());
        self.adapter.disconnect();
    }
}

fn ensure_desktop(
    adapter: &BuildAdapter,
    disk: &StateWorker,
    state: &mut RuntimeState,
    name: &str,
) -> Result<DesktopId, RuntimeError> {
    let desktops = adapter.list_desktops()?;
    let existing = owned_desktop(Some(state), &desktops)
        .and_then(|id| desktops.into_iter().find(|desktop| desktop.id == id));
    let desktop = match existing {
        Some(desktop) => desktop,
        None => adapter.create_desktop()?,
    };
    state.linux_desktop_id = Some(desktop.id.to_string());
    state.linux_desktop_name = Some(name.into());
    disk.save(state)?;
    if desktop.name != name {
        adapter.set_desktop_name(desktop.id, name)?;
    }
    Ok(desktop.id)
}

#[derive(Default)]
struct DesktopEventQueue {
    subscription_epoch: Option<u64>,
    events: VecDeque<VirtualDesktopEvent>,
}

impl DesktopEventQueue {
    fn subscribed(&self, epoch: u64) -> bool {
        self.subscription_epoch == Some(epoch)
    }

    fn clear(&mut self) {
        self.subscription_epoch = None;
        self.events.clear();
    }

    fn drain(&mut self) -> VecDeque<VirtualDesktopEvent> {
        std::mem::take(&mut self.events)
    }
}

type DesktopEvents = Rc<RefCell<DesktopEventQueue>>;

fn subscribe(adapter: &BuildAdapter, queue: &DesktopEvents) -> Result<(), VDeskError> {
    let consumer = queue.clone();
    let cookie = adapter.subscribe_notifications(Box::new(move |event| {
        let mut queue = consumer.borrow_mut();
        if queue.events.len() == 64 {
            queue.events.pop_front();
        }
        queue.events.push_back(event);
    }))?;
    queue.borrow_mut().subscription_epoch = Some(cookie.1);
    Ok(())
}

unsafe extern "system" fn collect_top_level(hwnd: HWND, data: LPARAM) -> BOOL {
    // SAFETY: EnumWindows passes this exact LPARAM back on the calling STA.
    // Its Vec is exclusively borrowed for the synchronous system-ABI call.
    unsafe { (*(data.0 as *mut Vec<WindowHandle>)).push(hwnd.into()) };
    BOOL(1)
}

fn is_rail_class(hwnd: WindowHandle) -> bool {
    let mut class = [0_u16; 16];
    // SAFETY: GetClassNameW uses the Win32 ABI and the supplied slice is
    // writable and live for this synchronous query on the STA.
    let len = unsafe { GetClassNameW(hwnd.into(), &mut class) };
    len == 11 && class[..11].iter().copied().eq("RAIL_WINDOW".encode_utf16())
}

fn geometry(monitor: &MonitorMetrics) -> Result<WindowGeometry, NativeError> {
    borderless_fullscreen_geometry(monitor).ok_or(NativeError::InvalidGeometry("primary monitor"))
}

fn native_timer(kind: TimerKind) -> Option<TimerId> {
    Some(match kind {
        TimerKind::GeometryDebounce => TimerId::GeometryDebounce,
        TimerKind::CaptureRescan => TimerId::CaptureRescan,
        TimerKind::RecoveryRetry => TimerId::RecoveryRetry,
        TimerKind::ExplorerReconnect => TimerId::ExplorerReconnect,
        TimerKind::TrayRetry => TimerId::TrayRetry,
        TimerKind::DisplayDebounce => TimerId::DisplayDebounce,
        TimerKind::ExclusivitySweep => TimerId::ExclusivitySweep,
        TimerKind::Heartbeat => return None,
    })
}

fn transport_failed(tag: crate::transport::WorkerTag, message: String) -> HostEvent {
    HostEvent::Worker(WorkerEvent {
        tag,
        kind: WorkerEventKind::Failed(TransportFailure {
            kind: TransportFailureKind::Spawn,
            message,
            stderr_tail: Vec::new(),
        }),
    })
}

fn diagnostic(summary: String) -> SplashErrorDetails {
    SplashErrorDetails {
        summary,
        details: Vec::new(),
        checks: Vec::new(),
    }
}

fn deploy_details(error: DeployError) -> SplashErrorDetails {
    let summary = error.to_string();
    let details = match error {
        DeployError::RootEuid => Vec::new(),
        DeployError::TimedOut { stderr_tail }
        | DeployError::Io { stderr_tail, .. }
        | DeployError::Receiver { stderr_tail, .. } => stderr_tail,
    };
    SplashErrorDetails {
        summary,
        details,
        checks: Vec::new(),
    }
}

fn open_config(path: &std::path::Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(render_default_toml().map_err(io::Error::other)?.as_bytes())?
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    Command::new("notepad.exe").arg(path).spawn()?;
    Ok(())
}

fn terminate_distro(target: &WslTarget) -> io::Result<()> {
    let mut child = Command::new("wsl.exe")
        .args(["--terminate", &target.distro])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(status.to_string()))
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "wsl --terminate timed out",
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Clone)]
struct Publisher {
    sender: Sender<Background>,
    wake: WakeSender,
}

impl Publisher {
    fn publish(&self, event: Background) {
        if self.sender.send(event).is_ok() {
            drop(self.wake.post(WakeKind::WorkerEvent));
        }
    }
}

enum Background {
    Host(HostEvent),
    ExitOwnership(io::Result<Option<RuntimeState>>),
    WizardDone,
}

type HeartbeatTimer = (TimerTicket, Instant, Publisher);

enum DiskJob {
    Save(RuntimeState),
    Heartbeat(Option<HeartbeatTimer>),
    ExitOwnership(Publisher),
}

struct StateWorker {
    jobs: Option<Sender<DiskJob>>,
    thread: Option<JoinHandle<()>>,
}

impl StateWorker {
    fn open(path: PathBuf) -> io::Result<(Self, Option<RuntimeState>)> {
        let (jobs, receiver) = mpsc::channel();
        let (ready, saved) = mpsc::sync_channel(1);
        let thread = thread::Builder::new().name("wsldesk-state".into()).spawn(move || {
            let mut store = match StateStore::open(path) {
                Ok((store, saved)) => {
                    if ready.send(Ok(saved)).is_err() {
                        return;
                    }
                    store
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let mut heartbeat: Option<HeartbeatTimer> = None;
            loop {
                let job = if let Some((ticket, deadline, publisher)) = &heartbeat {
                    match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(job) => job,
                        Err(RecvTimeoutError::Timeout) => {
                            publisher.publish(Background::Host(HostEvent::Timer(*ticket)));
                            heartbeat = None;
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                } else if let Ok(job) = receiver.recv() {
                    job
                } else {
                    break;
                };
                match job {
                    DiskJob::Save(state) => {
                        if let Err(error) = store.save(&state) {
                            tracing::error!(%error, revision = state.revision, "Could not persist runtime state");
                        }
                    }
                    DiskJob::Heartbeat(timer) => heartbeat = timer,
                    DiskJob::ExitOwnership(publisher) => publisher.publish(Background::ExitOwnership(store.load())),
                }
            }
        })?;
        let saved = saved.recv().map_err(io::Error::other)??;
        Ok((
            Self {
                jobs: Some(jobs),
                thread: Some(thread),
            },
            saved,
        ))
    }

    fn send(&self, job: DiskJob) -> io::Result<()> {
        let unavailable = || io::Error::other("runtime state worker is unavailable");
        self.jobs
            .as_ref()
            .ok_or_else(unavailable)?
            .send(job)
            .map_err(|_| unavailable())
    }

    fn save(&self, state: &mut RuntimeState) -> io::Result<()> {
        state.revision = state
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("runtime state revision exhausted"))?;
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        state.updated_at_unix_ms = u64::try_from(millis).unwrap_or(u64::MAX);
        self.send(DiskJob::Save(state.clone()))
    }

    fn take_thread(&mut self) -> Option<JoinHandle<()>> {
        drop(self.jobs.take());
        self.thread.take()
    }
}
