use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::fmt;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, take, transmute_copy};
use std::rc::Rc;
use std::thread::{self, ThreadId};

use uuid::Uuid;
use windows::Win32::Foundation::{
    E_INVALIDARG, E_POINTER, HWND, RPC_E_WRONG_THREAD, S_FALSE, S_OK, TYPE_E_ELEMENTNOTFOUND,
    TYPE_E_OUTOFBOUNDS,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, CoCreateInstance, IServiceProvider,
};
use windows::Win32::UI::Shell::{
    Common::IObjectArray, IVirtualDesktopManager, VirtualDesktopManager,
};
use windows_core::{
    BOOL, GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, implement, interface,
};

use crate::{
    ComInterfaceDiagnostic, DesktopId, DesktopInfo, Direction, NotificationCallback,
    NotificationCookie, OsBuildVersion, PinStatus, Result, ShellEpoch, VDeskError,
    VirtualDesktopBackend, VirtualDesktopEvent, WakeSlot, WindowHandle,
};

const IMMERSIVE_SHELL: GUID = GUID::from_u128(0xc2f03a33_21f5_47fa_b4bb_156362a2f239);
const DESKTOP_MANAGER_SERVICE: GUID = GUID::from_u128(0xc5e0cdca_7b6e_41b2_9fc4_d93975cc467b);
const PINNED_APPS_SERVICE: GUID = GUID::from_u128(0xb5a399e7_1c87_46b8_88e9_fc5747b171bd);
const NOTIFICATION_SERVICE: GUID = GUID::from_u128(0xa501fdec_4a09_464c_ae4e_1b9c21b84918);
const MAX_PENDING_NOTIFICATIONS: usize = 128;

// These vtable prefixes are for the interfaces negotiated below. Slot numbers
// include IUnknown. Unused slots are reserved pointer-sized entries.
type This = *mut c_void;
type OutInterface = *mut Option<IUnknown>;
type OutDesktop = unsafe extern "system" fn(This, OutInterface) -> HRESULT;
type DesktopCommand = unsafe extern "system" fn(This, This) -> HRESULT;
type TwoInterfaces = unsafe extern "system" fn(This, This, This) -> HRESULT;

windows_core::imp::define_interface!(
    DesktopManagerInternal,
    DesktopManagerVtable,
    0x53f5ca0b_158f_4124_900c_057158060b27
);
#[repr(C)]
pub struct DesktopManagerVtable {
    base: IUnknown_Vtbl,
    _get_count: usize, // 3
    move_view: TwoInterfaces,
    _can_move_view: usize,
    get_current: OutDesktop,
    get_desktops: unsafe extern "system" fn(This, *mut Option<IObjectArray>) -> HRESULT,
    get_adjacent: unsafe extern "system" fn(This, This, u32, OutInterface) -> HRESULT,
    switch: DesktopCommand,
    create: OutDesktop,
    _move_desktop: usize,
    remove: TwoInterfaces,
    find: unsafe extern "system" fn(This, *const GUID, OutInterface) -> HRESULT,
    _get_switch_views: usize,
    set_name: unsafe extern "system" fn(This, This, *mut c_void) -> HRESULT, // 15
}

windows_core::imp::define_interface!(
    Desktop,
    DesktopVtable,
    0x3f07f4be_b107_441a_af0f_39d82529072c
);
#[repr(C)]
pub struct DesktopVtable {
    base: IUnknown_Vtbl,
    _is_view_visible: usize,
    get_id: unsafe extern "system" fn(This, *mut GUID) -> HRESULT,
    get_name: unsafe extern "system" fn(This, *mut HSTRING) -> HRESULT,
}

windows_core::imp::define_interface!(
    ApplicationViewCollection,
    ApplicationViewCollectionVtable,
    0x1841c6d7_4f9d_42c0_af41_8747538f10e5
);
#[repr(C)]
pub struct ApplicationViewCollectionVtable {
    base: IUnknown_Vtbl,
    _enumeration_methods: [usize; 3],
    view_for_hwnd: unsafe extern "system" fn(This, HWND, OutInterface) -> HRESULT,
}

