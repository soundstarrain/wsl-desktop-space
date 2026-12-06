use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use wsldesk_core::rpc::ClipboardBridgeStatus;
use wsldesk_win32::clipboard::MAX_CLIPBOARD_BYTES;

const MAX_HEADER_BYTES: usize = 65_536;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WindowsHeader {
    Set {
        seq: u64,
        #[serde(flatten)]
        selection: WindowsSelection,
    },
    Clear {
        seq: u64,
    },
    Close,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WindowsSelection {
    Text,
    Image { mime: ImageMime },
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
enum ImageMime {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/bmp")]
    Bmp,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum LinuxHeader {
    Status {
        status: ClipboardBridgeStatus,
        reason: Option<String>,
    },
    Set {
        seq: u64,
        #[serde(flatten)]
        selection: LinuxSelection,
    },
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LinuxSelection {
    Text,
    Image { bmp_len: usize, png_len: usize },
}

impl LinuxSelection {
    fn split_image(payload: &[u8], bmp_len: usize, png_len: usize) -> io::Result<(&[u8], &[u8])> {
        if bmp_len.checked_add(png_len) != Some(payload.len()) {
            return Err(invalid_frame(
                "clipboard BMP and PNG lengths do not match the payload",
            ));
        }
        Ok(payload.split_at(bmp_len))
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Frame<H> {
    header: H,
    payload: Vec<u8>,
}

fn read_frame<H: DeserializeOwned>(
    reader: &mut (impl Read + ?Sized),
) -> io::Result<Option<Frame<H>>> {
    let mut lengths = [0; 8];
    // A clean EOF is allowed only before the packet's first byte.
    loop {
        match reader.read(&mut lengths[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    reader.read_exact(&mut lengths[1..])?;
    let (header_len, payload_len) = lengths.split_at(4);
    let header_len =
        u32::from_be_bytes(header_len.try_into().expect("four header-length bytes")) as usize;
    let payload_len =
        u32::from_be_bytes(payload_len.try_into().expect("four payload-length bytes")) as usize;
    check_lengths(header_len, payload_len)?;
    let mut header = vec![0; header_len];
    reader.read_exact(&mut header)?;
    let header = serde_json::from_slice(&header)
        .map_err(|_| invalid_frame("invalid clipboard JSON header"))?;
    let mut payload = vec![0; payload_len];
    reader.read_exact(&mut payload)?;
    Ok(Some(Frame { header, payload }))
}

fn write_frame<H: Serialize>(
    writer: &mut (impl Write + ?Sized),
    frame: Frame<H>,
) -> io::Result<()> {
    let header = serde_json::to_vec(&frame.header).map_err(io::Error::other)?;
    check_lengths(header.len(), frame.payload.len())?;
    writer.write_all(&(header.len() as u32).to_be_bytes())?;
    writer.write_all(&(frame.payload.len() as u32).to_be_bytes())?;
    writer.write_all(&header)?;
    writer.write_all(&frame.payload)
}

fn check_lengths(header_len: usize, payload_len: usize) -> io::Result<()> {
    if header_len == 0 || header_len > MAX_HEADER_BYTES || payload_len > MAX_CLIPBOARD_BYTES {
        return Err(invalid_frame("invalid clipboard frame lengths"));
    }
    Ok(())
}

fn invalid_frame(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(windows)]
pub use native::HostClipboardBridge;

#[cfg(windows)]
mod native {
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::TrySendError;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use wsldesk_core::rpc::{ClipboardBridgeStatus, ClipboardStatus};
    use wsldesk_vdesk::WindowHandle;
    use wsldesk_win32::clipboard::{Clipboard, ClipboardRead, ClipboardWrite};

    use super::{
        Frame, ImageMime, LinuxHeader, LinuxSelection, WindowsHeader, WindowsSelection,
        invalid_frame, read_frame, write_frame,
    };
    use crate::wsl::{DEPLOY_DIRECTORY, PipeEvent, PipedProcess, WslTarget};

    type ClipboardProcess = PipedProcess<Frame<WindowsHeader>, Frame<LinuxHeader>>;

    #[derive(Default)]
    struct Signals {
        changed: AtomicBool,
        stopping: AtomicBool,
    }

    impl Signals {
        fn stopping(&self) -> bool {
            self.stopping.load(Ordering::Acquire)
        }
    }

    pub struct HostClipboardBridge {
        signals: Arc<Signals>,
        worker: Option<JoinHandle<()>>,
    }

    impl HostClipboardBridge {
        pub fn start(
            target: WslTarget,
            uid: Option<u32>,
            wayland_display: String,
            window_token: String,
            owner: WindowHandle,
            initial_sequence: u32,
            publish: impl Fn(ClipboardStatus, bool) + Send + 'static,
        ) -> io::Result<Self> {
            let signals = Arc::new(Signals::default());
            let worker_signals = Arc::clone(&signals);
            let worker = thread::Builder::new().name("wsldesk-clipboard".into()).spawn(move || {
                let report = |status, reason, terminal| {
                    publish(ClipboardStatus { window_token: window_token.clone(), status, reason }, terminal);
                };
                let result = (|| {
                    let clipboard = Clipboard::new(owner, initial_sequence).map_err(io::Error::other)?;
                    let path = format!("{DEPLOY_DIRECTORY}/clipboard_stdio.py");
                    let runtime = uid.map(|uid| format!("/run/user/{uid}"));
                    let mut args = vec!["python3", "-B", &path, "--wayland-display", &wayland_display];
                    if let Some(runtime) = &runtime {
                        args.extend(["--runtime-dir", runtime]);
                    }
                    let mut process = ClipboardProcess::spawn_with_reader(
                        target.exec_command(&args), thread::current(), 2, |writer, frame| write_frame(writer, frame),
                        |reader| read_frame(reader),
                    )?;
                    let result = serve(&mut process, clipboard, &worker_signals, &report);
                    if let Err(error) = &result {
                        tracing::debug!(%error, stderr = ?process.stderr_tail(), "Clipboard stdio transport stopped");
                    }
                    stop_process(&mut process);
                    result
                })();
                if let Err(error) = result && !worker_signals.stopping() {
                    report(ClipboardBridgeStatus::Degraded, Some(error.to_string()), true);
                }
            })?;
            Ok(Self {
                signals,
                worker: Some(worker),
            })
        }

        pub fn notify_windows_clipboard_changed(&self) {
            self.signals.changed.store(true, Ordering::Release);
            if let Some(worker) = &self.worker {
                worker.thread().unpark();
            }
        }

        pub fn stop(mut self) -> JoinHandle<()> {
            self.request_stop();
            self.worker
                .take()
                .expect("clipboard bridge owns its worker")
        }

        fn request_stop(&self) {
            if let Some(worker) = &self.worker {
                self.signals.stopping.store(true, Ordering::Release);
                worker.thread().unpark();
            }
        }
    }

    impl Drop for HostClipboardBridge {
        fn drop(&mut self) {
            self.request_stop();
        }
    }

    fn serve(
        process: &mut ClipboardProcess,
        mut clipboard: Clipboard,
        signals: &Signals,
        report: &impl Fn(ClipboardBridgeStatus, Option<String>, bool),
    ) -> io::Result<()> {
        let mut ready = false;
        let mut linux_sequence = None;
        let mut windows_sequence = 0_u64;
        let mut pending = None;
        while !signals.stopping() {
            if let Some(event) = process.next_event() {
                match event {
                    PipeEvent::Frame(Frame {
                        header: LinuxHeader::Status { status, reason },
                        payload,
                    }) => {
                        if !payload.is_empty() {
                            return Err(invalid_frame("clipboard status carries a payload"));
                        }
                        // A running helper can report a failed transfer and
                        // return to Ready on the next selection.
                        let terminal = status == ClipboardBridgeStatus::Disabled
                            || (status == ClipboardBridgeStatus::Degraded && !ready);
                        report(status, reason, terminal);
                        if terminal {
                            return Ok(());
                        }
                        ready = true;
                    }
                    PipeEvent::Frame(Frame {
                        header: LinuxHeader::Set { seq, selection },
                        payload,
                    }) => {
                        if ready
                            && linux_sequence.is_none_or(|last| seq > last)
                            && !signals.stopping()
                        {
                            linux_sequence = Some(seq);
                            let selection = match selection {
                                LinuxSelection::Text => {
                                    ClipboardWrite::Text(std::str::from_utf8(&payload).map_err(
                                        |_| invalid_frame("invalid UTF-8 in Linux clipboard text"),
                                    )?)
                                }
                                LinuxSelection::Image { bmp_len, png_len } => {
                                    let (bmp, png) =
                                        LinuxSelection::split_image(&payload, bmp_len, png_len)?;
                                    ClipboardWrite::Image { bmp, png }
                                }
                            };
                            if let Err(error) = clipboard.write(selection, || signals.stopping()) {
                                tracing::debug!(%error, "Could not publish the Linux clipboard selection");
                            }
                        }
                    }
                    PipeEvent::StdoutClosed => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Clipboard helper closed stdout",
                        ));
                    }
                    PipeEvent::ReadFailed(error) | PipeEvent::WriteFailed(error) => {
                        return Err(error);
                    }
                }
                continue;
            }
            if ready && signals.changed.swap(false, Ordering::AcqRel) {
                // An unread outgoing frame can be superseded before the writer accepts it.
                pending = match clipboard.read_change() {
                    Ok(Some(selection)) => {
                        windows_sequence += 1;
                        Some(windows_frame(selection, windows_sequence))
                    }
                    Ok(None) => pending,
                    Err(error) => {
                        tracing::debug!(%error, "Could not read the Windows clipboard selection");
                        None
                    }
                };
            }
            if signals.stopping() {
                break;
            }
            if let Some(frame) = pending.take() {
                match process.send(frame) {
                    Ok(()) => {}
                    Err(TrySendError::Full(frame)) => pending = Some(frame),
                    Err(TrySendError::Disconnected(_)) => {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "Clipboard helper closed stdin",
                        ));
                    }
                }
            }
            if pending.is_some() {
                thread::park_timeout(Duration::from_millis(15));
            } else {
                thread::park();
            }
        }
        Ok(())
    }

    fn windows_frame(selection: ClipboardRead, seq: u64) -> Frame<WindowsHeader> {
        let (selection, payload) = match selection {
            ClipboardRead::Clear => {
                return Frame {
                    header: WindowsHeader::Clear { seq },
                    payload: Vec::new(),
                };
            }
            ClipboardRead::Text(text) => (WindowsSelection::Text, text.into_bytes()),
            ClipboardRead::Png(bytes) => (
                WindowsSelection::Image {
                    mime: ImageMime::Png,
                },
                bytes,
            ),
            ClipboardRead::Dib(bytes) => (
                WindowsSelection::Image {
                    mime: ImageMime::Bmp,
                },
                bytes,
            ),
        };
        Frame {
            header: WindowsHeader::Set { seq, selection },
            payload,
        }
    }

    fn stop_process(process: &mut ClipboardProcess) {
        let _ = process.send(Frame {
            header: WindowsHeader::Close,
            payload: Vec::new(),
        });
        // A saturated writer still signals EOF after the queued writes.
        process.finish_input();
        let deadline = Instant::now() + Duration::from_millis(750);
        while Instant::now() < deadline && matches!(process.try_wait(), Ok(None)) {
            while process.next_event().is_some() {}
            thread::park_timeout(Duration::from_millis(25));
        }
        if let Err(error) = process.finish(true) {
            tracing::debug!(%error, "Could not reap the clipboard helper");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_frames_use_big_endian_lengths_and_keep_payload_binary() {
        let frame = Frame {
            header: WindowsHeader::Set {
                seq: 4,
                selection: WindowsSelection::Image {
                    mime: ImageMime::Bmp,
                },
            },
            payload: vec![0, 255, b'\n'],
        };
        let mut packet = Vec::new();
        write_frame(&mut packet, frame).unwrap();
        let json = br#"{"op":"set","seq":4,"kind":"image","mime":"image/bmp"}"#;
        assert_eq!(&packet[..4], &(json.len() as u32).to_be_bytes());
        assert_eq!(&packet[4..8], &[0, 0, 0, 3]);
        assert_eq!(&packet[8..8 + json.len()], json);
        assert_eq!(&packet[8 + json.len()..], &[0, 255, b'\n']);
        assert_eq!(
            read_frame::<WindowsHeader>(&mut packet.as_slice())
                .unwrap()
                .unwrap()
                .payload,
            [0, 255, b'\n']
        );
    }

    #[test]
    fn decodes_linux_status_text_and_paired_bmp_png_frames() {
        fn framed(header: &[u8], payload: &[u8]) -> Frame<LinuxHeader> {
            let packet = [
                &(header.len() as u32).to_be_bytes(),
                &(payload.len() as u32).to_be_bytes(),
                header,
                payload,
            ]
            .concat();
            read_frame(&mut packet.as_slice()).unwrap().unwrap()
        }
        let status = framed(br#"{"op":"status","status":"ready","reason":null}"#, b"");
        assert_eq!(
            status.header,
            LinuxHeader::Status {
                status: ClipboardBridgeStatus::Ready,
                reason: None
            }
        );
        let text = framed(
            br#"{"op":"set","kind":"text","seq":1}"#,
            "测试\n".as_bytes(),
        );
        assert_eq!(
            text.header,
            LinuxHeader::Set {
                seq: 1,
                selection: LinuxSelection::Text
            }
        );
        assert_eq!(text.payload, "测试\n".as_bytes());
        let image = framed(
            br#"{"op":"set","kind":"image","seq":2,"bmp_len":2,"png_len":3}"#,
            b"BMpng",
        );
        assert_eq!(
            image.header,
            LinuxHeader::Set {
                seq: 2,
                selection: LinuxSelection::Image {
                    bmp_len: 2,
                    png_len: 3
                }
            }
        );
        assert_eq!(
            LinuxSelection::split_image(&image.payload, 2, 3).unwrap(),
            (&b"BM"[..], &b"png"[..])
        );
        assert!(LinuxSelection::split_image(&image.payload, 2, 2).is_err());
        assert!(LinuxSelection::split_image(&image.payload, usize::MAX, 2).is_err());
    }

    #[test]
    fn rejects_oversized_and_truncated_frames_before_allocation() {
        assert!(check_lengths(MAX_HEADER_BYTES, MAX_CLIPBOARD_BYTES).is_ok());
        let read = |mut data: &[u8]| read_frame::<LinuxHeader>(&mut data);
        assert!(read(b"").unwrap().is_none());
        assert_eq!(read(&[0]).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        for (header_len, payload_len) in [
            (0, 0),
            (MAX_HEADER_BYTES + 1, 0),
            (1, MAX_CLIPBOARD_BYTES + 1),
        ] {
            let lengths = [
                (header_len as u32).to_be_bytes(),
                (payload_len as u32).to_be_bytes(),
            ]
            .concat();
            assert_eq!(
                read(&lengths).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        let mut packet = Vec::new();
        write_frame(
            &mut packet,
            Frame {
                header: LinuxHeader::Set {
                    seq: 1,
                    selection: LinuxSelection::Text,
                },
                payload: vec![1],
            },
        )
        .unwrap();
        assert_eq!(
            read(&packet[..packet.len() - 1]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}
