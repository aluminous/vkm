//! The control console: a line editor with history and tab completion, and
//! the command grammar. Transport-agnostic — the firmware feeds it bytes
//! from USB serial or Bluetooth and writes its output wherever it likes.

use core::fmt::Write;

use heapless::{String, Vec};

use crate::awake::{parse_hosts, AwakeMode, AwakeWith};
use crate::hotkey::{divert, Does, MAX_HOTKEYS};

pub const PROMPT: &str = "vkm> ";
pub const LINE_MAX: usize = 96;
const HISTORY: usize = 4;

pub type Line = String<LINE_MAX>;

/// One word of the command grammar.
pub struct Node {
    pub name: &'static str,
    pub help: &'static str,
    /// Placeholder shown for a free-form argument, or "" if there is none.
    pub arg: &'static str,
    pub sub: &'static [Node],
}

const fn leaf(name: &'static str, arg: &'static str, help: &'static str) -> Node {
    Node { name, help, arg, sub: &[] }
}

const fn group(name: &'static str, help: &'static str, sub: &'static [Node]) -> Node {
    Node { name, help, arg: "", sub }
}

/// The command tree. `help` and tab completion are generated from it.
pub static COMMANDS: &[Node] = &[
    leaf("help", "", "show this list"),
    leaf("status", "", "connections, active host, switch key"),
    leaf("json", "", "the status as one line of JSON, for configuration tools"),
    group(
        "device",
        "keyboards and mice (inputs)",
        &[
            leaf("scan", "[seconds]", "look for Bluetooth LE keyboards and mice in pairing mode"),
            leaf("pair", "<n>", "pair with entry n of the last scan"),
            leaf("list", "", "show paired input devices"),
            leaf("forget", "<slot>", "remove a paired input device"),
        ],
    ),
    group(
        "host",
        "computers that receive input (outputs)",
        &[
            leaf("pair", "", "let a new computer pair over Bluetooth for 2 minutes"),
            leaf("list", "", "show hosts"),
            leaf("forget", "<slot>", "remove a paired Bluetooth host"),
            leaf("disable", "<slot>", "turn a Bluetooth host away without forgetting its pairing"),
            leaf("enable", "<slot>", "let it connect again"),
        ],
    ),
    group(
        "switch",
        "choose which host receives input",
        &[
            leaf("recent", "", "the host used before this one (what the button does)"),
            leaf("next", "", "the next connected host"),
            leaf("usb", "", "the USB host"),
            leaf("ble1", "", "Bluetooth host 1"),
            leaf("ble2", "", "Bluetooth host 2"),
            leaf("ble3", "", "Bluetooth host 3"),
            leaf("ble4", "", "Bluetooth host 4"),
        ],
    ),
    group(
        "hotkey",
        "keys and buttons that make the dongle switch hosts and more",
        &[
            leaf("record", "<action>", "what is pressed next does: recent, next, usb, ble1-ble4 or awake"),
            leaf("list", "", "show the hotkeys"),
            leaf("set", "<n> <action>", "change what hotkey n does"),
            leaf("clear", "<n>", "remove a hotkey"),
            leaf("cancel", "", "stop recording"),
        ],
    ),
    group(
        "awake",
        "keep computers awake with a little input",
        &[
            leaf("off", "", ""),
            leaf("active", "[hosts]", "only the host in use"),
            leaf("dynamic", "[hosts]", "the other connected hosts, while the one in use gets input"),
            leaf("all", "[hosts]", "every connected host; [hosts] limits any of these to some, e.g. 'usb ble1 ble3'"),
            leaf("every", "<seconds>", "the longest a host goes without input before it gets some (1-600)"),
            leaf("with", "mouse | key [name] | both [name]", "what they get: a small pointer movement, a tap of ctrl, shift, alt, gui, f13-f24 or 0x.., or both"),
        ],
    ),
    group(
        "hidpp",
        "Logitech HID++ diagnostics",
        &[
            leaf("ping", "<slot>", "ask a device for its HID++ protocol version"),
            leaf("send", "<slot> <hex bytes>", "send a raw HID++ message (feature, function, params)"),
        ],
    ),
    group(
        "button",
        "remap the buttons of a Logitech device",
        &[
            leaf("list", "<slot>", "show the device's buttons and what they are mapped to"),
            leaf("map", "<slot> <button> <as>", "act as another button, e.g. 'button map 1 dpi middle'; 'switch' diverts it and makes it a hotkey"),
            leaf("divert", "<slot> <button> [output]", "make it usable in hotkeys; hosts see auto, f13-f24, mouse4-mouse8, mute, volume-up, ... or none"),
            leaf("clear", "<slot> <button>", "give a button its own function back"),
        ],
    ),
    group(
        "radio",
        "timing of the Bluetooth links",
        &[
            leaf("measure", "[seconds]", "count the turns each link gets and misses (use the mouse meanwhile)"),
            leaf("slot", "<microseconds>", "radio time set aside per turn (1250-7500, normally 2500); restarts the dongle"),
            leaf("rhythm", "[on|off]", "hold mice at 7.5 ms and keyboards at 15 ms so that their turns do not collide"),
        ],
    ),
    group("log", "live event log on this console", &[leaf("on", "", ""), leaf("off", "", "")]),
    group(
        "console",
        "the debug console on USB",
        &[leaf("usb", "[on|off]", "offer a USB serial port with this console; changing it restarts the dongle")],
    ),
    leaf("version", "", "firmware version"),
    leaf("reboot", "", "restart the dongle"),
    leaf("dfu", "", "restart into the USB bootloader, if one is installed"),
];