// Views are opaque here. Only the IUnknown prefix is used by this adapter.
windows_core::imp::define_interface!(
    ApplicationView,
    IUnknown_Vtbl,
    0x372e1d3b_38d3_42e4_a15b_8ab2b178f513
);
windows_core::imp::define_interface!(
    PinnedApps,
    PinnedAppsVtable,
    0x4ce81583_1e4c_4632_a621_07a53543148f
);
#[repr(C)]
pub struct PinnedAppsVtable {
    base: IUnknown_Vtbl,
    _app_methods: [usize; 3],
    is_view_pinned: unsafe extern "system" fn(This, This, *mut BOOL) -> HRESULT,
}

windows_core::imp::define_interface!(
    NotificationService,
    NotificationServiceVtable,
    0x0cd45e71_d927_4f15_8b0a_8fef525337bf
);
#[repr(C)]
pub struct NotificationServiceVtable {
    base: IUnknown_Vtbl,
    register: unsafe extern "system" fn(This, This, *mut u32) -> HRESULT,
    unregister: unsafe extern "system" fn(This, u32) -> HRESULT,
}

// The Shell borrows all incoming interfaces and HSTRING handles for each call.
#[interface("B9E5E94D-233E-49AB-AF5C-2B4541C3AADE")]
unsafe trait DesktopNotification: IUnknown {
    fn created(&self, desktop: This) -> HRESULT;
    fn destroy_begin(&self, desktop: This, fallback: This) -> HRESULT;
    fn destroy_failed(&self, desktop: This, fallback: This) -> HRESULT;
    fn destroyed(&self, desktop: This, fallback: This) -> HRESULT;
    fn moved(&self, desktop: This, old_index: u32, new_index: u32) -> HRESULT;
    fn renamed(&self, desktop: This, name: ManuallyDrop<HSTRING>) -> HRESULT;
    fn view_changed(&self, view: This) -> HRESULT;
    fn current_changed(&self, previous: This, current: This) -> HRESULT;
    fn wallpaper_changed(&self, desktop: This, path: ManuallyDrop<HSTRING>) -> HRESULT;
    fn switched(&self, desktop: This) -> HRESULT;
    fn remote_connected(&self, desktop: This) -> HRESULT;
}

pub(super) struct Backend {
    version: OsBuildVersion,
    manager: DesktopManagerInternal,
    views: ApplicationViewCollection,
    pinned: PinnedApps,
    notifications: NotificationService,
    public_manager: IVirtualDesktopManager,
    registrations: RefCell<BTreeMap<u32, Rc<Registration>>>,
    epoch: Rc<ShellEpoch>,
    shell_gen: u64,
    wake: WakeSlot,
    dispatching: Cell<bool>,
    _thread: PhantomData<Rc<()>>,
}

