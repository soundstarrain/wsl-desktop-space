#[cfg(any(windows, test))]
use std::cell::Cell;
#[cfg(windows)]
use std::cell::RefCell;
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[cfg(windows)]
mod native;
#[cfg(windows)]
mod win11_22621;

#[cfg(windows)]
pub use native::ComStaGuard;

pub type Result<T> = std::result::Result<T, VDeskError>;
pub type NotificationCallback = Box<dyn Fn(VirtualDesktopEvent)>;
/// Posts a wakeup tagged with the Explorer generation. Called on the owner STA.
pub type NotificationWake = Rc<dyn Fn(u64)>;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct DesktopId(pub Uuid);

impl DesktopId {
    pub const fn from_u128(value: u128) -> Self {
        Self(Uuid::from_u128(value))
    }
}

impl fmt::Display for DesktopId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Opaque HWND identity. The value is never dereferenced by the policy layer.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WindowHandle(pub isize);

#[cfg(windows)]
impl From<windows::Win32::Foundation::HWND> for WindowHandle {
    fn from(hwnd: windows::Win32::Foundation::HWND) -> Self {
        Self(hwnd.0 as isize)
    }
}

#[cfg(windows)]
impl From<WindowHandle> for windows::Win32::Foundation::HWND {
    fn from(hwnd: WindowHandle) -> Self {
        Self(hwnd.0 as *mut std::ffi::c_void)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopInfo {
    pub id: DesktopId,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Left,
    Right,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VirtualDesktopEvent {
    CurrentChanged {
        previous: DesktopId,
        current: DesktopId,
    },
    Created(DesktopInfo),
    Destroyed {
        target: DesktopId,
        fallback: DesktopId,
    },
    Renamed(DesktopInfo),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotificationCookie(pub u32, pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinStatus {
    Pinned,
    Unpinned,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ComInterfaceDiagnostic {
    pub name: &'static str,
    pub iid: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OsBuildVersion {
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub ubr: Option<u32>,
}

impl OsBuildVersion {
    #[cfg(windows)]
    pub fn detect() -> Result<Self> {
        native::detect_version()
    }

    #[cfg(not(windows))]
    pub fn detect() -> Result<Self> {
        Err(VDeskError::PlatformUnavailable)
    }
}

impl fmt::Display for OsBuildVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.build)?;
        if let Some(ubr) = self.ubr {
            write!(formatter, ".{ubr}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdapterTier {
    Win11Build22621,
    Win11Build26100,
}

impl fmt::Display for AdapterTier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Win11Build22621 => "Windows 11 22H2/23H2 (build 22621/22631)",
            Self::Win11Build26100 => "Windows 11 24H2+ (build 26100+)",
        })
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum VDeskError {
    #[error("virtual desktops require Windows")]
    PlatformUnavailable,
    #[error("the virtual desktop adapter is disconnected")]
    Disconnected,
    #[error("RtlGetVersion failed with NTSTATUS {0:#010x}")]
    VersionQueryFailed(u32),
    #[error(
        "unsupported Windows build {version}. Supported builds are 22621/22631 (22H2/23H2) and 26100+ (24H2+)"
    )]
    UnsupportedBuild { version: OsBuildVersion },
    #[error(
        "Windows {version} ({tier}) COM virtual desktop support is not yet enabled in this release"
    )]
    AdapterPending {
        version: OsBuildVersion,
        tier: AdapterTier,
    },
    #[error("{operation} failed on Windows {version} with HRESULT {hresult:#010x}")]
    Com {
        version: OsBuildVersion,
        operation: &'static str,
        hresult: u32,
    },
    #[error("{operation} failed on Windows {version} for IID {iid} with HRESULT {hresult:#010x}")]
    ComInterface {
        version: OsBuildVersion,
        operation: &'static str,
        iid: Uuid,
        hresult: u32,
    },
    #[error(
        "creating the desktop failed: {cause}. Removing the new desktop also failed: {cleanup}"
    )]
    CreateCleanup {
        cause: Box<VDeskError>,
        cleanup: Box<VDeskError>,
    },
}

