use std::io;

#[cfg(windows)]
pub use native::{SingleInstanceGuard, send_command};

pub const MAGIC: u64 = 0x5753_4C44_434D_4431;
pub const MAX_PAYLOAD_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteCommand {
    Toggle,
    Start,
    Stop,
    Restart,
    Wizard,
    Exit,
}

impl RemoteCommand {
    pub const fn payload(self) -> &'static [u8] {
        match self {
            Self::Toggle => b"--toggle",
            Self::Start => b"--start",
            Self::Stop => b"--stop",
            Self::Restart => b"--restart",
            Self::Wizard => b"--wizard",
            Self::Exit => b"--exit",
        }
    }

    pub fn decode(magic: u64, payload: &[u8]) -> Option<Self> {
        if magic != MAGIC || payload.is_empty() || payload.len() > MAX_PAYLOAD_BYTES {
            return None;
        }
        Some(match payload {
            b"--toggle" => Self::Toggle,
            b"--start" => Self::Start,
            b"--stop" => Self::Stop,
            b"--restart" => Self::Restart,
            b"--wizard" => Self::Wizard,
            b"--exit" => Self::Exit,
            _ => return None,
        })
    }
}

#[cfg(not(windows))]
pub fn send_command(_command: RemoteCommand) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "wsldesk IPC requires Windows",
    ))
}

#[cfg(windows)]
mod native {
    use std::thread;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, SetLastError, WIN32_ERROR,
        WPARAM,
    };
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT, SendMessageTimeoutW,
        WM_COPYDATA,
    };
    use windows::core::w;
    use wsldesk_win32::message_pump::{COORDINATOR_CLASS, COPYDATA_MAGIC, COPYDATA_MAX_BYTES};

    use super::{MAGIC, MAX_PAYLOAD_BYTES, RemoteCommand, io};

    const _: () = assert!(MAGIC == COPYDATA_MAGIC && MAX_PAYLOAD_BYTES == COPYDATA_MAX_BYTES);

    pub struct SingleInstanceGuard(HANDLE);

    impl SingleInstanceGuard {
        /// Hold a named mutex handle for the lifetime of the tray host.
        pub fn acquire() -> io::Result<Self> {
            // SAFETY: The Win32 bindings use the system ABI. The static UTF-16
            // name lives through the call. There is no thread-owned mutex lock,
            // and last error is read on this same creating thread.
            let (handle, already_exists) = unsafe {
                SetLastError(WIN32_ERROR(0));
                let handle = CreateMutexW(None, false, w!("Local\\wsl-desktop-space"))
                    .map_err(io::Error::other)?;
                (handle, GetLastError() == ERROR_ALREADY_EXISTS)
            };
            let guard = Self(handle);
            if already_exists {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "wsldesk is already running in this session",
                ))
            } else {
                Ok(guard)
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            // SAFETY: CloseHandle takes an opaque Win32 HANDLE by value. This
            // guard owns it and holds no thread-affine mutex acquisition.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub fn send_command(command: RemoteCommand) -> io::Result<()> {
        // The first invocation may hold the mutex while initializing COM.
        let deadline = Instant::now() + Duration::from_secs(2);
        let hwnd = loop {
            // SAFETY: FindWindowW reads the two static UTF-16 strings using
            // the Win32 ABI. The returned foreign HWND is only used by value.
            let result = unsafe { FindWindowW(COORDINATOR_CLASS, w!("WSL Desktop Space")) };
            if let Ok(hwnd) = result {
                break hwnd;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "no running wsldesk host. Launch wsldesk first",
                ));
            }
            thread::sleep(Duration::from_millis(40));
        };
        let mut payload = command.payload().to_vec();
        let message = COPYDATASTRUCT {
            dwData: usize::try_from(MAGIC).map_err(io::Error::other)?,
            cbData: payload.len() as u32,
            lpData: payload.as_mut_ptr().cast(),
        };
        let mut accepted = 0;
        // SAFETY: The synchronous Win32 WM_COPYDATA call marshals this ABI
        // struct and its live, read-only payload. Only the calling thread
        // uses this stack result slot. The receiver copies before returning.
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_COPYDATA,
                WPARAM(0),
                LPARAM(&raw const message as isize),
                SMTO_BLOCK | SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                5000,
                Some(&mut accepted),
            )
        };
        if sent.0 == 0 {
            return Err(io::Error::other("wsldesk did not respond to the command"));
        }
        if accepted == 0 {
            return Err(io::Error::other("wsldesk could not queue the command"));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub struct SingleInstanceGuard;

#[cfg(not(windows))]
impl SingleInstanceGuard {
    pub fn acquire() -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "single-instance guard requires Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_commands_round_trip() {
        for command in [
            RemoteCommand::Toggle,
            RemoteCommand::Start,
            RemoteCommand::Stop,
            RemoteCommand::Restart,
            RemoteCommand::Wizard,
            RemoteCommand::Exit,
        ] {
            assert_eq!(
                RemoteCommand::decode(MAGIC, command.payload()),
                Some(command)
            );
        }
    }

    #[test]
    fn copydata_magic_size_and_payload_are_checked() {
        assert_eq!(RemoteCommand::decode(MAGIC ^ 1, b"--start"), None);
        assert_eq!(
            RemoteCommand::decode(MAGIC, &[0; MAX_PAYLOAD_BYTES + 1]),
            None
        );
        assert_eq!(RemoteCommand::decode(MAGIC, &[0; MAX_PAYLOAD_BYTES]), None);
        for payload in [b"".as_slice(), b"--exit\0", b"--exit --start", b"\xff"] {
            assert_eq!(RemoteCommand::decode(MAGIC, payload), None);
        }
    }
}