impl fmt::Debug for Backend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Win11Build22621Com")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl Backend {
    pub(super) fn connect(
        version: OsBuildVersion,
        epoch: Rc<ShellEpoch>,
        wake: WakeSlot,
    ) -> Result<Self> {
        let shell_gen = epoch.current();
        // SAFETY: CoCreateInstance uses the public IServiceProvider ABI on
        // the live STA. The activation has no outer aggregate or borrowed output.
        let shell: IServiceProvider =
            unsafe { CoCreateInstance(&IMMERSIVE_SHELL, None, CLSCTX_LOCAL_SERVER) }.map_err(
                |error| {
                    iid_error::<IServiceProvider>(
                        version,
                        "CoCreateInstance(ImmersiveShell)",
                        error.code(),
                    )
                },
            )?;
        let shell: IServiceProvider =
            checked_interface(version, "ImmersiveShell.QueryInterface", &shell)?;
        let manager = query_service(
            version,
            &shell,
            &DESKTOP_MANAGER_SERVICE,
            "IVirtualDesktopManagerInternal",
        )?;
        let views = query_service(
            version,
            &shell,
            &ApplicationViewCollection::IID,
            "IApplicationViewCollection",
        )?;
        let pinned = query_service(
            version,
            &shell,
            &PINNED_APPS_SERVICE,
            "IVirtualDesktopPinnedApps",
        )?;
        let notifications = query_service(
            version,
            &shell,
            &NOTIFICATION_SERVICE,
            "IVirtualDesktopNotificationService",
        )?;
        // SAFETY: Activation requests the SDK-defined interface using a static
        // class GUID. The resulting COM reference stays in the calling STA.
        let public_manager: IVirtualDesktopManager =
            unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_INPROC_SERVER) }
                .map_err(|error| {
                    iid_error::<IVirtualDesktopManager>(
                        version,
                        "CoCreateInstance(VirtualDesktopManager)",
                        error.code(),
                    )
                })?;
        let public_manager = checked_interface(
            version,
            "VirtualDesktopManager.QueryInterface",
            &public_manager,
        )?;
        Ok(Self {
            version,
            manager,
            views,
            pinned,
            notifications,
            public_manager,
            registrations: RefCell::new(BTreeMap::new()),
            epoch,
            shell_gen,
            wake,
            dispatching: Cell::new(false),
            _thread: PhantomData,
        })
    }

    pub(super) fn diagnostics(&self) -> Result<Vec<ComInterfaceDiagnostic>> {
        self.current_desktop()?;
        self.list_desktops()?;
        Ok(vec![
            diagnostic::<IServiceProvider>("IServiceProvider"),
            diagnostic::<DesktopManagerInternal>("IVirtualDesktopManagerInternal"),
            diagnostic::<Desktop>("IVirtualDesktop"),
            diagnostic::<IObjectArray>("IObjectArray"),
            diagnostic::<ApplicationViewCollection>("IApplicationViewCollection"),
            diagnostic::<ApplicationView>("IApplicationView"),
            diagnostic::<PinnedApps>("IVirtualDesktopPinnedApps"),
            diagnostic::<IVirtualDesktopManager>("IVirtualDesktopManager"),
            diagnostic::<NotificationService>("IVirtualDesktopNotificationService"),
            diagnostic::<DesktopNotification>("IVirtualDesktopNotification"),
        ])
    }

    fn check(&self, operation: &'static str, status: HRESULT) -> Result<()> {
        status
            .ok()
            .map_err(|_| com_error(self.version, operation, status))
    }

    fn require<T>(&self, operation: &'static str, output: Option<T>) -> Result<T> {
        output.ok_or_else(|| com_error(self.version, operation, E_POINTER))
    }

    fn desktop_interface(
        &self,
        operation: &'static str,
        output: Option<IUnknown>,
    ) -> Result<Desktop> {
        checked_interface(self.version, operation, &self.require(operation, output)?)
    }

    fn current(&self) -> Result<Desktop> {
        let mut desktop = None;
        // SAFETY: Slot 6 of the checked manager writes one owning interface
        // reference to this stack slot. The manager lives on this STA.
        let status =
            unsafe { (self.manager.vtable().get_current)(self.manager.as_raw(), &mut desktop) };
        self.check("GetCurrentDesktop", status)?;
        self.desktop_interface("GetCurrentDesktop.QueryInterface", desktop)
    }

    fn find(&self, id: DesktopId) -> Result<Desktop> {
        let mut desktop = None;
        let guid = GUID::from_u128(id.0.as_u128());
        // SAFETY: Slot 13 reads a GUID and writes one owning interface
        // reference. Both stack values live through the checked STA call.
        let status =
            unsafe { (self.manager.vtable().find)(self.manager.as_raw(), &guid, &mut desktop) };
        self.check("FindDesktop", status)?;
        self.desktop_interface("FindDesktop.QueryInterface", desktop)
    }

    fn id(&self, desktop: &Desktop) -> Result<DesktopId> {
        let mut guid = GUID::zeroed();
        // SAFETY: Slot 4 of this IID writes exactly one GUID. Both the
        // desktop reference and the initialized out value live on this STA.
        let status = unsafe { (desktop.vtable().get_id)(desktop.as_raw(), &mut guid) };
        self.check("IVirtualDesktop.GetId", status)?;
        Ok(DesktopId::from_u128(guid.to_u128()))
    }

    fn info(&self, desktop: &Desktop) -> Result<DesktopInfo> {
        let id = self.id(desktop)?;
        let mut name = HSTRING::new();
        // SAFETY: Slot 5 transfers an owned HSTRING into an empty HSTRING
        // slot on this STA. The Rust wrapper releases that handle after copying.
        let status = unsafe { (desktop.vtable().get_name)(desktop.as_raw(), &mut name) };
        self.check("IVirtualDesktop.GetName", status)?;
        Ok(DesktopInfo {
            id,
            name: name.to_string_lossy(),
        })
    }

    fn view(&self, hwnd: WindowHandle) -> Result<ApplicationView> {
        let mut view = None;
        // SAFETY: Slot 6 accepts an opaque HWND and writes a single owning
        // interface reference to a valid stack slot on this STA.
        let status = unsafe {
            (self.views.vtable().view_for_hwnd)(self.views.as_raw(), hwnd.into(), &mut view)
        };
        self.check("GetViewForHwnd", status)?;
        checked_interface(
            self.version,
            "IApplicationView.QueryInterface",
            &self.require("GetViewForHwnd", view)?,
        )
    }

    fn remove(&self, target: &impl Interface, fallback: &Desktop) -> Result<()> {
        // SAFETY: Slot 12 borrows two desktop interface pointers. Both are
        // owned references to Shell desktops on this STA. The target is the
        // result of FindDesktop or CreateDesktop on the same manager.
        let status = unsafe {
            (self.manager.vtable().remove)(
                self.manager.as_raw(),
                target.as_raw(),
                fallback.as_raw(),
            )
        };
        self.check("RemoveDesktop", status)
    }

    fn unregister(&self, cookie: u32) -> Result<()> {
        // SAFETY: Slot 4 takes the numeric cookie returned by Register on
        // this notification service. The interface is live on this STA.
        let status = unsafe {
            (self.notifications.vtable().unregister)(self.notifications.as_raw(), cookie)
        };
        self.check("IVirtualDesktopNotificationService.Unregister", status)
    }

    pub(super) fn dispatch_notifications(&self) -> Result<()> {
        if !self.epoch.accepts(self.shell_gen) || self.dispatching.replace(true) {
            return Ok(());
        }
        let dispatch = DispatchGuard(&self.dispatching);
        let registrations: Vec<_> = self.registrations.borrow().values().cloned().collect();
        let mut first_error = None;
        for registration in registrations {
            if !self.epoch.accepts(self.shell_gen) || !registration.is_active() {
                continue;
            }
            let pending = {
                let mut queue = registration.queue.borrow_mut();
                queue.as_mut().map(take).unwrap_or_default()
            };
            for event in pending {
                if !self.epoch.accepts(self.shell_gen) || !registration.is_active() {
                    break;
                }
                match self.resolve_event(event) {
                    Ok(event) if self.epoch.accepts(self.shell_gen) && registration.is_active() => {
                        (registration.callback)(event);
                    }
                    Ok(_) => {}
                    Err(error)
                        if self.epoch.accepts(self.shell_gen) && registration.is_active() =>
                    {
                        if first_error.as_ref().is_none_or(|previous: &VDeskError| {
                            error.is_rpc_disconnected() && !previous.is_rpc_disconnected()
                        }) {
                            first_error = Some(error);
                        }
                    }
                    Err(_) => {}
                }
            }
        }
        drop(dispatch);
        self.wake_pending();
        if self.epoch.accepts(self.shell_gen) {
            first_error.map_or(Ok(()), Err)
        } else {
            Ok(())
        }
    }

    pub(super) fn wake_pending(&self) {
        if self.epoch.accepts(self.shell_gen)
            && self.registrations.borrow().values().any(|registration| {
                registration
                    .queue
                    .borrow()
                    .as_ref()
                    .is_some_and(|queue| !queue.is_empty())
            })
        {
            post_notification_wake(&self.wake, self.shell_gen);
        }
    }

    fn resolve_event(&self, event: PendingNotification) -> Result<VirtualDesktopEvent> {
        let desktop = |unknown: &IUnknown| {
            checked_interface(
                self.version,
                "IVirtualDesktopNotification.QueryInterface(IVirtualDesktop)",
                unknown,
            )
        };
        Ok(match event {
            PendingNotification::Created(target) => {
                VirtualDesktopEvent::Created(self.info(&desktop(&target)?)?)
            }
            PendingNotification::Destroyed(target, fallback) => VirtualDesktopEvent::Destroyed {
                target: self.id(&desktop(&target)?)?,
                fallback: self.id(&desktop(&fallback)?)?,
            },
            PendingNotification::Renamed(target, name) => {
                VirtualDesktopEvent::Renamed(DesktopInfo {
                    id: self.id(&desktop(&target)?)?,
                    name,
                })
            }
            PendingNotification::CurrentChanged(previous, current) => {
                VirtualDesktopEvent::CurrentChanged {
                    previous: self.id(&desktop(&previous)?)?,
                    current: self.id(&desktop(&current)?)?,
                }
            }
        })
    }
}

