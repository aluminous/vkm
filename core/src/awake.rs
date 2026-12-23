//! Keep-awake: which hosts get a little input of the dongle's own, what it
//! is, and when.

use core::fmt::Write;

/// Which hosts are kept awake. Stored as a number: keep the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwakeMode {
    Off,
    Active,
    /// The hosts not in use, for as long as the one in use gets input: they
    /// stay awake while it does, and all go to sleep when nobody is there.
    Dynamic,
    All,
}

impl AwakeMode {
    pub const ALL: [AwakeMode; 4] = [AwakeMode::Off, AwakeMode::Active, AwakeMode::Dynamic, AwakeMode::All];

    pub fn name(self) -> &'static str {
        match self {
            AwakeMode::Off => "off",
            AwakeMode::Active => "active",
            AwakeMode::Dynamic => "dynamic",
            AwakeMode::All => "all",
        }
    }

    pub fn from_index(i: u8) -> Self {
        *Self::ALL.get(i as usize).unwrap_or(&AwakeMode::Off)
    }

    /// Whether a host gets input now, if it is one of those chosen. `quiet` is how long ago it last got
    /// any, ours included, `input` how long ago somebody last used any host,
    /// and `wait` how long a host is left alone, all in milliseconds.
    pub fn due(self, in_use: bool, quiet: u32, input: u32, wait: u32) -> bool {
        let chosen = match self {
            AwakeMode::Off => false,
            AwakeMode::Active => in_use,
            // Once per piece of news: not again until there is more input.
            AwakeMode::Dynamic => !in_use && input < quiet,
            AwakeMode::All => true,
        };
        chosen && quiet >= wait
    }
}

/// Hosts as a set: bit 0 is USB, bit n Bluetooth host n.
pub const ALL_HOSTS: u8 = 0xFF;

/// The hosts named by the rest of a line (`usb`, `ble2` or just `2`); all of
/// them if there are none.
pub fn parse_hosts<'a>(names: impl Iterator<Item = &'a str>) -> Option<u8> {
    let mut hosts = 0;
    for name in names {
        hosts |= match name {
            "usb" => 1,
            _ => match name.strip_prefix("ble").unwrap_or(name).parse::<u8>() {
                Ok(n @ 1..=7) => 1 << n,
                _ => return None,
            },
        };
    }
    Some(if hosts == 0 { ALL_HOSTS } else { hosts })
}

/// What a host is kept awake with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwakeWith {
    /// A small pointer movement and back.
    Mouse,
    /// A tap of this key (keyboard page usage, modifiers included).
    Key(u8),
    /// Both, for when some hosts only react to one and some to the other.
    Both(u8),
}

const F13: u8 = 0x68;
const KEYS: [(&str, u8); 4] = [("ctrl", 0xE0), ("shift", 0xE1), ("alt", 0xE2), ("gui", 0xE3)];

impl AwakeWith {
    /// The key if none is named. By itself it does nothing on common systems,
    /// where Shift can bring up Sticky Keys and GUI opens a menu.
    pub const CTRL: AwakeWith = AwakeWith::Key(0xE0);

    /// The key that is tapped, if any.
    pub fn key(self) -> Option<u8> {
        match self {
            AwakeWith::Mouse => None,
            AwakeWith::Key(key) | AwakeWith::Both(key) => Some(key),
        }
    }

    /// Whether the pointer is moved.
    pub fn mouse(self) -> bool {
        !matches!(self, AwakeWith::Key(_))
    }

    /// As stored: the key, where no key has the number 0, and whether the
    /// pointer moves as well. Two bytes because earlier firmware stored the
    /// first one alone.
    pub fn to_bytes(self) -> (u8, bool) {
        (self.key().unwrap_or(0), self.mouse())
    }

    pub fn from_bytes(key: u8, mouse: bool) -> Self {
        match (key, mouse) {
            (0x04..=0xE7, false) => AwakeWith::Key(key),
            (0x04..=0xE7, true) => AwakeWith::Both(key),
            _ => AwakeWith::Mouse,
        }
    }

    /// The same key with the pointer movement, or without it.
    pub fn with_mouse(self, mouse: bool) -> Self {
        match (self.key(), mouse) {
            (Some(key), true) => AwakeWith::Both(key),
            (Some(key), false) => AwakeWith::Key(key),
            (None, _) => AwakeWith::Mouse,
        }
    }

