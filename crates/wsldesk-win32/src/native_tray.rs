use std::marker::PhantomData;
use std::mem::size_of;
use std::rc::Rc;

use windows::Win32::Foundation::{E_FAIL, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS,
    NIM_SETVERSION, NIN_SELECT, NINF_KEY, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, NOTIFYICONDATAW_0, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, DestroyIcon, DestroyMenu, FindWindowW,
    GetCursorPos, HICON, HMENU, IMAGE_FLAGS, MF_CHECKED, MF_DISABLED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, PostMessageW, SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_CONTEXTMENU, WM_NULL,
};
use windows::core::{PCWSTR, w};

use crate::message_pump::{MessagePump, WM_APP_TRAY_CALLBACK, WakeSender};
use crate::tray::{TrayAction, TrayIcon, TrayMenu, TrayMenuItem, TrayRegistration};
use crate::{NativeError, win32_error};

const ICON_ID: u32 = 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

pub struct NativeTray {
    owner: WakeSender,
    model: TrayMenu,
    registration: TrayRegistration,
    icon: Option<StatusIcon>,
    _thread: PhantomData<Rc<()>>,
}

impl NativeTray {
    pub fn new(pump: &MessagePump, model: TrayMenu) -> Self {
        Self {
            owner: pump.wake_sender(),
            model,
            registration: TrayRegistration::default(),
            icon: None,
            _thread: PhantomData,
        }
    }

    /// Register on startup and once after each TaskbarCreated generation.
    /// A failed add leaves the generation eligible for retry.
    pub fn sync_shell(&mut self, shell_gen: u64) -> Result<bool, NativeError> {
        if self
            .registration
            .epoch()
            .is_some_and(|registered| shell_gen <= registered)
        {
            return Ok(false);
        }
        let hwnd = self.owner.live_handle()?.into();
        let replacement = self.replacement_icon()?;
        let mut data = data_for(hwnd, &self.model, self.icon_handle(replacement.as_ref()));
        let added = self.registration.ensure(shell_gen, || {
            let created = match notify(NIM_ADD, &data, "Shell_NotifyIconW(NIM_ADD)") {
                Ok(()) => true,
                Err(add_error) => {
                    // A COM reconnect can advance the epoch with the taskbar
                    // and its existing (HWND, ID) registration still live.
                    notify(NIM_MODIFY, &data, "Shell_NotifyIconW(NIM_MODIFY)")
                        .map_err(|_| add_error)?;
                    false
                }
            };
            data.Anonymous = NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            };
            if let Err(error) = notify(NIM_SETVERSION, &data, "Shell_NotifyIconW(NIM_SETVERSION)") {
                if created {
                    drop(notify(NIM_DELETE, &data, "Shell_NotifyIconW(NIM_DELETE)"));
                }
                return Err(error);
            }
            Ok(())
        })?;
        if replacement.is_some() {
            self.icon = replacement;
        }
        Ok(added)
    }

    pub fn update_menu(&mut self, menu: TrayMenu) -> Result<(), NativeError> {
        self.model = menu;
        self.refresh_dpi()
    }

    /// Refresh after a monitor/taskbar DPI change without re-registering.
    pub fn refresh_dpi(&mut self) -> Result<(), NativeError> {
        if self.registration.epoch().is_none() {
            return Ok(());
        }
        let hwnd = self.owner.live_handle()?.into();
        let replacement = self.replacement_icon()?;
        let data = data_for(hwnd, &self.model, self.icon_handle(replacement.as_ref()));
        notify(NIM_MODIFY, &data, "Shell_NotifyIconW(NIM_MODIFY)")?;
        if replacement.is_some() {
            self.icon = replacement;
        }
        Ok(())
    }

    fn icon_handle(&self, replacement: Option<&StatusIcon>) -> HICON {
        replacement
            .or(self.icon.as_ref())
            .map_or_else(HICON::default, |icon| icon.handle)
    }

    fn replacement_icon(&self) -> Result<Option<StatusIcon>, NativeError> {
        let pixels = tray_icon_pixels();
        let kind = self.model.icon;
        if self
            .icon
            .as_ref()
            .is_some_and(|icon| icon.kind == kind && icon.pixels == pixels)
        {
            return Ok(None);
        }
        StatusIcon::load(kind, pixels).map(Some)
    }

    /// Handle a version-4 callback on the STA after returning from WndProc.
    pub fn handle_callback(
        &self,
        wparam: usize,
        lparam: isize,
    ) -> Result<Option<TrayAction>, NativeError> {
        let payload = lparam as u32;
        if payload >> 16 != ICON_ID || self.registration.epoch().is_none() {
            return Ok(None);
        }
        match payload & 0xffff {
            NIN_SELECT | NIN_KEYSELECT => Ok(Some(TrayAction::ToggleDesktop)),
            WM_CONTEXTMENU => {
                let hwnd = self.owner.live_handle()?.into();
                let x = i32::from(wparam as i16);
                let y = i32::from((wparam >> 16) as i16);
                let point = if x == -1 && y == -1 {
                    if let Some(point) = icon_anchor(hwnd) {
                        point
                    } else {
                        let mut point = POINT::default();
                        // SAFETY: The writable point remains live through
                        // this pointer-position query on the owner STA.
                        unsafe { GetCursorPos(&mut point) }
                            .map_err(|error| win32_error("GetCursorPos", error))?;
                        point
                    }
                } else {
                    POINT { x, y }
                };
                show_menu(hwnd, &self.model, point)
            }
            _ => Ok(None),
        }
    }
}