/// Names for the Logitech control IDs people are most likely to remap.
pub const CONTROL_NAMES: &[(&str, u16)] = &[
    ("left", 0x0050),
    ("right", 0x0051),
    ("middle", 0x0052),
    ("back", 0x0053),
    ("forward", 0x0056),
    ("tilt-left", 0x005B),
    ("tilt-right", 0x005D),
    ("dpi", 0x00ED),
];

/// As a remap target: the button switches hosts instead of acting as
/// another button. Not a control ID any device has.
pub const CONTROL_SWITCH: u16 = 0;

/// The name of a control, if it has one.
pub fn control_name(cid: u16) -> Option<&'static str> {
    CONTROL_NAMES.iter().find(|(_, id)| *id == cid).map(|(name, _)| *name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchTo {
    /// The host used before the current one; repeated quickly, the one
    /// before that, and so on.
    Recent,
    Next,
    Usb,
    Ble(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Status,
    Json,
    DeviceScan { seconds: u8 },
    DevicePair { entry: u8 },
    DeviceList,
    DeviceForget { slot: u8 },
    HostPair,
    HostList,
    HostForget { slot: u8 },
    HostEnable { slot: u8, on: bool },
    Switch(SwitchTo),
    HotkeyRecord(Does),
    HotkeyList,
    HotkeySet { n: u8, does: Does },
    HotkeyClear { n: u8 },
    HotkeyCancel,
    /// Shows the setting.
    AwakeShow,
    /// `hosts` as in [`crate::awake::ALL_HOSTS`]; `off` leaves them alone.
    Awake { mode: AwakeMode, hosts: u8 },
    AwakeEvery { seconds: u16 },
    AwakeWith(AwakeWith),
    HidppPing { slot: u8 },
    HidppSend { slot: u8, payload: Vec<u8, 18> },
    ButtonList { slot: u8 },
    /// Make control `cid` act as control `target` (the same ID undoes it).
    /// Target [`CONTROL_SWITCH`] makes it the dongle's switch button.
    /// A target for which `hotkey::divert::is` holds diverts it.
    ButtonMap { slot: u8, cid: u16, target: u16 },
    ButtonClear { slot: u8, cid: u16 },
    Log(bool),
    RadioMeasure { seconds: u8 },
    RadioSlot { us: u16 },
    RadioRhythm(Option<bool>),
    /// `console usb [on|off]`; `None` shows the setting.
    ConsoleUsb(Option<bool>),
    Version,
    Reboot,
    Dfu,
}

fn number(token: Option<&str>, what: &'static str) -> Result<u8, &'static str> {
    token.ok_or(what)?.parse::<u8>().map_err(|_| what)
}

fn slot(token: Option<&str>) -> Result<u8, &'static str> {
    match number(token, "expected a slot number, starting at 1")? {
        0 => Err("slots are numbered from 1"),
        n => Ok(n - 1),
    }
}

/// What a hotkey is to do.
fn does(token: Option<&str>) -> Result<Does, &'static str> {
    const WHAT: &str = "expected what it does: recent, next, usb, ble1-ble4 or awake";
    let token = token.ok_or(WHAT)?;
    if token == "awake" {
        return Ok(Does::Awake);
    }
    switch_to(token).map(Does::Switch).ok_or(WHAT)
}

fn hotkey_number(token: Option<&str>) -> Result<u8, &'static str> {
    match number(token, "expected a hotkey number from 'hotkey list'")? {
        n if (1..=MAX_HOTKEYS as u8).contains(&n) => Ok(n - 1),
        _ => Err("hotkeys are numbered 1 to 8"),
    }
}

