pub const MAX_CLIPBOARD_BYTES: usize = 25_165_824;

#[cfg(any(windows, test))]
fn decode_text(bytes: &[u8]) -> String {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .take_while(|&unit| unit != 0);
    char::decode_utf16(units)
        .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

#[cfg(any(windows, test))]
fn encode_text(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .take_while(|&unit| unit != 0)
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(any(windows, test))]
fn bitmap_dib(bmp: &[u8]) -> Option<&[u8]> {
    (bmp.len() > 14 && bmp.starts_with(b"BM")).then(|| &bmp[14..])
}

#[cfg(any(windows, test))]
struct SequenceNumber(u32);

#[cfg(any(windows, test))]
impl SequenceNumber {
    fn has_changed(&self, observed: u32) -> bool {
        self.0 != observed
    }

    fn record(&mut self, observed: u32) {
        self.0 = observed;
    }
}

#[cfg(windows)]
pub use native::{Clipboard, ClipboardListenerGuard, ClipboardRead, ClipboardWrite};

#[cfg(windows)]
mod native {
    use std::marker::PhantomData;
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Foundation::{
        GetLastError, GlobalFree, HANDLE, HGLOBAL, HWND, SetLastError, WIN32_ERROR,
    };
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, CountClipboardFormats, EmptyClipboard,
        GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::core::{Error, PCWSTR, w};
    use wsldesk_vdesk::WindowHandle;

    use super::{MAX_CLIPBOARD_BYTES, SequenceNumber, bitmap_dib, decode_text, encode_text};
    use crate::{NativeError, win32_error};

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIBV5: u32 = 17;

    pub struct ClipboardListenerGuard {
        hwnd: HWND,
        initial_sequence: u32,
        _sta: PhantomData<Rc<()>>,
    }

    impl ClipboardListenerGuard {
        pub fn install(owner: WindowHandle) -> Result<Self, NativeError> {
            let initial_sequence = clipboard_sequence_number();
            let hwnd = owner.into();
            // SAFETY: The Win32 ABI takes the live coordinator HWND by value.
            // The registering STA owns the window for the guard's lifetime.
            unsafe { AddClipboardFormatListener(hwnd) }
                .map_err(|error| win32_error("AddClipboardFormatListener", error))?;
            Ok(Self {
                hwnd,
                initial_sequence,
                _sta: PhantomData,
            })
        }

        pub fn initial_sequence(&self) -> u32 {
            self.initial_sequence
        }
    }

    impl Drop for ClipboardListenerGuard {
        fn drop(&mut self) {
            // SAFETY: This Win32 call unregisters the opaque HWND on the same
            // STA before the coordinator window is destroyed.
            let _ = unsafe { RemoveClipboardFormatListener(self.hwnd) };
        }
    }

    pub enum ClipboardRead {
        Clear,
        Text(String),
        Png(Vec<u8>),
        Dib(Vec<u8>),
    }

    pub enum ClipboardWrite<'a> {
        Text(&'a str),
        Image { bmp: &'a [u8], png: &'a [u8] },
    }

    /// Owned by the clipboard worker. It borrows the coordinator HWND by
    /// value as clipboard owner and opens each clipboard transaction here.
    pub struct Clipboard {
        owner: WindowHandle,
        sequence: SequenceNumber,
        png: u32,
        exclude_monitor: u32,
        viewer_ignore: u32,
        include_in_history: u32,
    }

    impl Clipboard {
        pub fn new(owner: WindowHandle, initial_sequence: u32) -> Result<Self, NativeError> {
            Ok(Self {
                owner,
                sequence: SequenceNumber(initial_sequence),
                png: register_format(w!("PNG"))?,
                exclude_monitor: register_format(w!(
                    "ExcludeClipboardContentFromMonitorProcessing"
                ))?,
                viewer_ignore: register_format(w!("Clipboard Viewer Ignore"))?,
                include_in_history: register_format(w!("CanIncludeInClipboardHistory"))?,
            })
        }

        pub fn read_change(&mut self) -> Result<Option<ClipboardRead>, NativeError> {
            if !self.sequence.has_changed(clipboard_sequence_number()) {
                return Ok(None);
            }
            let clipboard = OpenedClipboard::open(None)?;
            if !self.sequence.has_changed(clipboard_sequence_number()) {
                return Ok(None);
            }
            let selection = self.read_selection(&clipboard);
            // Delayed rendering can advance the sequence during GetClipboardData.
            self.sequence.record(clipboard_sequence_number());
            selection
        }

        fn read_selection(
            &self,
            clipboard: &OpenedClipboard,
        ) -> Result<Option<ClipboardRead>, NativeError> {
            if available(self.exclude_monitor)
                || available(self.viewer_ignore)
                || (available(self.include_in_history)
                    && !clipboard
                        .read(self.include_in_history, 64, |bytes| {
                            bytes.get(..4).is_some_and(|value| value != [0; 4])
                        })
                        .unwrap_or(false))
            {
                return Ok(None);
            }
            let read_dib = |format| {
                clipboard.read(format, MAX_CLIPBOARD_BYTES, |bytes| {
                    ClipboardRead::Dib(bytes.to_vec())
                })
            };
            let selection = if available(self.png) {
                clipboard.read(self.png, MAX_CLIPBOARD_BYTES, |bytes| {
                    ClipboardRead::Png(bytes.to_vec())
                })?
            } else if available(CF_DIBV5) {
                read_dib(CF_DIBV5)?
            } else if available(CF_DIB) {
                read_dib(CF_DIB)?
            } else if available(CF_UNICODETEXT) {
                let text =
                    clipboard.read(CF_UNICODETEXT, 2 * MAX_CLIPBOARD_BYTES + 2, decode_text)?;
                if text.len() > MAX_CLIPBOARD_BYTES {
                    return Err(NativeError::ClipboardData("UTF-8 text exceeds 24 MiB"));
                }
                ClipboardRead::Text(text)
            } else if clipboard.is_empty()? {
                ClipboardRead::Clear
            } else {
                return Ok(None);
            };
            Ok(Some(selection))
        }

        pub fn write(
            &mut self,
            selection: ClipboardWrite<'_>,
            stopping: impl FnOnce() -> bool,
        ) -> Result<(), NativeError> {
            // Allocate and validate before replacing the current selection.
            let (format, data, png) = match selection {
                ClipboardWrite::Text(text) => (
                    CF_UNICODETEXT,
                    GlobalMemory::copy_from(&encode_text(text))?,
                    None,
                ),
                ClipboardWrite::Image { bmp, png } => {
                    let dib = bitmap_dib(bmp)
                        .ok_or(NativeError::ClipboardData("missing BMP file header or DIB"))?;
                    let png = (!png.is_empty())
                        .then(|| GlobalMemory::copy_from(png))
                        .transpose()?;
                    (CF_DIB, GlobalMemory::copy_from(dib)?, png)
                }
            };
            let clipboard = OpenedClipboard::open(Some(self.owner.into()))?;
            if stopping() {
                return Ok(());
            }
            clipboard.empty()?;
            let result = clipboard.publish(format, data).and_then(|()| {
                if let Some(png) = png {
                    clipboard.publish(self.png, png)?;
                }
                Ok(())
            });
            // Record any change, including a partial write, while the clipboard is locked.
            self.sequence.record(clipboard_sequence_number());
            result
        }
    }

    fn clipboard_sequence_number() -> u32 {
        // SAFETY: The Win32 ABI takes no pointers and queries the caller's
        // window station. Both the registering STA and its worker may query it.
        unsafe { GetClipboardSequenceNumber() }
    }

    fn register_format(name: PCWSTR) -> Result<u32, NativeError> {
        // SAFETY: The Win32 ABI reads a static, NUL-terminated format name
        // during this worker-thread call and retains no pointer to it.
        let id = unsafe { RegisterClipboardFormatW(name) };
        (id != 0)
            .then_some(id)
            .ok_or_else(|| win32_error("RegisterClipboardFormatW", Error::from_thread()))
    }

    fn available(format: u32) -> bool {
        // SAFETY: Win32 reads a by-value format ID while this worker owns the
        // open clipboard. The call takes no pointers.
        unsafe { IsClipboardFormatAvailable(format) }.is_ok()
    }

    struct OpenedClipboard(PhantomData<Rc<()>>);

    impl OpenedClipboard {
        fn open(owner: Option<HWND>) -> Result<Self, NativeError> {
            for _ in 0..4 {
                // SAFETY: Win32 takes an optional opaque owner HWND by value.
                // The coordinator retains it while this worker serves the session.
                if unsafe { OpenClipboard(owner) }.is_ok() {
                    return Ok(Self(PhantomData));
                }
                thread::sleep(Duration::from_millis(15));
            }
            // SAFETY: Same Win32 ABI and live owner as the previous attempts.
            // This worker closes the clipboard after any successful open.
            unsafe { OpenClipboard(owner) }
                .map(|()| Self(PhantomData))
                .map_err(|error| win32_error("OpenClipboard", error))
        }

        fn read<T>(
            &self,
            format: u32,
            limit: usize,
            read: impl FnOnce(&[u8]) -> T,
        ) -> Result<T, NativeError> {
            // SAFETY: This worker holds the open clipboard. Win32 returns a
            // borrowed HGLOBAL for the selected memory-backed format.
            let data = unsafe { GetClipboardData(format) }
                .map_err(|error| win32_error("GetClipboardData", error))?;
            let handle = HGLOBAL(data.0);
            // SAFETY: The live HGLOBAL belongs to the clipboard and remains
            // valid while this worker holds the open clipboard guard.
            let size = unsafe { GlobalSize(handle) };
            if size == 0 || size > limit {
                return Err(NativeError::ClipboardData(
                    "clipboard format has an invalid size",
                ));
            }
            let data = LockedGlobal::new(&handle)?;
            // SAFETY: GlobalLock keeps the data pointer live for GlobalSize
            // bytes, and this worker owns the clipboard lock through the read.
            let bytes = unsafe { std::slice::from_raw_parts(data.address.as_ptr(), size) };
            Ok(read(bytes))
        }

        fn is_empty(&self) -> Result<bool, NativeError> {
            // SAFETY: The Win32 calls take no pointer arguments. They operate
            // on this worker's last error and the clipboard it has opened.
            let (count, error) = unsafe {
                SetLastError(WIN32_ERROR(0));
                (CountClipboardFormats(), GetLastError())
            };
            if count == 0 && error.0 != 0 {
                return Err(win32_error("CountClipboardFormats", error.into()));
            }
            Ok(count == 0)
        }

        fn empty(&self) -> Result<(), NativeError> {
            // SAFETY: The calling worker owns the open clipboard. The Win32
            // call takes no pointers and associates it with the supplied owner.
            unsafe { EmptyClipboard() }.map_err(|error| win32_error("EmptyClipboard", error))
        }

        fn publish(&self, format: u32, mut memory: GlobalMemory) -> Result<(), NativeError> {
            let handle = memory.0;
            // SAFETY: This worker holds the open clipboard and an unlocked,
            // live GMEM_MOVEABLE handle. Win32 owns it after a successful call.
            unsafe { SetClipboardData(format, Some(HANDLE(handle.0))) }
                .map_err(|error| win32_error("SetClipboardData", error))?;
            memory.0 = HGLOBAL::default();
            Ok(())
        }
    }

    impl Drop for OpenedClipboard {
        fn drop(&mut self) {
            // SAFETY: This worker holds the successful OpenClipboard call.
            // Win32 takes no pointers and releases the worker's lock.
            let _ = unsafe { CloseClipboard() };
        }
    }

    struct GlobalMemory(HGLOBAL);

    impl GlobalMemory {
        fn copy_from(bytes: &[u8]) -> Result<Self, NativeError> {
            // SAFETY: The Win32 ABI takes by-value flags and byte length. The
            // resulting allocation is exclusively owned by this worker.
            let memory = Self(
                unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len()) }
                    .map_err(|error| win32_error("GlobalAlloc", error))?,
            );
            {
                let data = LockedGlobal::new(&memory.0)?;
                // SAFETY: The lock keeps the newly allocated, non-overlapping
                // destination live for this worker's exact-length copy.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        data.address.as_ptr(),
                        bytes.len(),
                    )
                };
            }
            Ok(memory)
        }
    }

    impl Drop for GlobalMemory {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: This worker still owns the unlocked handle. Win32
                // takes it by value and frees it exactly once.
                let _ = unsafe { GlobalFree(Some(self.0)) };
            }
        }
    }

    struct LockedGlobal<'a> {
        handle: &'a HGLOBAL,
        address: NonNull<u8>,
    }

    impl<'a> LockedGlobal<'a> {
        fn new(handle: &'a HGLOBAL) -> Result<Self, NativeError> {
            // SAFETY: The borrowed Win32 handle is live for the call and for
            // the resulting guard on the worker that owns this transaction.
            let address = unsafe { GlobalLock(*handle) };
            let address = NonNull::new(address.cast())
                .ok_or_else(|| win32_error("GlobalLock", Error::from_thread()))?;
            Ok(Self { handle, address })
        }
    }

    impl Drop for LockedGlobal<'_> {
        fn drop(&mut self) {
            // SAFETY: Win32 receives the live borrowed HGLOBAL by value.
            // This worker releases its single matching lock here.
            let _ = unsafe { GlobalUnlock(*self.handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SequenceNumber, bitmap_dib, decode_text, encode_text};

    #[test]
    fn text_round_trips_utf16le_and_stops_at_the_first_nul() {
        let text = "行\n😀";
        let encoded = [0x4c, 0x88, 0x0a, 0, 0x3d, 0xd8, 0, 0xde, 0, 0];
        assert_eq!(encode_text(text), encoded);
        assert_eq!(encode_text(&format!("{text}\0trailing")), encoded);
        assert_eq!(
            decode_text(&[encoded.as_slice(), b"x\0\xff"].concat()),
            text
        );
        assert_eq!(decode_text(&[0x3d, 0xd8, 0, 0]), "�");
        assert_eq!(encode_text(""), [0, 0]);
    }

    #[test]
    fn strips_only_a_complete_bmp_file_header() {
        let mut bmp = *b"BM123456789012dib";
        assert_eq!(bitmap_dib(&bmp), Some(b"dib".as_slice()));
        assert_eq!(bitmap_dib(&bmp[..14]), None);
        assert_eq!(bitmap_dib(&bmp[..1]), None);
        bmp[0] = b'X';
        assert_eq!(bitmap_dib(&bmp), None);
    }

    #[test]
    fn echoes_and_startup_are_suppressed_without_ordering_sequence_numbers() {
        let mut seq = SequenceNumber(30);
        assert!(!seq.has_changed(30));
        assert!(seq.has_changed(31));
        seq.record(u32::MAX);
        assert!(!seq.has_changed(u32::MAX));
        assert!(seq.has_changed(0));
        seq.record(0);
        assert!(!seq.has_changed(0));
    }
}
