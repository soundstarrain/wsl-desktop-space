use std::collections::VecDeque;

use serde_json::Value;
use wsldesk_core::rpc::{MAX_LOG_LINE_BYTES, sanitize_log_tail};

pub const STDERR_TAIL_LINES: usize = 50;
const MAX_RAW_LINE_BYTES: usize = 4 * MAX_LOG_LINE_BYTES;
const TRUNCATED: &str = "[stderr line truncated]";

#[derive(Clone, Copy, Default)]
enum Encoding {
    #[default]
    Undecided,
    Utf8,
    Utf16Le,
}

/// WSL emits UTF-16LE notices and the agent emits UTF-8 JSON objects. Detect
/// the encoding per line so a notice can be followed immediately by agent logs.
/// Only complete code units are decoded, even when reads split them.
#[derive(Default)]
pub struct StderrDecoder {
    encoding: Encoding,
    raw: Vec<u8>,
    raw_len: usize,
    previous: u8,
    tail: VecDeque<String>,
}

impl StderrDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.raw_len < MAX_RAW_LINE_BYTES {
                self.raw.push(byte);
            }
            self.raw_len += 1;
            if self.raw_len == 2 && self.raw == [0, 0] {
                // Some native messages use a UTF-16 NUL separator.
                self.reset_line();
                continue;
            }

            if matches!(self.encoding, Encoding::Undecided) {
                if byte == 0 || self.raw.starts_with(&[0xff, 0xfe]) {
                    self.encoding = Encoding::Utf16Le;
                } else if starts_json_object(&self.raw) {
                    self.encoding = Encoding::Utf8;
                } else if self.raw_len == MAX_RAW_LINE_BYTES {
                    self.encoding = guess_encoding(&self.raw);
                }
            }

            let end_of_line = match self.encoding {
                Encoding::Utf8 => byte == b'\n',
                Encoding::Utf16Le => {
                    self.raw_len.is_multiple_of(2) && self.previous == b'\n' && byte == 0
                }
                Encoding::Undecided => false,
            };
            self.previous = byte;
            if end_of_line {
                self.finish();
            }
        }
    }

    /// Flush the final line on EOF, including a notice without a terminating LF.
    pub fn finish(&mut self) {
        if self.raw_len == 0 {
            return;
        }
        if self.raw_len > MAX_RAW_LINE_BYTES {
            self.remember(TRUNCATED.into());
        } else {
            let encoding = match self.encoding {
                Encoding::Undecided => guess_encoding(&self.raw),
                encoding => encoding,
            };
            let decoded = match encoding {
                Encoding::Utf16Le => decode_utf16(&self.raw),
                _ => String::from_utf8_lossy(&self.raw).into_owned(),
            };
            for line in decoded.lines() {
                let line = line.trim_start_matches('\u{feff}').trim_end_matches('\0');
                if !line.is_empty() {
                    self.remember(sanitize(line));
                }
            }
        }
        self.reset_line();
    }

    pub fn tail(&self) -> Vec<String> {
        self.tail.iter().cloned().collect()
    }

    fn reset_line(&mut self) {
        self.raw.clear();
        self.raw_len = 0;
        self.previous = 0;
        self.encoding = Encoding::Undecided;
    }

    fn remember(&mut self, line: String) {
        if self.tail.len() == STDERR_TAIL_LINES {
            self.tail.pop_front();
        }
        self.tail.push_back(line);
    }
}

fn starts_json_object(raw: &[u8]) -> bool {
    let raw = raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(raw);
    raw.trim_ascii_start()
        .strip_prefix(b"{")
        .is_some_and(|rest| matches!(rest.trim_ascii_start().first(), Some(b'"' | b'}')))
}

fn guess_encoding(raw: &[u8]) -> Encoding {
    if raw.len().is_multiple_of(2) && std::str::from_utf8(raw).is_err() {
        Encoding::Utf16Le
    } else {
        Encoding::Utf8
    }
}

fn decode_utf16(raw: &[u8]) -> String {
    let (pairs, remainder) = raw.as_chunks::<2>();
    let mut text: String = char::decode_utf16(pairs.iter().copied().map(u16::from_le_bytes))
        .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if !remainder.is_empty() {
        text.push(char::REPLACEMENT_CHARACTER);
    }
    text
}

fn sanitize(line: &str) -> String {
    if line.len() > MAX_LOG_LINE_BYTES {
        return TRUNCATED.into();
    }
    if contains_input_payload(line)
        || (line.contains('\\')
            && serde_json::from_str::<Value>(line).is_ok_and(|value| json_contains_payload(&value)))
    {
        return "[redacted]".into();
    }
    let line = line.replace(
        [
            '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}',
            '\u{2068}', '\u{2069}',
        ],
        " ",
    );
    sanitize_log_tail(&[line]).pop().unwrap_or_default()
}

fn json_contains_payload(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| contains_input_payload(key) || json_contains_payload(value)),
        Value::Array(items) => items.iter().any(json_contains_payload),
        Value::String(text) => contains_input_payload(text),
        _ => false,
    }
}

fn contains_input_payload(text: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
        .any(|word| {
            matches!(
                word,
                "clipboard"
                    | "keystroke"
                    | "keystrokes"
                    | "keycode"
                    | "key_code"
                    | "key-code"
                    | "key_data"
                    | "scan_code"
                    | "raw_key"
                    | "keyboard_input"
            ) || word.starts_with("clipboard_") && word != "clipboard_status"
        })
}