fn switch_to(token: &str) -> Option<SwitchTo> {
    Some(match token {
        "recent" => SwitchTo::Recent,
        "next" => SwitchTo::Next,
        "usb" => SwitchTo::Usb,
        _ => match token.strip_prefix("ble")?.parse::<u8>() {
            Ok(n @ 1..=9) => SwitchTo::Ble(n - 1),
            _ => return None,
        },
    })
}

fn on_off(token: Option<&str>, what: &'static str) -> Result<Option<bool>, &'static str> {
    match token {
        None => Ok(None),
        Some("on") => Ok(Some(true)),
        Some("off") => Ok(Some(false)),
        _ => Err(what),
    }
}

/// A Logitech control: a name from [`CONTROL_NAMES`] or its ID in hex.
fn control(token: Option<&str>) -> Result<u16, &'static str> {
    const WHAT: &str = "expected a button: left, right, middle, back, forward, dpi, or a control ID in hex";
    let token = token.ok_or(WHAT)?;
    if let Some((_, cid)) = CONTROL_NAMES.iter().find(|(name, _)| *name == token) {
        return Ok(*cid);
    }
    let digits = token.strip_prefix("0x").unwrap_or(token);
    match u16::from_str_radix(digits, 16) {
        // No real control is in the range that stands for diverted buttons.
        Ok(cid) if cid != 0 && !divert::is(cid) => Ok(cid),
        _ => Err(WHAT),
    }
}