    /// A key by name (ctrl, shift, alt, gui, f13 to f24) or usage (0x..).
    pub fn parse_key(name: &str) -> Option<Self> {
        if let Some((_, key)) = KEYS.iter().find(|(n, _)| *n == name) {
            return Some(AwakeWith::Key(*key));
        }
        if let Some(hex) = name.strip_prefix("0x") {
            let key = u8::from_str_radix(hex, 16).ok()?;
            return matches!(key, 0x04..=0xE7).then_some(AwakeWith::Key(key));
        }
        let n = name.strip_prefix('f')?.parse::<u8>().ok()?;
        (13..=24).contains(&n).then(|| AwakeWith::Key(F13 + n - 13))
    }

    /// As typed after `awake with`.
    pub fn write(self, out: &mut impl Write) -> core::fmt::Result {
        let (word, key) = match self {
            AwakeWith::Mouse => return out.write_str("mouse"),
            AwakeWith::Key(key) => ("key", key),
            AwakeWith::Both(key) => ("both", key),
        };
        match KEYS.iter().find(|(_, k)| *k == key) {
            Some((name, _)) => write!(out, "{word} {name}"),
            None if (F13..F13 + 12).contains(&key) => write!(out, "{word} f{}", key - F13 + 13),
            None => write!(out, "{word} 0x{key:02x}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_follows_the_host_in_use() {
        let due = |in_use, quiet, input| AwakeMode::Dynamic.due(in_use, quiet, input, 60_000);
        // Somebody is typing elsewhere.
        assert!(due(false, 60_000, 10));
        assert!(!due(false, 59_999, 10));
        assert!(!due(true, 60_000, 10));
        // Nobody has touched anything since this host's last input, whether
        // that was ours, theirs, or never.
        assert!(!due(false, 60_000, 60_000));
        assert!(!due(false, 60_000, 90_000));
        // Input after that counts even if it has stopped again.
        assert!(due(false, 60_000, 50_000));
    }

    #[test]
    fn other_modes() {
        assert!(!AwakeMode::Off.due(true, 99_999, 0, 60_000));
        assert!(AwakeMode::Active.due(true, 60_000, 60_000, 60_000));
        assert!(!AwakeMode::Active.due(false, 60_000, 0, 60_000));
        assert!(AwakeMode::All.due(false, 60_000, 90_000, 60_000));
        for (i, mode) in AwakeMode::ALL.into_iter().enumerate() {
            assert_eq!(mode as usize, i);
        }
    }

    #[test]
    fn hosts_by_name_or_number() {
        assert_eq!(parse_hosts("".split_ascii_whitespace()), Some(ALL_HOSTS));
        assert_eq!(parse_hosts("usb ble1 3".split_ascii_whitespace()), Some(0b1011));
        assert_eq!(parse_hosts("ble1 ble1".split_ascii_whitespace()), Some(0b10));
        for bad in ["ble0", "0", "8", "usb1", "all"] {
            assert_eq!(parse_hosts(bad.split_ascii_whitespace()), None, "{bad}");
        }
    }

    #[test]
    fn inputs_round_trip() {
        for (name, with) in [
            ("shift", AwakeWith::Key(0xE1)),
            ("ctrl", AwakeWith::CTRL),
            ("f13", AwakeWith::Key(0x68)),
            ("f24", AwakeWith::Key(0x73)),
            ("0x47", AwakeWith::Key(0x47)),
        ] {
            assert_eq!(AwakeWith::parse_key(name), Some(with));
            for (word, with) in [("key ", with), ("both ", with.with_mouse(true))] {
                let (key, mouse) = with.to_bytes();
                assert_eq!(AwakeWith::from_bytes(key, mouse), with);
                let mut s = heapless::String::<16>::new();
                with.write(&mut s).unwrap();
                assert_eq!(s.strip_prefix(word), Some(name));
            }
        }
        assert_eq!(AwakeWith::from_bytes(0, true), AwakeWith::Mouse);
        // Earlier firmware stored the key alone: none meant the mouse.
        assert_eq!(AwakeWith::from_bytes(0, false), AwakeWith::Mouse);
        assert_eq!(AwakeWith::Both(0xE0).with_mouse(false), AwakeWith::CTRL);
        assert_eq!((AwakeWith::Mouse.mouse(), AwakeWith::CTRL.mouse(), AwakeWith::Both(0xE0).mouse()), (true, false, true));
        for bad in ["", "f12", "f25", "0x01", "0xe8", "a"] {
            assert_eq!(AwakeWith::parse_key(bad), None, "{bad}");
        }
    }
}
