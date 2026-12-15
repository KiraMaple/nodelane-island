//! Validated keyboard navigation shortcut. Platform registration belongs to the window host.
use std::{fmt, str::FromStr};

// RegisterHotKey modifier bits and virtual-key codes, without a platform dependency.
const ALT: u8 = 0x01;
const CTRL: u8 = 0x02;
const SHIFT: u8 = 0x04;
const WIN: u8 = 0x08;
const SPACE: u8 = 0x20;
const LEFT: u8 = 0x25;
const UP: u8 = 0x26;
const RIGHT: u8 = 0x27;
const DOWN: u8 = 0x28;
const F1: u8 = 0x70;
const F24: u8 = F1 + 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    modifiers: u8,
    key: u8,
}

impl Default for Hotkey {
    fn default() -> Self {
        Self {
            modifiers: WIN | ALT,
            key: b'I',
        }
    }
}

impl Hotkey {
    /// Win32 MOD_* bits. Repeat handling is up to the registration owner.
    pub const fn modifiers(self) -> u32 {
        self.modifiers as u32
    }

    pub const fn vk(self) -> u32 {
        self.key as u32
    }
}

/// Disabling registration retains the configured binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotkeyConfig {
    pub enabled: bool,
    pub binding: Hotkey,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            binding: Hotkey::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyError {
    MissingModifier,
    RepeatedModifier,
    InvalidKey,
    Reserved,
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingModifier => "hotkey requires Win, Ctrl or Alt",
            Self::RepeatedModifier => "hotkey contains a duplicate modifier",
            Self::InvalidKey => "hotkey requires one letter, digit, arrow, F1–F24 or Space",
            Self::Reserved => "hotkey is reserved by the system",
        })
    }
}

impl std::error::Error for HotkeyError {}

impl FromStr for Hotkey {
    type Err = HotkeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let uppercase = s.to_ascii_uppercase();
        let mut modifiers = 0;
        let mut key = None;
        for part in uppercase.split('+').map(str::trim) {
            let bit = match part {
                "WIN" => WIN,
                "CTRL" => CTRL,
                "ALT" => ALT,
                "SHIFT" => SHIFT,
                _ => {
                    if part.is_empty() || key.replace(part).is_some() {
                        return Err(HotkeyError::InvalidKey);
                    }
                    continue;
                }
            };
            if modifiers & bit != 0 {
                return Err(HotkeyError::RepeatedModifier);
            }
            modifiers |= bit;
        }
        let key = key.ok_or(HotkeyError::InvalidKey)?;
        // Windows 为调试器保留 F12，即使带修饰键也不能注册。
        if matches!(key, "PRINTSCREEN" | "PRTSC" | "F12")
            || modifiers == WIN && matches!(key, "L" | "D")
            || modifiers == ALT && matches!(key, "TAB" | "F4")
            || modifiers == (CTRL | ALT) && matches!(key, "DEL" | "DELETE")
            || modifiers == (CTRL | SHIFT) && matches!(key, "ESC" | "ESCAPE")
        {
            return Err(HotkeyError::Reserved);
        }
        if modifiers & (WIN | CTRL | ALT) == 0 {
            return Err(HotkeyError::MissingModifier);
        }
        let key = match key {
            "SPACE" => SPACE,
            "LEFT" => LEFT,
            "UP" => UP,
            "RIGHT" => RIGHT,
            "DOWN" => DOWN,
            _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => key.as_bytes()[0],
            _ => key
                .strip_prefix('F')
                .filter(|n| !n.starts_with('0'))
                .and_then(|n| n.parse::<u8>().ok())
                .filter(|n| (1..=24).contains(n))
                .map(|n| F1 + n - 1)
                .ok_or(HotkeyError::InvalidKey)?,
        };
        Ok(Self { modifiers, key })
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (bit, label) in [(WIN, "Win"), (CTRL, "Ctrl"), (ALT, "Alt"), (SHIFT, "Shift")] {
            if self.modifiers & bit != 0 {
                write!(f, "{label}+")?;
            }
        }
        match self.key {
            SPACE => f.write_str("Space"),
            LEFT => f.write_str("Left"),
            UP => f.write_str("Up"),
            RIGHT => f.write_str("Right"),
            DOWN => f.write_str("Down"),
            F1..=F24 => write!(f, "F{}", self.key - F1 + 1),
            key => write!(f, "{}", char::from(key)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_round_trip_and_expose_registration_codes() {
        assert_eq!(
            HotkeyConfig::default().binding,
            "Win+Alt+I".parse().unwrap()
        );
        for (s, label, modifiers, vk) in [
            ("  Alt + wIn + i  ", "Win+Alt+I", 9, 0x49),
            ("Shift+Ctrl+9", "Ctrl+Shift+9", 6, 0x39),
            ("ctrl+alt+space", "Ctrl+Alt+Space", 3, 0x20),
            ("Alt+Left", "Alt+Left", 1, 0x25),
            ("Alt+Up", "Alt+Up", 1, 0x26),
            ("Ctrl+Right", "Ctrl+Right", 2, 0x27),
            ("Win+Down", "Win+Down", 8, 0x28),
            ("Alt+F1", "Alt+F1", 1, 0x70),
            ("ctrl+f24", "Ctrl+F24", 2, 0x87),
        ] {
            let key = s.parse::<Hotkey>().unwrap();
            assert_eq!((key.modifiers(), key.vk()), (modifiers, vk), "{s}");
            assert_eq!(key.to_string(), label);
            assert_eq!(label.parse(), Ok(key));
        }
    }

    #[test]
    fn rejects_reserved_incomplete_and_ambiguous_bindings() {
        for reserved in [
            "Ctrl+Alt+Del",
            "win+l",
            "Alt+Tab",
            "Alt+F4",
            "Win+D",
            "Ctrl+Shift+Esc",
            "PrintScreen",
            "Ctrl+PrintScreen",
            "F12",
            "Ctrl+F12",
            "Win + Alt + Shift + f12",
        ] {
            assert_eq!(
                reserved.parse::<Hotkey>(),
                Err(HotkeyError::Reserved),
                "{reserved}"
            );
        }
        for invalid in [
            "",
            "I",
            "Shift+A",
            "Shift+F1",
            "Ctrl",
            "Win+Alt",
            "Ctrl++A",
            "Ctrl+A+",
            "Ctrl+Ctrl+I",
            "Ctrl+Alt+A+Z",
            "Ctrl+Foo",
            "Ctrl+F0",
            "Ctrl+F01",
            "Ctrl+F25",
            "Ctrl+,",
            "Ctrl+中",
            "Ctrl+Escape",
            "Option+I",
        ] {
            assert!(invalid.parse::<Hotkey>().is_err(), "{invalid}");
        }
    }
}