/// Parse a full line. An empty line is `Ok(None)`.
pub fn parse(line: &str) -> Result<Option<Command>, &'static str> {
    let mut t = line.split_ascii_whitespace();
    let Some(first) = t.next() else {
        return Ok(None);
    };
    let second = t.next();
    let cmd = match (first, second) {
        ("help" | "?", _) => Command::Help,
        ("status", _) => Command::Status,
        ("json", _) => Command::Json,
        ("device", Some("scan")) => Command::DeviceScan {
            seconds: match t.next() {
                None => 8,
                some => number(some, "expected a number of seconds")?.clamp(1, 60),
            },
        },
        ("device", Some("pair")) => Command::DevicePair {
            entry: number(t.next(), "expected an entry number from 'device scan'")?,
        },
        ("device", Some("list")) => Command::DeviceList,
        ("device", Some("forget")) => Command::DeviceForget { slot: slot(t.next())? },
        ("device", _) => return Err("device scan | pair <n> | list | forget <slot>"),
        ("host", Some("pair")) => Command::HostPair,
        ("host", Some("list")) => Command::HostList,
        ("host", Some("forget")) => Command::HostForget { slot: slot(t.next())? },
        ("host", Some("disable")) => Command::HostEnable { slot: slot(t.next())?, on: false },
        ("host", Some("enable")) => Command::HostEnable { slot: slot(t.next())?, on: true },
        ("host", _) => return Err("host pair | list | forget <slot> | disable <slot> | enable <slot>"),
        ("switch", to) => Command::Switch(switch_to(to.unwrap_or("next")).ok_or("switch recent | next | usb | ble<n>")?),
        // Without an action it is what the dongle's button does.
        ("hotkey", Some("record")) => Command::HotkeyRecord(match t.next() {
            None => Does::Switch(SwitchTo::Recent),
            some => does(some)?,
        }),
        ("hotkey", None | Some("list")) => Command::HotkeyList,
        ("hotkey", Some("set")) => Command::HotkeySet { n: hotkey_number(t.next())?, does: does(t.next())? },
        ("hotkey", Some("clear")) => Command::HotkeyClear { n: hotkey_number(t.next())? },
        ("hotkey", Some("cancel")) => Command::HotkeyCancel,
        ("hotkey", _) => return Err("hotkey record <action> | list | set <n> <action> | clear <n> | cancel"),
        ("awake", None) => Command::AwakeShow,
        ("awake", Some("every")) => {
            const WHAT: &str = "expected a number of seconds, 1 to 600";
            match t.next().ok_or(WHAT)?.parse::<u16>() {
                Ok(seconds @ 1..=600) => Command::AwakeEvery { seconds },
                _ => return Err(WHAT),
            }
        }
        ("awake", Some("with")) => Command::AwakeWith(match (t.next(), t.next()) {
            (Some("mouse"), None) => AwakeWith::Mouse,
            (Some(word @ ("key" | "both")), name) => name
                .map_or(Some(AwakeWith::CTRL), AwakeWith::parse_key)
                .ok_or("expected a key: ctrl, shift, alt, gui, f13-f24 or a usage in hex (0x..)")?
                .with_mouse(word == "both"),
            _ => return Err("awake with mouse | key [name] | both [name]"),
        }),
        ("awake", Some(mode)) => Command::Awake {
            mode: AwakeMode::ALL
                .into_iter()
                .find(|m| m.name() == mode)
                .ok_or("awake off | active | dynamic | all [hosts] | every <seconds> | with mouse | key [name] | both [name]")?,
            hosts: parse_hosts(t.by_ref()).ok_or("expected hosts: usb, ble1, ble2, ... or none for all of them")?,
        },
        ("hidpp", Some("ping")) => Command::HidppPing { slot: slot(t.next())? },
        ("hidpp", Some("send")) => {
            let slot = slot(t.next())?;
            let mut payload = Vec::new();
            for token in t.by_ref() {
                let byte = u8::from_str_radix(token, 16).map_err(|_| "bytes must be two hex digits each")?;
                payload.push(byte).map_err(|_| "at most 18 bytes")?;
            }
            if payload.len() < 2 {
                return Err("need at least a feature index and a function byte");
            }
            Command::HidppSend { slot, payload }
        }
        ("hidpp", _) => return Err("hidpp ping <slot> | send <slot> <hex bytes>"),
        ("button", Some("list")) => Command::ButtonList { slot: slot(t.next())? },
        ("button", Some("map")) => Command::ButtonMap {
            slot: slot(t.next())?,
            cid: control(t.next())?,
            target: match t.next() {
                Some("switch") => CONTROL_SWITCH,
                other => control(other)?,
            },
        },
        ("button", Some("divert")) => Command::ButtonMap {
            slot: slot(t.next())?,
            cid: control(t.next())?,
            target: divert::parse(t.next().unwrap_or("auto"))
                .ok_or("hosts can see it as auto, f13-f24, mouse4-mouse8, mute, volume-up, volume-down, play-pause, next-track, previous-track or none")?,
        },
        ("button", Some("clear")) => Command::ButtonClear {
            slot: slot(t.next())?,
            cid: control(t.next())?,
        },
        ("button", _) => return Err("button list <slot> | map <slot> <button> <as> | divert <slot> <button> [output] | clear <slot> <button>"),
        ("log", Some("on")) => Command::Log(true),
        ("log", Some("off")) => Command::Log(false),
        ("log", _) => return Err("log on | off"),
        ("radio", Some("measure")) => Command::RadioMeasure {
            seconds: match t.next() {
                None => 10,
                some => number(some, "expected a number of seconds")?.clamp(1, 60),
            },
        },
        ("radio", Some("slot")) => {
            const WHAT: &str = "expected microseconds, 1250 to 7500";
            match t.next().ok_or(WHAT)?.parse::<u16>() {
                Ok(us @ 1250..=7500) => Command::RadioSlot { us },
                _ => return Err(WHAT),
            }
        }
        ("radio", Some("rhythm")) => Command::RadioRhythm(on_off(t.next(), "radio rhythm [on|off]")?),
        ("radio", _) => return Err("radio measure [seconds] | slot <microseconds> | rhythm [on|off]"),
        ("console", Some("usb")) => Command::ConsoleUsb(on_off(t.next(), "console usb [on|off]")?),
        ("console", _) => return Err("console usb [on|off]"),
        ("version", _) => Command::Version,
        ("reboot", _) => Command::Reboot,
        ("dfu", _) => Command::Dfu,
        _ => return Err("unknown command, try 'help'"),
    };
    Ok(Some(cmd))
}