impl VDeskError {
    pub fn is_rpc_disconnected(&self) -> bool {
        match self {
            Self::Com { hresult, .. } | Self::ComInterface { hresult, .. } => matches!(
                hresult,
                0x8007_06BA | 0x8001_0108 | 0x8007_06BE | 0x8007_06BF
            ),
            Self::CreateCleanup { cause, cleanup } => {
                cause.is_rpc_disconnected() || cleanup.is_rpc_disconnected()
            }
            _ => false,
        }
    }
}

/// All methods and notification callbacks belong to the Win32 message-pump thread.
pub trait VirtualDesktopBackend {
    fn list_desktops(&self) -> Result<Vec<DesktopInfo>>;
    fn current_desktop(&self) -> Result<DesktopId>;
    fn create_desktop(&self) -> Result<DesktopInfo>;
    fn set_desktop_name(&self, id: DesktopId, name: &str) -> Result<()>;
    fn remove_desktop(&self, target: DesktopId, fallback: DesktopId) -> Result<()>;
    fn switch_desktop(&self, id: DesktopId) -> Result<()>;
    fn get_adjacent_desktop(&self, base: DesktopId, dir: Direction) -> Result<Option<DesktopId>>;
    fn get_window_desktop(&self, hwnd: WindowHandle) -> Result<Option<DesktopId>>;
    fn move_window_to_desktop(&self, hwnd: WindowHandle, id: DesktopId) -> Result<()>;
    /// Returns Unknown when Explorer provides no reliable pin information.
    /// RPC disconnect errors let the owner schedule shell recovery.
    fn pin_status(&self, hwnd: WindowHandle) -> Result<PinStatus>;
    fn subscribe_notifications(&self, sink: NotificationCallback) -> Result<NotificationCookie>;
    fn unsubscribe_notifications(&self, cookie: NotificationCookie) -> Result<()>;
}

#[cfg(any(windows, test))]
#[derive(Debug, Default)]
struct ShellEpoch(Cell<u64>);

#[cfg(any(windows, test))]
impl ShellEpoch {
    fn current(&self) -> u64 {
        self.0.get()
    }

    fn advance(&self) -> u64 {
        let next = self.current().wrapping_add(1);
        self.0.set(next);
        next
    }

    fn accepts(&self, shell_gen: u64) -> bool {
        shell_gen == self.current()
    }
}

#[cfg(windows)]
type Backend = Rc<win11_22621::Backend>;
#[cfg(windows)]
type WakeSlot = Rc<RefCell<Option<NotificationWake>>>;

pub struct Win11Build22621Adapter {
    #[cfg(windows)]
    version: OsBuildVersion,
    #[cfg(windows)]
    backend: RefCell<Option<Backend>>,
    #[cfg(windows)]
    epoch: Rc<ShellEpoch>,
    #[cfg(windows)]
    connecting: Cell<bool>,
    #[cfg(windows)]
    wake: WakeSlot,
    thread_bound: PhantomData<Rc<()>>,
}

impl fmt::Debug for Win11Build22621Adapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Win11Build22621Adapter")
            .field("shell_gen", &self.shell_generation())
            .finish_non_exhaustive()
    }
}

impl Win11Build22621Adapter {
    pub fn shell_generation(&self) -> u64 {
        #[cfg(windows)]
        return self.epoch.current();
        #[cfg(not(windows))]
        0
    }

    /// Advance the fence before releasing any COM references. An in-flight
    /// call can finish against its own reference, with its notifications fenced.
    pub fn disconnect(&self) -> u64 {
        #[cfg(windows)]
        {
            let shell_gen = self.epoch.advance();
            let old = self.backend.borrow_mut().take();
            drop(old);
            shell_gen
        }
        #[cfg(not(windows))]
        0
    }