impl Drop for NativeTray {
    fn drop(&mut self) {
        if self.registration.epoch().is_some()
            && let Ok(hwnd) = self.owner.live_handle()
        {
            let data = icon_identity(hwnd.into());
            drop(notify(NIM_DELETE, &data, "Shell_NotifyIconW(NIM_DELETE)"));
        }
    }
}

fn icon_identity(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    }
}

fn data_for(hwnd: HWND, model: &TrayMenu, icon: HICON) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_APP_TRAY_CALLBACK,
        hIcon: icon,
        ..icon_identity(hwnd)
    };
    let mut index = 0;
    for ch in "WSL Desktop Space — ".chars().chain(model.status.chars()) {
        if ch == '\0' || index + ch.len_utf16() >= data.szTip.len() {
            break;
        }
        index += ch.encode_utf16(&mut data.szTip[index..]).len();
    }
    data
}

fn notify(
    message: NOTIFY_ICON_MESSAGE,
    data: &NOTIFYICONDATAW,
    operation: &'static str,
) -> Result<(), NativeError> {
    // SAFETY: The initialized SDK record, borrowed HWND and any HICON remain
    // live through this call on the STA that owns the notification area icon.
    if unsafe { Shell_NotifyIconW(message, data) }.as_bool() {
        Ok(())
    } else {
        Err(win32_error(operation, E_FAIL.into()))
    }
}

fn tray_icon_pixels() -> i32 {
    // SAFETY: The system class name is static. The taskbar HWND is only
    // borrowed briefly for the DPI query, and the system DPI is a fallback.
    let dpi = unsafe {
        FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
            .ok()
            .map(|taskbar| GetDpiForWindow(taskbar))
            .filter(|dpi| *dpi != 0)
            .unwrap_or_else(|| GetDpiForSystem().max(96))
    };
    // SAFETY: Both metric queries take only value parameters.
    unsafe {
        GetSystemMetricsForDpi(SM_CXSMICON, dpi)
            .max(GetSystemMetricsForDpi(SM_CYSMICON, dpi))
            .max(16)
    }
}

#[repr(align(4))]
struct AlignedIcon<const SIZE: usize>([u8; SIZE]);

fn icon_bytes(kind: TrayIcon) -> &'static [u8] {
    macro_rules! embedded_icon {
        ($filename:literal) => {{
            const BYTES: &[u8] = include_bytes!(concat!("../../../assets/icons/", $filename));
            static ICON: AlignedIcon<{ BYTES.len() }> = AlignedIcon(*include_bytes!(concat!(
                "../../../assets/icons/",
                $filename
            )));
            &ICON.0
        }};
    }
    match kind {
        TrayIcon::Idle => embedded_icon!("idle.ico"),
        TrayIcon::Starting => embedded_icon!("starting.ico"),
        TrayIcon::Running => embedded_icon!("running.ico"),
        TrayIcon::Error => embedded_icon!("error.ico"),
    }
}

fn icon_resource(bytes: &[u8], desired: i32) -> Option<&[u8]> {
    let read_u32 =
        |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().expect("four-byte ICO field"));
    let entries = usize::from(u16::from_le_bytes([*bytes.get(4)?, *bytes.get(5)?]));
    if bytes.get(..4)? != [0, 0, 1, 0] {
        return None;
    }
    let table_end = 6 + entries * 16;
    let entry = bytes
        .get(6..table_end)?
        .as_chunks::<16>()
        .0
        .iter()
        .filter(|entry| entry[0] == entry[1] && entry[6..8] == [32, 0])
        .min_by_key(|entry| {
            let pixels = if entry[0] == 0 {
                256
            } else {
                i32::from(entry[0])
            };
            (pixels < desired, pixels.abs_diff(desired))
        })?;
    let length = read_u32(&entry[8..12]) as usize;
    let offset = read_u32(&entry[12..16]) as usize;
    if offset < table_end || !offset.is_multiple_of(4) {
        return None;
    }
    bytes.get(offset..offset.checked_add(length)?)
}

struct StatusIcon {
    kind: TrayIcon,
    pixels: i32,
    handle: HICON,
}