/// Print the command list.
pub fn write_help(out: &mut impl Write) {
    for node in COMMANDS {
        if node.sub.is_empty() {
            line(out, node.name, "", node);
        } else {
            let _ = write!(out, "{}  -  {}\r\n", node.name, node.help);
            for sub in node.sub {
                line(out, node.name, sub.name, sub);
            }
        }
    }
    let _ = out.write_str("Tab completes, up/down recall earlier lines.\r\n");

    fn line(out: &mut impl Write, a: &str, b: &str, node: &Node) {
        let mut text: String<48> = String::new();
        let _ = write!(text, "  {a}");
        if !b.is_empty() {
            let _ = write!(text, " {b}");
        }
        if !node.arg.is_empty() {
            let _ = write!(text, " {}", node.arg);
        }
        if node.help.is_empty() {
            let _ = write!(out, "{text}\r\n");
        } else {
            let _ = write!(out, "{text:<30} {}\r\n", node.help);
        }
    }
}

/// Result of pressing Tab.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Completion {
    /// Text to append to the line.
    pub append: String<24>,
    /// Alternatives to show when the line cannot be extended.
    pub candidates: Vec<&'static str, 16>,
    /// Argument placeholder to show when an argument is expected here.
    pub hint: &'static str,
}

pub fn complete(line: &str) -> Completion {
    let mut result = Completion::default();
    let partial = if line.ends_with(|c: char| c.is_ascii_whitespace()) || line.is_empty() {
        ""
    } else {
        line.rsplit(|c: char| c.is_ascii_whitespace()).next().unwrap_or("")
    };
    let complete_words = line[..line.len() - partial.len()].split_ascii_whitespace();

    let mut level = COMMANDS;
    let mut hint = "";
    for word in complete_words {
        match level.iter().find(|n| n.name == word) {
            Some(node) => {
                level = node.sub;
                hint = node.arg;
            }
            // A word that is not a keyword is an argument: nothing to complete after it.
            None => return result,
        }
    }

    let matches = level.iter().filter(|n| n.name.starts_with(partial));
    let mut common: Option<&'static str> = None;
    for node in matches {
        let _ = result.candidates.push(node.name);
        common = Some(match common {
            None => node.name,
            Some(c) => {
                let shared = c.bytes().zip(node.name.bytes()).take_while(|(a, b)| a == b).count();
                &c[..shared]
            }
        });
    }
    match (result.candidates.len(), common) {
        (0, _) => {
            if partial.is_empty() {
                result.hint = hint;
            }
        }
        (1, Some(only)) => {
            let _ = result.append.push_str(&only[partial.len()..]);
            let _ = result.append.push(' ');
            result.candidates.clear();
        }
        (_, Some(common)) => {
            if common.len() > partial.len() {
                let _ = result.append.push_str(&common[partial.len()..]);
                result.candidates.clear();
            }
        }
        _ => {}
    }
    result
}

#[derive(Clone, Copy, PartialEq)]
enum Escape {
    None,
    /// Got ESC.
    Start,
    /// Got ESC [ (or ESC O): waiting for the final byte.
    Csi,
}

/// Terminal line editor. Feed it input bytes; it echoes to `out` and
/// returns a line when Enter is pressed.
pub struct LineEditor {
    line: Line,
    escape: Escape,
    last_was_cr: bool,
    history: [Line; HISTORY],
    /// Number of valid history entries; index 0 is the most recent.
    history_len: usize,
    /// Which history entry is being shown, if any.
    recall: Option<usize>,
}

impl LineEditor {
    pub const fn new() -> Self {
        Self {
            line: String::new(),
            escape: Escape::None,
            last_was_cr: false,
            history: [const { String::new() }; HISTORY],
            history_len: 0,
            recall: None,
        }
    }

    /// Print the prompt and whatever has been typed so far.
    pub fn redraw(&self, out: &mut impl Write) {
        let _ = write!(out, "\r\x1b[K{PROMPT}{}", self.line);
    }

