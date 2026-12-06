pub mod clipboard;
pub mod display;
pub mod exclusivity;
pub mod input;
pub mod splash;
pub mod tray;
pub mod window;

#[cfg(windows)]
pub mod keyboard_hook;
#[cfg(windows)]
pub mod message_pump;
#[cfg(windows)]
pub mod native_splash;
#[cfg(windows)]
pub mod native_tray;
#[cfg(windows)]
pub mod native_window;
#[cfg(windows)]
pub mod win_event;

#[cfg(windows)]
#[derive(Debug, thiserror::Error)]
pub enum NativeError {
    #[error("{operation} failed: {source}")]
    Win32 {
        operation: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("HWND {0:#x} is invalid or its owner changed")]
    StaleWindow(isize),
    #[error("HWND {0:#x} is not a top-level window")]
    NotTopLevel(isize),
    #[error("a keyboard hook is already active on this thread")]
    HookAlreadyInstalled,
    #[error("WinEvent hooks are already active on this thread")]
    WinEventHooksAlreadyInstalled,
    #[error("a console message pump is already installed")]
    ConsolePumpAlreadyInstalled,
    #[error("the coordinator window has been closed")]
    CoordinatorClosed,
    #[error("invalid dimensions for {0}")]
    InvalidGeometry(&'static str),
    #[error("invalid embedded tray icon")]
    InvalidTrayIcon,
    #[error("invalid clipboard data: {0}")]
    ClipboardData(&'static str),
    #[error("SendInput (VK {key:#04x}, {state:?}) sent no events: {source}")]
    KeyboardInjection {
        key: u16,
        state: input::KeyState,
        #[source]
        source: windows::core::Error,
    },
}

#[cfg(windows)]
fn win32_error(operation: &'static str, source: windows::core::Error) -> NativeError {
    NativeError::Win32 { operation, source }
}