impl VirtualDesktopBackend for Backend {
    fn list_desktops(&self) -> Result<Vec<DesktopInfo>> {
        let mut array = None;
        // SAFETY: Slot 7 writes one owning IObjectArray reference. The
        // output slot and checked manager remain live on this STA.
        let status =
            unsafe { (self.manager.vtable().get_desktops)(self.manager.as_raw(), &mut array) };
        self.check("GetDesktops", status)?;
        let array: IObjectArray = checked_interface(
            self.version,
            "IObjectArray.QueryInterface",
            &self.require("GetDesktops", array)?,
        )?;
        // SAFETY: This is the SDK IObjectArray ABI on the owning STA. The
        // binding supplies its own writable count for the duration of the call.
        let count = unsafe { array.GetCount() }
            .map_err(|error| com_error(self.version, "IObjectArray.GetCount", error.code()))?;
        (0..count)
            .map(|index| {
                // SAFETY: Index is within this STA-owned array's reported
                // length. The SDK ABI writes a reference for the checked IID.
                let desktop = unsafe { array.GetAt::<Desktop>(index) }.map_err(|error| {
                    iid_error::<Desktop>(self.version, "IObjectArray.GetAt", error.code())
                })?;
                self.info(&desktop)
            })
            .collect()
    }

    fn current_desktop(&self) -> Result<DesktopId> {
        self.id(&self.current()?)
    }