    /// Handle one input byte.
    pub fn feed(&mut self, byte: u8, out: &mut impl Write) -> Option<Line> {
        let was_cr = core::mem::replace(&mut self.last_was_cr, byte == b'\r');
        match self.escape {
            Escape::Start => {
                self.escape = if byte == b'[' || byte == b'O' { Escape::Csi } else { Escape::None };
                return None;
            }
            Escape::Csi => {
                // Parameter bytes continue the sequence; anything else ends it.
                if !(0x30..=0x3F).contains(&byte) {
                    self.escape = Escape::None;
                    match byte {
                        b'A' => self.recall_step(true, out),
                        b'B' => self.recall_step(false, out),
                        _ => {}
                    }
                }
                return None;
            }
            Escape::None => {}
        }
        match byte {
            b'\r' | b'\n' => {
                if byte == b'\n' && was_cr {
                    return None; // second half of CR LF
                }
                let _ = out.write_str("\r\n");
                let line = core::mem::take(&mut self.line);
                self.recall = None;
                if !line.trim().is_empty() && self.history[0] != line {
                    self.history.rotate_right(1);
                    self.history[0] = line.clone();
                    self.history_len = (self.history_len + 1).min(HISTORY);
                }
                return Some(line);
            }
            0x1B => self.escape = Escape::Start,
            0x08 | 0x7F => {
                if self.line.pop().is_some() {
                    let _ = out.write_str("\x08 \x08");
                }
            }
            // Ctrl-C and Ctrl-U: discard the line.
            0x03 | 0x15 => {
                self.line.clear();
                if byte == 0x03 {
                    let _ = out.write_str("^C\r\n");
                }
                self.redraw(out);
            }
            // Ctrl-W: delete the last word.
            0x17 => {
                let kept = self.line.trim_end().rfind(' ').map(|i| i + 1).unwrap_or(0);
                self.line.truncate(kept);
                self.redraw(out);
            }
            // Ctrl-L: redraw.
            0x0C => self.redraw(out),
            b'\t' => {
                let c = complete(&self.line);
                if !c.append.is_empty() {
                    if self.line.push_str(&c.append).is_ok() {
                        let _ = out.write_str(&c.append);
                    }
                } else if !c.candidates.is_empty() {
                    let _ = out.write_str("\r\n");
                    for name in &c.candidates {
                        let _ = write!(out, "{name}  ");
                    }
                    let _ = out.write_str("\r\n");
                    self.redraw(out);
                } else if !c.hint.is_empty() {
                    let _ = write!(out, "\r\n{}\r\n", c.hint);
                    self.redraw(out);
                }
            }
            0x20..=0x7E => {
                if self.line.push(byte as char).is_ok() {
                    let _ = out.write_char(byte as char);
                }
            }
            _ => {}
        }
        None
    }

    fn recall_step(&mut self, older: bool, out: &mut impl Write) {
        let next = match (self.recall, older) {
            (None, true) if self.history_len > 0 => Some(0),
            (Some(i), true) if i + 1 < self.history_len => Some(i + 1),
            (Some(0), false) => None,
            (Some(i), false) => Some(i - 1),
            (current, _) => current,
        };
        if next == self.recall {
            return;
        }
        self.recall = next;
        self.line = match next {
            Some(i) => self.history[i].clone(),
            None => String::new(),
        };
        self.redraw(out);
    }
}