    /// Connect using the caller's process-root STA guard. Retries share the
    /// generation established by the last disconnect.
    #[cfg(windows)]
    pub fn reconnect(&self) -> Result<()> {
        if self.backend.borrow().is_some() {
            return Ok(());
        }
        if self.connecting.replace(true) {
            return Err(VDeskError::Disconnected);
        }
        let shell_gen = self.shell_generation();
        let result =
            win11_22621::Backend::connect(self.version, self.epoch.clone(), self.wake.clone());
        self.connecting.set(false);
        let backend = result?;
        if !self.epoch.accepts(shell_gen) {
            return Err(VDeskError::Disconnected);
        }
        *self.backend.borrow_mut() = Some(Rc::new(backend));
        Ok(())
    }

    #[cfg(not(windows))]
    pub fn reconnect(&self) -> Result<()> {
        Err(VDeskError::PlatformUnavailable)
    }
}

#[derive(Debug)]
pub struct Win11Build26100Adapter {
    version: OsBuildVersion,
    thread_bound: PhantomData<Rc<()>>,
}

#[derive(Debug)]
pub enum BuildAdapter {
    Win11Build22621(Win11Build22621Adapter),
    Win11Build26100(Win11Build26100Adapter),
}

impl BuildAdapter {
    pub fn select(version: OsBuildVersion) -> Result<Self> {
        match (version.major, version.minor, version.build) {
            (10, 0, 22621 | 22631) => Ok(Self::Win11Build22621(Win11Build22621Adapter {
                #[cfg(windows)]
                version,
                #[cfg(windows)]
                backend: RefCell::new(None),
                #[cfg(windows)]
                epoch: Rc::default(),
                #[cfg(windows)]
                connecting: Cell::new(false),
                #[cfg(windows)]
                wake: Rc::default(),
                thread_bound: PhantomData,
            })),
            (10, 0, 26100..) => Ok(Self::Win11Build26100(Win11Build26100Adapter {
                version,
                thread_bound: PhantomData,
            })),
            _ => Err(VDeskError::UnsupportedBuild { version }),
        }
    }

    pub fn tier(&self) -> AdapterTier {
        match self {
            Self::Win11Build22621(_) => AdapterTier::Win11Build22621,
            Self::Win11Build26100(_) => AdapterTier::Win11Build26100,
        }
    }

    /// Checks the selected adapter's connected interfaces, or uses a scoped
    /// STA and connection for the standalone environment diagnostic.
    #[cfg(windows)]
    pub fn com_diagnostics(&self) -> Result<Vec<ComInterfaceDiagnostic>> {
        let Self::Win11Build22621(adapter) = self else {
            return Err(self.unavailable_error());
        };
        let backend = adapter.backend.borrow().clone();
        if let Some(backend) = backend {
            return backend.diagnostics();
        }
        let _sta = ComStaGuard::initialize(adapter.version)?;
        win11_22621::Backend::connect(adapter.version, Rc::default(), Rc::default())?.diagnostics()
    }

    #[cfg(not(windows))]
    pub fn com_diagnostics(&self) -> Result<Vec<ComInterfaceDiagnostic>> {
        Err(self.unavailable_error())
    }

    pub fn shell_generation(&self) -> u64 {
        match self {
            Self::Win11Build22621(adapter) => adapter.shell_generation(),
            Self::Win11Build26100(_) => 0,
        }
    }

    pub fn disconnect(&self) -> u64 {
        match self {
            Self::Win11Build22621(adapter) => adapter.disconnect(),
            Self::Win11Build26100(_) => 0,
        }
    }

    pub fn reconnect(&self) -> Result<()> {
        match self {
            Self::Win11Build22621(adapter) => adapter.reconnect(),
            Self::Win11Build26100(_) => Err(self.unavailable_error()),
        }
    }