    fn create_desktop(&self) -> Result<DesktopInfo> {
        let fallback = self.current()?;
        let mut created = None;
        // SAFETY: Slot 10 writes one owning desktop interface to this
        // empty slot. The checked manager belongs to this STA.
        let status = unsafe { (self.manager.vtable().create)(self.manager.as_raw(), &mut created) };
        self.check("CreateDesktop", status)?;
        let created = self.require("CreateDesktop", created)?;
        let info =
            checked_interface::<Desktop>(self.version, "CreateDesktop.QueryInterface", &created)
                .and_then(|desktop| self.info(&desktop));
        match info {
            Err(cause) => match self.remove(&created, &fallback) {
                Ok(()) => Err(cause),
                Err(cleanup) => Err(VDeskError::CreateCleanup {
                    cause: Box::new(cause),
                    cleanup: Box::new(cleanup),
                }),
            },
            Ok(info) => Ok(info),
        }
    }

    fn set_desktop_name(&self, id: DesktopId, name: &str) -> Result<()> {
        let desktop = self.find(id)?;
        let name = HSTRING::from(name);
        // SAFETY: Slot 15 borrows the checked desktop and the transparent
        // HSTRING handle by value. Both owners remain alive on this STA.
        let status = unsafe {
            (self.manager.vtable().set_name)(
                self.manager.as_raw(),
                desktop.as_raw(),
                transmute_copy(&name),
            )
        };
        self.check("SetDesktopName", status)
    }

    fn remove_desktop(&self, target: DesktopId, fallback: DesktopId) -> Result<()> {
        if target == fallback {
            return Err(com_error(
                self.version,
                "RemoveDesktop (target equals fallback)",
                E_INVALIDARG,
            ));
        }
        let target: Desktop = self.find(target)?;
        let fallback = self.find(fallback)?;
        self.remove(&target, &fallback)
    }

    fn switch_desktop(&self, id: DesktopId) -> Result<()> {
        let desktop = self.find(id)?;
        // SAFETY: Slot 9 borrows the negotiated desktop interface. Both
        // manager and desktop references are live on this STA.
        let status =
            unsafe { (self.manager.vtable().switch)(self.manager.as_raw(), desktop.as_raw()) };
        self.check("SwitchDesktop", status)
    }

    fn get_adjacent_desktop(&self, base: DesktopId, dir: Direction) -> Result<Option<DesktopId>> {
        let base = self.find(base)?;
        let direction = match dir {
            Direction::Left => 3,
            Direction::Right => 4,
        };
        let mut adjacent = None;
        // SAFETY: Slot 8 borrows the checked base reference and writes an
        // owning reference to the empty output slot on this STA.
        let status = unsafe {
            (self.manager.vtable().get_adjacent)(
                self.manager.as_raw(),
                base.as_raw(),
                direction,
                &mut adjacent,
            )
        };
        if status == TYPE_E_OUTOFBOUNDS || (status == S_FALSE && adjacent.is_none()) {
            return Ok(None);
        }
        self.check("GetAdjacentDesktop", status)?;
        self.id(&self.desktop_interface("GetAdjacentDesktop.QueryInterface", adjacent)?)
            .map(Some)
    }

