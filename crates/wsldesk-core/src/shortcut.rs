use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutAction {
    TaskSwitchNext,
    TaskSwitchPrevious,
    LauncherActivate,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShortcutKey {
    Letter(char),
    Digit(u8),
    Function(u8),
    Backspace,
    Tab,
    Enter,
    Escape,
    Space,
    PageUp,
    PageDown,
    End,
    Home,
    Left,
    Up,
    Right,
    Down,
    PrintScreen,
    Insert,
    Delete,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Shortcut {
    modifiers: Modifiers,
    key: ShortcutKey,
}

impl Shortcut {
    pub const EMERGENCY: Self = Self {
        modifiers: Modifiers {
            ctrl: true,
            alt: true,
            shift: true,
            win: false,
        },
        key: ShortcutKey::Escape,
    };

    pub fn matches(self, modifiers: Modifiers, key: ShortcutKey) -> bool {
        self.modifiers == modifiers && self.key == key
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
#[error("expected one or more distinct Ctrl, Alt, Shift or Win modifiers followed by a key")]
pub struct ShortcutError;

impl FromStr for Shortcut {
    type Err = ShortcutError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (prefix, key) = value.rsplit_once('+').ok_or(ShortcutError)?;
        let mut modifiers = Modifiers::default();
        for modifier in prefix.split('+') {
            let flag = match modifier.trim().to_ascii_lowercase().as_str() {
                "ctrl" => &mut modifiers.ctrl,
                "alt" => &mut modifiers.alt,
                "shift" => &mut modifiers.shift,
                "win" => &mut modifiers.win,
                _ => return Err(ShortcutError),
            };
            if *flag {
                return Err(ShortcutError);
            }
            *flag = true;
        }
        Ok(Self {
            modifiers,
            key: key.trim().parse()?,
        })
    }
}

impl TryFrom<String> for Shortcut {
    type Error = ShortcutError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Shortcut> for String {
    fn from(shortcut: Shortcut) -> Self {
        shortcut.to_string()
    }
}

impl fmt::Display for Shortcut {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let modifiers = self.modifiers;
        for (present, label) in [
            (modifiers.ctrl, "Ctrl+"),
            (modifiers.alt, "Alt+"),
            (modifiers.win, "Win+"),
            (modifiers.shift, "Shift+"),
        ] {
            if present {
                formatter.write_str(label)?;
            }
        }
        self.key.fmt(formatter)
    }
}

impl FromStr for ShortcutKey {
    type Err = ShortcutError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let name = value.to_ascii_uppercase();
        let key = match name.as_str() {
            "BACKSPACE" => Self::Backspace,
            "TAB" => Self::Tab,
            "ENTER" => Self::Enter,
            "ESC" | "ESCAPE" => Self::Escape,
            "SPACE" => Self::Space,
            "PAGEUP" => Self::PageUp,
            "PAGEDOWN" => Self::PageDown,
            "END" => Self::End,
            "HOME" => Self::Home,
            "LEFT" => Self::Left,
            "UP" => Self::Up,
            "RIGHT" => Self::Right,
            "DOWN" => Self::Down,
            "PRINTSCREEN" => Self::PrintScreen,
            "INSERT" => Self::Insert,
            "DELETE" => Self::Delete,
            _ => match name.as_bytes() {
                [letter @ b'A'..=b'Z'] => Self::Letter(char::from(*letter)),
                [digit @ b'0'..=b'9'] => Self::Digit(*digit - b'0'),
                _ => {
                    let number = name
                        .strip_prefix('F')
                        .and_then(|digits| digits.parse::<u8>().ok())
                        .filter(|number| (1..=24).contains(number))
                        .ok_or(ShortcutError)?;
                    Self::Function(number)
                }
            },
        };
        Ok(key)
    }
}

impl fmt::Display for ShortcutKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Letter(letter) => return write!(formatter, "{letter}"),
            Self::Digit(digit) => return write!(formatter, "{digit}"),
            Self::Function(number) => return write!(formatter, "F{number}"),
            Self::Backspace => "Backspace",
            Self::Tab => "Tab",
            Self::Enter => "Enter",
            Self::Escape => "Esc",
            Self::Space => "Space",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::End => "End",
            Self::Home => "Home",
            Self::Left => "Left",
            Self::Up => "Up",
            Self::Right => "Right",
            Self::Down => "Down",
            Self::PrintScreen => "PrintScreen",
            Self::Insert => "Insert",
            Self::Delete => "Delete",
        };
        formatter.write_str(name)
    }
}