    /// The wake callback should only post a message. Pending notifications are
    /// dispatched by the STA pump using the generation carried by that wakeup.
    #[cfg(windows)]
    pub fn set_notification_wake(&self, wake: NotificationWake) -> Result<()> {
        let Self::Win11Build22621(adapter) = self else {
            return Err(self.unavailable_error());
        };
        let previous = adapter.wake.replace(Some(wake));
        drop(previous);
        let backend = adapter.backend.borrow().clone();
        if let Some(backend) = backend {
            backend.wake_pending();
        }
        Ok(())
    }

    #[cfg(not(windows))]
    pub fn set_notification_wake(&self, _wake: NotificationWake) -> Result<()> {
        Err(self.unavailable_error())
    }

    /// Dispatch the current connection's notifications for an STA caller
    /// that pumps messages manually, such as the diagnostic helper.
    pub fn dispatch_notifications(&self) -> Result<()> {
        self.dispatch_notifications_for(self.shell_generation())
    }

    #[cfg(windows)]
    pub fn dispatch_notifications_for(&self, shell_gen: u64) -> Result<()> {
        let Self::Win11Build22621(adapter) = self else {
            return Err(self.unavailable_error());
        };
        if !adapter.epoch.accepts(shell_gen) {
            return Ok(());
        }
        let backend = adapter.backend.borrow().clone();
        backend.map_or(Ok(()), |backend| backend.dispatch_notifications())
    }

    #[cfg(not(windows))]
    pub fn dispatch_notifications_for(&self, _shell_gen: u64) -> Result<()> {
        Err(self.unavailable_error())
    }

    #[cfg(windows)]
    fn ready_backend(&self) -> Result<Backend> {
        match self {
            Self::Win11Build22621(adapter) => adapter
                .backend
                .borrow()
                .clone()
                .ok_or(VDeskError::Disconnected),
            Self::Win11Build26100(_) => Err(self.unavailable_error()),
        }
    }

    #[cfg(not(windows))]
    fn ready_backend(&self) -> Result<&dyn VirtualDesktopBackend> {
        Err(self.unavailable_error())
    }

    fn unavailable_error(&self) -> VDeskError {
        match self {
            Self::Win11Build22621(_) => VDeskError::PlatformUnavailable,
            Self::Win11Build26100(adapter) => VDeskError::AdapterPending {
                version: adapter.version,
                tier: AdapterTier::Win11Build26100,
            },
        }
    }
}

impl VirtualDesktopBackend for BuildAdapter {
    fn list_desktops(&self) -> Result<Vec<DesktopInfo>> {
        self.ready_backend()?.list_desktops()
    }

    fn current_desktop(&self) -> Result<DesktopId> {
        self.ready_backend()?.current_desktop()
    }

    fn create_desktop(&self) -> Result<DesktopInfo> {
        self.ready_backend()?.create_desktop()
    }

    fn set_desktop_name(&self, id: DesktopId, name: &str) -> Result<()> {
        self.ready_backend()?.set_desktop_name(id, name)
    }

    fn remove_desktop(&self, target: DesktopId, fallback: DesktopId) -> Result<()> {
        self.ready_backend()?.remove_desktop(target, fallback)
    }

    fn switch_desktop(&self, id: DesktopId) -> Result<()> {
        self.ready_backend()?.switch_desktop(id)
    }

    fn get_adjacent_desktop(&self, base: DesktopId, dir: Direction) -> Result<Option<DesktopId>> {
        self.ready_backend()?.get_adjacent_desktop(base, dir)
    }

    fn get_window_desktop(&self, hwnd: WindowHandle) -> Result<Option<DesktopId>> {
        self.ready_backend()?.get_window_desktop(hwnd)
    }

    fn move_window_to_desktop(&self, hwnd: WindowHandle, id: DesktopId) -> Result<()> {
        self.ready_backend()?.move_window_to_desktop(hwnd, id)
    }