    fn get_window_desktop(&self, hwnd: WindowHandle) -> Result<Option<DesktopId>> {
        // SAFETY: The public SDK interface belongs to this STA. HWND is an
        // opaque value and the binding supplies the GUID output.
        let result = unsafe { self.public_manager.GetWindowDesktopId(hwnd.into()) };
        match result {
            Ok(guid) if guid == GUID::zeroed() => Ok(None),
            Ok(guid) => Ok(Some(DesktopId::from_u128(guid.to_u128()))),
            Err(error) if matches!(error.code(), E_INVALIDARG | TYPE_E_ELEMENTNOTFOUND) => Ok(None),
            Err(error) => Err(com_error(
                self.version,
                "IVirtualDesktopManager.GetWindowDesktopId",
                error.code(),
            )),
        }
    }

    fn move_window_to_desktop(&self, hwnd: WindowHandle, id: DesktopId) -> Result<()> {
        let view = self.view(hwnd)?;
        let desktop = self.find(id)?;
        // SAFETY: Slot 4 borrows the checked view and desktop pointers.
        // Both references live for the call on their owner STA.
        let status = unsafe {
            (self.manager.vtable().move_view)(
                self.manager.as_raw(),
                view.as_raw(),
                desktop.as_raw(),
            )
        };
        self.check("MoveViewToDesktop", status)
    }

    fn pin_status(&self, hwnd: WindowHandle) -> Result<PinStatus> {
        let view = match self.view(hwnd) {
            Ok(view) => view,
            Err(error) if error.is_rpc_disconnected() => return Err(error),
            Err(_) => return Ok(PinStatus::Unknown),
        };
        const UNWRITTEN: i32 = i32::MIN;
        let mut pinned = BOOL(UNWRITTEN);
        // SAFETY: Slot 6 borrows the checked view and writes a BOOL into
        // live writable storage on the service's STA.
        let status = unsafe {
            (self.pinned.vtable().is_view_pinned)(self.pinned.as_raw(), view.as_raw(), &mut pinned)
        };
        if status == S_OK {
            return Ok(match pinned.0 {
                UNWRITTEN => PinStatus::Unknown,
                0 => PinStatus::Unpinned,
                _ => PinStatus::Pinned,
            });
        }
        let error = com_error(self.version, "IsViewPinned", status);
        if error.is_rpc_disconnected() {
            return Err(error);
        }
        Ok(PinStatus::Unknown)
    }

    fn subscribe_notifications(
        &self,
        callback: NotificationCallback,
    ) -> Result<NotificationCookie> {
        let queue = Rc::new(NotificationQueue::new(Some(VecDeque::new())));
        let listener: DesktopNotification = NotificationSink {
            owner: thread::current().id(),
            queue: queue.clone(),
            epoch: self.epoch.clone(),
            shell_gen: self.shell_gen,
            wake: self.wake.clone(),
        }
        .into();
        let listener: DesktopNotification =
            checked_interface(self.version, "NotificationSink.QueryInterface", &listener)?;
        let mut cookie = 0;
        // SAFETY: Slot 3 takes an interface with the notification IID and
        // writes one DWORD cookie. The live STA sink is retained by COM.
        let status = unsafe {
            (self.notifications.vtable().register)(
                self.notifications.as_raw(),
                listener.as_raw(),
                &mut cookie,
            )
        };
        self.check("IVirtualDesktopNotificationService.Register", status)?;
        let previous = self.registrations.borrow_mut().insert(
            cookie,
            Rc::new(Registration {
                callback,
                queue,
                unregistering: Cell::new(false),
            }),
        );
        drop(previous);
        self.wake_pending();
        if !self.epoch.accepts(self.shell_gen) {
            return Err(VDeskError::Disconnected);
        }
        Ok(NotificationCookie(cookie, self.shell_gen))
    }

    fn unsubscribe_notifications(&self, cookie: NotificationCookie) -> Result<()> {
        if !self.epoch.accepts(cookie.1) {
            return Ok(());
        }
        let registration = self.registrations.borrow().get(&cookie.0).cloned();
        let Some(registration) = registration else {
            return Err(com_error(
                self.version,
                "Unregister (unknown cookie)",
                E_INVALIDARG,
            ));
        };
        if registration.unregistering.replace(true) {
            return Ok(());
        }
        let result = self.unregister(cookie.0);
        if result.is_ok() {
            let removed = self.registrations.borrow_mut().remove(&cookie.0);
            registration.close();
            drop(removed);
        }
        registration.unregistering.set(false);
        result
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        for (cookie, registration) in take(self.registrations.get_mut()) {
            registration.close();
            drop(self.unregister(cookie));
        }
    }
}