impl StatusIcon {
    fn load(kind: TrayIcon, pixels: i32) -> Result<Self, NativeError> {
        let resource =
            icon_resource(icon_bytes(kind), pixels).ok_or(NativeError::InvalidTrayIcon)?;
        // SAFETY: The selected 32-bit icon DIB is in bounds and DWORD-aligned
        // in a static allocation. User32 copies it into a new owned HICON.
        let handle = unsafe {
            CreateIconFromResourceEx(
                resource,
                true,
                0x0003_0000,
                pixels,
                pixels,
                IMAGE_FLAGS::default(),
            )
        }
        .map_err(|error| win32_error("CreateIconFromResourceEx", error))?;
        Ok(Self {
            kind,
            pixels,
            handle,
        })
    }
}

impl Drop for StatusIcon {
    fn drop(&mut self) {
        // SAFETY: This resource was created without LR_SHARED and is owned
        // on this thread. The tray no longer references it.
        drop(unsafe { DestroyIcon(self.handle) });
    }
}

fn icon_anchor(hwnd: HWND) -> Option<POINT> {
    let identifier = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    };
    // SAFETY: The owner HWND and fully initialized SDK record remain live
    // through this STA query. The result is copied by value.
    let rect = unsafe { Shell_NotifyIconGetRect(&identifier) }.ok()?;
    Some(POINT {
        x: rect.left + (rect.right - rect.left) / 2,
        y: rect.top,
    })
}

struct PopupMenu(HMENU);

impl Drop for PopupMenu {
    fn drop(&mut self) {
        // SAFETY: This transient menu is owned by the STA, which has finished
        // the modal menu loop before dropping it.
        drop(unsafe { DestroyMenu(self.0) });
    }
}

fn show_menu(
    hwnd: HWND,
    model: &TrayMenu,
    point: POINT,
) -> Result<Option<TrayAction>, NativeError> {
    // SAFETY: The newly created popup is owned by the calling STA.
    let menu = unsafe { CreatePopupMenu() }
        .map(PopupMenu)
        .map_err(|error| win32_error("CreatePopupMenu", error))?;
    let status: Vec<_> = model.status.encode_utf16().chain([0]).collect();
    // SAFETY: The menu belongs to this STA. AppendMenuW copies this
    // NUL-terminated string and does not retain its pointer.
    unsafe { AppendMenuW(menu.0, MF_STRING | MF_GRAYED, 0, PCWSTR(status.as_ptr())) }
        .map_err(|error| win32_error("AppendMenuW (status)", error))?;
    for (index, item) in model.items.iter().enumerate() {
        match item {
            TrayMenuItem::Separator => {
                // SAFETY: A separator uses no string pointer or borrowed data.
                unsafe { AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null()) }
            }
            TrayMenuItem::Action {
                label,
                enabled,
                checked,
                ..
            } => {
                let label: Vec<_> = label.encode_utf16().chain([0]).collect();
                let mut flags = MF_STRING;
                if !enabled {
                    flags |= MF_DISABLED | MF_GRAYED;
                }
                if *checked == Some(true) {
                    flags |= MF_CHECKED;
                }
                // SAFETY: AppendMenuW copies the live NUL-terminated label
                // into this STA-owned HMENU.
                unsafe { AppendMenuW(menu.0, flags, index + 1, PCWSTR(label.as_ptr())) }
            }
        }
        .map_err(|error| win32_error("AppendMenuW", error))?;
    }
    // SAFETY: The owner and menu belong to this STA. No Rust state is borrowed
    // mutably by the modal menu loop. User32 returns a command ID by value.
    let command = unsafe {
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenuEx(
            menu.0,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON).0,
            point.x,
            point.y,
            hwnd,
            None,
        )
        .0;
        drop(PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)));
        command
    };
    let item = usize::try_from(command)
        .ok()
        .and_then(|id| id.checked_sub(1))
        .and_then(|index| model.items.get(index));
    if item.is_none() {
        drop(notify(
            NIM_SETFOCUS,
            &icon_identity(hwnd),
            "Shell_NotifyIconW(NIM_SETFOCUS)",
        ));
    }
    Ok(match item {
        Some(TrayMenuItem::Action {
            action,
            enabled: true,
            ..
        }) => Some(*action),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_icon_layers_load_as_win32_resources() {
        for kind in [
            TrayIcon::Idle,
            TrayIcon::Starting,
            TrayIcon::Running,
            TrayIcon::Error,
        ] {
            let bytes = icon_bytes(kind);
            for size in [16, 20, 24, 32, 48] {
                let dib = icon_resource(bytes, size).unwrap();
                assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), size);
                assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), size * 2);
                assert_eq!(&dib[14..16], &[32, 0]);
                StatusIcon::load(kind, size).unwrap();
            }
        }
    }
}