    fn pin_status(&self, hwnd: WindowHandle) -> Result<PinStatus> {
        self.ready_backend()?.pin_status(hwnd)
    }

    fn subscribe_notifications(&self, sink: NotificationCallback) -> Result<NotificationCookie> {
        self.ready_backend()?.subscribe_notifications(sink)
    }

    fn unsubscribe_notifications(&self, cookie: NotificationCookie) -> Result<()> {
        #[cfg(windows)]
        if let Self::Win11Build22621(adapter) = self
            && !adapter.epoch.accepts(cookie.1)
        {
            return Ok(());
        }
        self.ready_backend()?.unsubscribe_notifications(cookie)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(build: u32) -> OsBuildVersion {
        OsBuildVersion {
            major: 10,
            minor: 0,
            build,
            ubr: Some(6199),
        }
    }

    #[test]
    fn routes_exact_tier_one_builds_and_tier_two_range() {
        for build in [22621, 22631] {
            assert_eq!(
                BuildAdapter::select(os(build)).unwrap().tier(),
                AdapterTier::Win11Build22621
            );
        }
        for build in [26100, 26200, 28000] {
            assert_eq!(
                BuildAdapter::select(os(build)).unwrap().tier(),
                AdapterTier::Win11Build26100
            );
        }
        for build in [19045, 22000, 22622, 26099] {
            assert!(
                matches!(BuildAdapter::select(os(build)), Err(VDeskError::UnsupportedBuild {
                version
            }) if version == os(build))
            );
        }
        assert_eq!(os(22631).to_string(), "10.0.22631.6199");
    }

    #[test]
    fn pending_adapter_returns_a_build_diagnostic() {
        let version = os(26100);
        let adapter = BuildAdapter::select(version).unwrap();
        let pending = VDeskError::AdapterPending {
            version,
            tier: AdapterTier::Win11Build26100,
        };
        assert_eq!(adapter.list_desktops().unwrap_err(), pending);
        assert_eq!(
            adapter
                .unsubscribe_notifications(NotificationCookie(1, 0))
                .unwrap_err(),
            pending
        );
    }

    #[test]
    fn desktop_id_uses_canonical_guid_format() {
        let id = DesktopId(Uuid::parse_str("{C2F03A33-21F5-47FA-B4BB-156362A2F239}").unwrap());
        assert_eq!(id.to_string(), "c2f03a33-21f5-47fa-b4bb-156362a2f239");
    }

    #[test]
    fn rpc_disconnect_codes_do_not_include_missing_views() {
        let error = |hresult| VDeskError::Com {
            version: os(22631),
            operation: "GetViewForHwnd",
            hresult,
        };
        for status in [0x8007_06BA, 0x8001_0108, 0x8007_06BE, 0x8007_06BF] {
            assert!(error(status).is_rpc_disconnected());
        }
        assert!(!error(0x8002_802B).is_rpc_disconnected());
    }

    #[test]
    fn old_cookie_ignored_after_shell_reconnect() {
        let epoch = ShellEpoch::default();
        let cookie = NotificationCookie(7, epoch.current());
        // Simulate a reconnect during an in-flight operation and reuse of the
        // Explorer cookie number by the new notification service.
        let late_wakeup = epoch.current();
        let new_cookie = NotificationCookie(cookie.0, epoch.advance());
        assert!(!epoch.accepts(late_wakeup));
        assert!(!epoch.accepts(cookie.1));
        assert!(epoch.accepts(new_cookie.1));
        #[cfg(windows)]
        {
            let adapter = BuildAdapter::select(os(22631)).unwrap();
            assert_eq!(adapter.disconnect(), new_cookie.1);
            adapter.unsubscribe_notifications(cookie).unwrap();
            adapter.dispatch_notifications_for(late_wakeup).unwrap();
            assert_eq!(
                adapter.unsubscribe_notifications(new_cookie),
                Err(VDeskError::Disconnected)
            );
        }
    }
}