fn query_service<T: Interface>(
    version: OsBuildVersion,
    shell: &IServiceProvider,
    service: &GUID,
    operation: &'static str,
) -> Result<T> {
    // SAFETY: The SDK IServiceProvider ABI requests exactly T::IID. The
    // service GUID remains live and the Shell provider belongs to this STA.
    let interface = unsafe { shell.QueryService::<T>(service) }
        .map_err(|error| iid_error::<T>(version, operation, error.code()))?;
    checked_interface(version, operation, &interface)
}

fn checked_interface<T: Interface>(
    version: OsBuildVersion,
    operation: &'static str,
    source: &impl Interface,
) -> Result<T> {
    source
        .cast::<T>()
        .map_err(|error| iid_error::<T>(version, operation, error.code()))
}

fn diagnostic<T: Interface>(name: &'static str) -> ComInterfaceDiagnostic {
    ComInterfaceDiagnostic {
        name,
        iid: Uuid::from_u128(T::IID.to_u128()),
    }
}

fn com_error(version: OsBuildVersion, operation: &'static str, status: HRESULT) -> VDeskError {
    VDeskError::Com {
        version,
        operation,
        hresult: status.0 as u32,
    }
}

fn iid_error<T: Interface>(
    version: OsBuildVersion,
    operation: &'static str,
    status: HRESULT,
) -> VDeskError {
    VDeskError::ComInterface {
        version,
        operation,
        iid: Uuid::from_u128(T::IID.to_u128()),
        hresult: status.0 as u32,
    }
}

enum PendingNotification {
    Created(IUnknown),
    Destroyed(IUnknown, IUnknown),
    Renamed(IUnknown, String),
    CurrentChanged(IUnknown, IUnknown),
}

type NotificationQueue = RefCell<Option<VecDeque<PendingNotification>>>;

struct Registration {
    callback: NotificationCallback,
    queue: Rc<NotificationQueue>,
    unregistering: Cell<bool>,
}

impl Registration {
    fn is_active(&self) -> bool {
        !self.unregistering.get() && self.queue.borrow().is_some()
    }

    fn close(&self) {
        let pending = self.queue.borrow_mut().take();
        drop(pending);
    }
}

struct DispatchGuard<'a>(&'a Cell<bool>);

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn post_notification_wake(wake: &WakeSlot, shell_gen: u64) {
    let wake = wake.borrow().clone();
    if let Some(wake) = wake {
        // Keep panics in a host-supplied waker inside the Rust boundary.
        drop(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || wake(shell_gen),
        )));
    }
}

#[implement(DesktopNotification, Agile = false)]
struct NotificationSink {
    owner: ThreadId,
    queue: Rc<NotificationQueue>,
    epoch: Rc<ShellEpoch>,
    shell_gen: u64,
    wake: WakeSlot,
}

impl NotificationSink {
    fn enqueue(&self, event: impl FnOnce() -> Option<PendingNotification>) -> HRESULT {
        if thread::current().id() != self.owner {
            return RPC_E_WRONG_THREAD;
        }
        if !self.epoch.accepts(self.shell_gen) || self.queue.borrow().is_none() {
            return S_OK;
        }
        // Retaining and releasing incoming COM references can enter the STA.
        let Some(event) = event() else {
            return E_POINTER;
        };
        if !self.epoch.accepts(self.shell_gen) {
            return S_OK;
        }
        let displaced = {
            let mut queue = self.queue.borrow_mut();
            let Some(queue) = queue.as_mut() else {
                return S_OK;
            };
            let displaced = if queue.len() == MAX_PENDING_NOTIFICATIONS {
                queue.pop_front()
            } else {
                None
            };
            queue.push_back(event);
            displaced
        };
        drop(displaced);
        if self.epoch.accepts(self.shell_gen) {
            post_notification_wake(&self.wake, self.shell_gen);
        }
        S_OK
    }
}

