use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::size_of;
use std::rc::Rc;

use windows::Win32::Foundation::{ERROR_SUCCESS, S_FALSE, S_OK};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows::core::w;

use crate::{OsBuildVersion, Result, VDeskError};

/// Owns one successful STA initialization on the host's message-pump thread.
/// Declare this before the pump and adapter so that COM references drop first.
pub struct ComStaGuard(PhantomData<Rc<()>>);

impl ComStaGuard {
    pub fn initialize(version: OsBuildVersion) -> Result<Self> {
        // SAFETY: The reserved pointer is null. This initializes only the
        // calling thread, which retains the matching uninitialization guard.
        let status = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        match status {
            S_OK | S_FALSE => Ok(Self(PhantomData)),
            _ => Err(VDeskError::Com {
                version,
                operation: "CoInitializeEx(STA)",
                hresult: status.0 as u32,
            }),
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        // SAFETY: This !Send guard exists only for S_OK/S_FALSE and balances
        // one initialization on the same thread after its COM users have dropped.
        unsafe { CoUninitialize() };
    }
}

#[repr(C)]
struct RtlOsVersionInfo {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform_id: u32,
    service_pack: [u16; 128],
}

#[link(name = "ntdll")]
// SAFETY: RtlGetVersion uses the system ABI and takes a caller-owned writable
// RTL_OSVERSIONINFOW for the duration of the call on the querying thread.
unsafe extern "system" {
    fn RtlGetVersion(info: *mut RtlOsVersionInfo) -> i32;
}

pub(super) fn detect_version() -> Result<OsBuildVersion> {
    let mut info = RtlOsVersionInfo {
        size: size_of::<RtlOsVersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        service_pack: [0; 128],
    };
    // SAFETY: info has RTL_OSVERSIONINFOW layout and its size field describes
    // the entire writable, initialized value for the duration of the call.
    let status = unsafe { RtlGetVersion(&mut info) };
    if status < 0 {
        return Err(VDeskError::VersionQueryFailed(status as u32));
    }
    Ok(OsBuildVersion {
        major: info.major,
        minor: info.minor,
        build: info.build,
        ubr: update_build_revision(),
    })
}

fn update_build_revision() -> Option<u32> {
    let mut revision = 0_u32;
    let mut data_size = size_of::<u32>() as u32;
    // SAFETY: The key and value names are NUL-terminated. The DWORD restriction
    // and byte count bound RegGetValueW to the live four-byte output buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            w!("UBR"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut revision as *mut u32).cast::<c_void>()),
            Some(&mut data_size),
        )
    };
    (status == ERROR_SUCCESS).then_some(revision)
}