impl Default for LineEditor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_into(editor: &mut LineEditor, input: &[u8]) -> (std::string::String, std::vec::Vec<Line>) {
        let mut out = std::string::String::new();
        let mut lines = std::vec::Vec::new();
        for b in input {
            if let Some(line) = editor.feed(*b, &mut out) {
                lines.push(line);
            }
        }
        (out, lines)
    }

    #[test]
    fn unique_prefix_completes_with_a_space() {
        let c = complete("sta");
        assert_eq!((c.append.as_str(), c.candidates.len()), ("tus ", 0));
        assert_eq!(complete("device sc").append.as_str(), "an ");
        assert_eq!(complete("hotkey r").append.as_str(), "ecord ");
    }

    #[test]
    fn ambiguous_prefix_extends_then_lists() {
        // "h" → help, host, hotkey, hidpp: nothing in common beyond "h".
        let c = complete("h");
        assert!(c.append.is_empty());
        assert_eq!(c.candidates.as_slice(), ["help", "host", "hotkey", "hidpp"]);
        // "ho" → host, hotkey: no extension either.
        assert_eq!(complete("ho").candidates.as_slice(), ["host", "hotkey"]);
        // "switch ble" → ble1, ble2.
        assert_eq!(complete("switch b").append.as_str(), "le");
        assert_eq!(complete("switch ble").candidates.as_slice(), ["ble1", "ble2", "ble3", "ble4"]);
    }

    #[test]
    fn subcommands_and_argument_hints() {
        let c = complete("host ");
        assert_eq!(c.candidates.as_slice(), ["pair", "list", "forget", "disable", "enable"]);
        assert_eq!(complete("device pair ").hint, "<n>");
        assert_eq!(complete("device pair 3 "), Completion::default());
        assert_eq!(complete("nonsense "), Completion::default());
    }

    #[test]
    fn every_command_in_the_tree_parses() {
        for node in COMMANDS {
            if node.sub.is_empty() {
                assert!(parse(node.name).unwrap().is_some(), "{}", node.name);
            }
            for sub in node.sub {
                let mut line = std::format!("{} {}", node.name, sub.name);
                if sub.arg.contains("<n>") || sub.arg.contains("<slot>") {
                    line.push_str(" 1");
                }
                if sub.arg.contains("<action>") {
                    line.push_str(" recent");
                }
                if sub.arg.contains("<seconds>") {
                    line.push_str(" 60");
                }
                if sub.arg.contains("<microseconds>") {
                    line.push_str(" 2500");
                }
                if sub.arg.contains("<button>") {
                    line.push_str(" dpi");
                }
                if sub.arg.contains("mouse |") {
                    line.push_str(" mouse");
                }
                if sub.arg.contains("<as>") {
                    line.push_str(" middle");
                }
                if sub.arg.contains("hex") {
                    line.push_str(" 00 1e");
                }
                assert!(parse(&line).unwrap().is_some(), "{line}");
            }
        }
    }

    #[test]
    fn parsing_arguments() {
        assert_eq!(parse("  "), Ok(None));
        assert_eq!(parse("device scan"), Ok(Some(Command::DeviceScan { seconds: 8 })));
        assert_eq!(parse("device scan 200"), Ok(Some(Command::DeviceScan { seconds: 60 })));
        assert_eq!(parse("device forget 2"), Ok(Some(Command::DeviceForget { slot: 1 })));
        assert!(parse("device forget 0").is_err());
        assert!(parse("device pair").is_err());
        assert_eq!(parse("switch"), Ok(Some(Command::Switch(SwitchTo::Next))));
        assert_eq!(parse("switch ble2"), Ok(Some(Command::Switch(SwitchTo::Ble(1)))));
        assert_eq!(parse("switch ble4"), Ok(Some(Command::Switch(SwitchTo::Ble(3)))));
        assert!(parse("switch ble0").is_err());
        assert!(parse("switch sideways").is_err());
        let Ok(Some(Command::HidppSend { slot, payload })) = parse("hidpp send 1 00 1E aa") else {
            panic!()
        };
        assert_eq!((slot, payload.as_slice()), (0, &[0x00, 0x1E, 0xAA][..]));
        assert!(parse("hidpp send 1 zz 00").is_err());
        assert_eq!(
            parse("button map 1 dpi 0x53"),
            Ok(Some(Command::ButtonMap { slot: 0, cid: 0x00ED, target: 0x0053 }))
        );
        assert_eq!(parse("button clear 2 ed"), Ok(Some(Command::ButtonClear { slot: 1, cid: 0x00ED })));
        assert_eq!(
            parse("button map 1 dpi switch"),
            Ok(Some(Command::ButtonMap { slot: 0, cid: 0x00ED, target: CONTROL_SWITCH }))
        );
        assert!(parse("button map 1 switch dpi").is_err());
        assert!(parse("button map 1 dpi").is_err());
        assert!(parse("button map 1 dpi sideways").is_err());
        assert_eq!(
            parse("button divert 1 dpi"),
            Ok(Some(Command::ButtonMap { slot: 0, cid: 0x00ED, target: divert::AUTO }))
        );
        assert!(matches!(parse("button divert 1 dpi f13"), Ok(Some(Command::ButtonMap { target, .. })) if divert::is(target)));
        assert!(parse("button divert 1 dpi f12").is_err());
        assert_eq!(parse("hotkey record"), Ok(Some(Command::HotkeyRecord(Does::Switch(SwitchTo::Recent)))));
        assert_eq!(parse("hotkey record awake"), Ok(Some(Command::HotkeyRecord(Does::Awake))));
        assert_eq!(parse("hotkey set 8 ble3"), Ok(Some(Command::HotkeySet { n: 7, does: Does::Switch(SwitchTo::Ble(2)) })));
        assert!(parse("hotkey set 9 ble3").is_err() && parse("hotkey set 0 usb").is_err());
        assert!(parse("hotkey record sideways").is_err() && parse("hotkey clear").is_err());
        assert_eq!(parse("awake"), Ok(Some(Command::AwakeShow)));
        assert_eq!(parse("awake dynamic"), Ok(Some(Command::Awake { mode: AwakeMode::Dynamic, hosts: 0xFF })));
        assert_eq!(parse("awake all usb 1 ble3"), Ok(Some(Command::Awake { mode: AwakeMode::All, hosts: 0b1011 })));
        assert!(parse("awake all ble9").is_err());
        assert_eq!(parse("host disable 2"), Ok(Some(Command::HostEnable { slot: 1, on: false })));
        assert_eq!(parse("host enable 1"), Ok(Some(Command::HostEnable { slot: 0, on: true })));
        assert!(parse("host disable").is_err());
        assert_eq!(parse("awake with mouse"), Ok(Some(Command::AwakeWith(AwakeWith::Mouse))));
        assert_eq!(parse("awake with key"), Ok(Some(Command::AwakeWith(AwakeWith::CTRL))));
        assert_eq!(parse("awake with key f15"), Ok(Some(Command::AwakeWith(AwakeWith::Key(0x6A)))));
        assert_eq!(parse("awake with both"), Ok(Some(Command::AwakeWith(AwakeWith::Both(0xE0)))));
        assert_eq!(parse("awake with both f15"), Ok(Some(Command::AwakeWith(AwakeWith::Both(0x6A)))));
        assert!(parse("awake with").is_err() && parse("awake with key f1").is_err());
        assert!(parse("awake with both f1").is_err() && parse("awake with mouse ctrl").is_err());
        assert_eq!(parse("awake every 600"), Ok(Some(Command::AwakeEvery { seconds: 600 })));
        assert!(parse("awake every 0").is_err() && parse("awake every 601").is_err() && parse("awake maybe").is_err());
        assert_eq!(parse("radio slot 2500"), Ok(Some(Command::RadioSlot { us: 2500 })));
        assert!(parse("radio slot 100").is_err() && parse("radio rhythm maybe").is_err());
        assert_eq!(control_name(0x0053), Some("back"));
        assert!(parse("frobnicate").is_err());
    }

    #[test]
    fn editing_echo_and_tab() {
        let mut e = LineEditor::new();
        let (out, lines) = type_into(&mut e, b"stx\x7fa\t\r\n");
        assert_eq!(lines, ["status "]);
        assert_eq!(out, "stx\x08 \x08atus \r\n");
    }

    #[test]
    fn history_recall_with_arrows() {
        let mut e = LineEditor::new();
        type_into(&mut e, b"status\rdevice list\r");
        let (_, lines) = type_into(&mut e, b"\x1b[A\x1b[A\r");
        assert_eq!(lines, ["status"]);
        // Up, up, down → the middle entry; a repeated line is stored once.
        let (_, lines) = type_into(&mut e, b"\x1b[A\x1b[A\x1b[B\r");
        assert_eq!(lines, ["status"]);
        let (_, lines) = type_into(&mut e, b"\x1b[A\x1b[A\r");
        assert_eq!(lines, ["device list"]);
    }

    #[test]
    fn control_keys_and_overflow() {
        let mut e = LineEditor::new();
        let (_, lines) = type_into(&mut e, b"device forget 1\x17\x17list\r");
        assert_eq!(lines, ["device list"]);
        let (_, lines) = type_into(&mut e, b"garbage\x03help\r");
        assert_eq!(lines, ["help"]);
        let long = [b'x'; 300];
        let (_, lines) = type_into(&mut e, &long);
        assert!(lines.is_empty());
        let (_, lines) = type_into(&mut e, b"\r");
        assert_eq!(lines[0].len(), LINE_MAX);
    }

    #[test]
    fn console_usb_setting() {
        assert!(matches!(parse("console usb"), Ok(Some(Command::ConsoleUsb(None)))));
        assert!(matches!(parse("console usb on"), Ok(Some(Command::ConsoleUsb(Some(true))))));
        assert!(matches!(parse("console usb off"), Ok(Some(Command::ConsoleUsb(Some(false))))));
        assert!(parse("console usb maybe").is_err());
        assert!(parse("console").is_err());
    }

    #[test]
    fn help_lists_every_command() {
        let mut out = std::string::String::new();
        write_help(&mut out);
        for needle in ["device scan [seconds]", "hotkey record", "switch ble2", "dfu"] {
            assert!(out.contains(needle), "{needle}");
        }
    }
}