impl DesktopNotification_Impl for NotificationSink_Impl {
    unsafe fn created(&self, desktop: This) -> HRESULT {
        self.enqueue(|| {
            // SAFETY: This synchronous Shell call borrows a desktop COM
            // pointer on the STA. Clone only its IUnknown reference for later.
            let desktop = unsafe { IUnknown::from_raw_borrowed(&desktop) }?.clone();
            Some(PendingNotification::Created(desktop))
        })
    }

    unsafe fn destroy_begin(&self, _desktop: This, _fallback: This) -> HRESULT {
        S_OK
    }

    unsafe fn destroy_failed(&self, _desktop: This, _fallback: This) -> HRESULT {
        S_OK
    }

    unsafe fn destroyed(&self, desktop: This, fallback: This) -> HRESULT {
        self.enqueue(|| {
            // SAFETY: Both COM pointers are borrowed for this callback on the
            // STA. The clones only AddRef using the common IUnknown ABI.
            let (desktop, fallback) = unsafe {
                (
                    IUnknown::from_raw_borrowed(&desktop)?.clone(),
                    IUnknown::from_raw_borrowed(&fallback)?.clone(),
                )
            };
            Some(PendingNotification::Destroyed(desktop, fallback))
        })
    }

    unsafe fn moved(&self, _desktop: This, _old_index: u32, _new_index: u32) -> HRESULT {
        S_OK
    }

    unsafe fn renamed(&self, desktop: This, name: ManuallyDrop<HSTRING>) -> HRESULT {
        self.enqueue(|| {
            // SAFETY: The Shell owns this desktop reference for the callback on
            // the STA. Clone the IUnknown prefix and copy the borrowed string.
            let desktop = unsafe { IUnknown::from_raw_borrowed(&desktop) }?.clone();
            Some(PendingNotification::Renamed(
                desktop,
                name.to_string_lossy(),
            ))
        })
    }

    unsafe fn view_changed(&self, _view: This) -> HRESULT {
        S_OK
    }

    unsafe fn current_changed(&self, previous: This, current: This) -> HRESULT {
        self.enqueue(|| {
            // SAFETY: Both parameters are borrowed COM interface pointers on
            // this STA. Clone through IUnknown while those borrows are valid.
            let (previous, current) = unsafe {
                (
                    IUnknown::from_raw_borrowed(&previous)?.clone(),
                    IUnknown::from_raw_borrowed(&current)?.clone(),
                )
            };
            Some(PendingNotification::CurrentChanged(previous, current))
        })
    }

    unsafe fn wallpaper_changed(&self, _desktop: This, _path: ManuallyDrop<HSTRING>) -> HRESULT {
        S_OK
    }

    unsafe fn switched(&self, _desktop: This) -> HRESULT {
        S_OK
    }

    unsafe fn remote_connected(&self, _desktop: This) -> HRESULT {
        S_OK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_wake_can_reenter_and_retire_the_sink() {
        let epoch = Rc::new(ShellEpoch::default());
        let queue = Rc::new(NotificationQueue::new(Some(VecDeque::new())));
        let wake = Rc::new(RefCell::new(None));
        let sink = NotificationSink {
            owner: thread::current().id(),
            queue: queue.clone(),
            epoch: epoch.clone(),
            shell_gen: epoch.current(),
            wake: wake.clone(),
        };
        let listener: DesktopNotification = NotificationSink {
            owner: thread::current().id(),
            queue: Rc::new(NotificationQueue::new(None)),
            epoch: epoch.clone(),
            shell_gen: epoch.current(),
            wake: Rc::default(),
        }
        .into();
        let unknown: IUnknown = listener.cast().unwrap();
        let delivered = Rc::new(Cell::new(None));
        wake.replace(Some(Rc::new({
            let generation = epoch.clone();
            let delivered = delivered.clone();
            move |shell_gen| {
                // Reentrant owner work can drain the queue and advance the
                // generation before the originating COM callback returns.
                assert_eq!(queue.borrow_mut().as_mut().unwrap().len(), 1);
                delivered.set(Some(shell_gen));
                generation.advance();
            }
        })));
        assert_eq!(
            sink.enqueue(|| Some(PendingNotification::Renamed(unknown, "test".into()))),
            S_OK
        );
        assert_eq!(delivered.get(), Some(0));
        assert_eq!(epoch.current(), 1);
        assert_eq!(
            sink.enqueue(|| panic!("retired callback must not acquire COM pointers")),
            S_OK
        );
    }
}
