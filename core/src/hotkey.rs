//! Hotkeys: which keys and buttons make the dongle itself do something.
//!
//! The engine looks at everything that is physically held and says when a
//! hotkey fires. It never holds input back to wait and see: whatever comes
//! before a hotkey is complete (the first tap of a double-tap, the first
//! button of a combination) goes to the host as usual. Only the press that
//! completes it is kept from the host.

use core::fmt::Write;

use heapless::Vec;

use crate::console::{control_name, SwitchTo};

pub const MAX_HOTKEYS: usize = 8;
/// Keys and buttons in one combination, not counting modifiers.
pub const CHORD_MAX: usize = 3;

/// Presses closer together than this are a double-tap.
pub const DOUBLE_MS: u32 = 400;
/// A modifier held longer than this was not tapped.
pub const TAP_MS: u32 = 600;
/// A recording gives up after this long.
pub const RECORDING_MS: u32 = 15_000;

/// A key or button that is either held or not. Modifiers are kept apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// Keyboard page usage.
    Key(u8),
    /// Mouse button, counted from 0 (left).
    Button(u8),
    /// Consumer page usage (media keys).
    Consumer(u16),
    /// A diverted button of the Logitech device in this slot.
    Control { device: u8, cid: u16 },
}

impl Input {
    fn to_bytes(self) -> [u8; 4] {
        match self {
            Input::Key(key) => [1, key, 0, 0],
            Input::Button(n) => [2, n, 0, 0],
            Input::Consumer(u) => [3, 0, u as u8, (u >> 8) as u8],
            Input::Control { device, cid } => [4, device, cid as u8, (cid >> 8) as u8],
        }
    }

    fn from_bytes(b: &[u8]) -> Option<Self> {
        let wide = u16::from_le_bytes([b[2], b[3]]);
        match b[0] {
            1 if b[1] != 0 => Some(Input::Key(b[1])),
            2 if b[1] < 8 => Some(Input::Button(b[1])),
            3 if wide != 0 => Some(Input::Consumer(wide)),
            4 if wide != 0 => Some(Input::Control { device: b[1], cid: wide }),
            _ => None,
        }
    }
}

/// Fold right-hand modifiers onto the left-hand bits.
pub fn fold_mods(mods: u8) -> u8 {
    (mods | (mods >> 4)) & 0x0F
}

/// What has to be pressed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trigger {
    /// With `inputs`: the modifiers that must be held, left and right alike
    /// (bit 0 ctrl, 1 shift, 2 alt, 3 GUI). Without: exactly these
    /// modifiers tapped by themselves, left and right told apart (bit 0
    /// left ctrl … bit 7 right GUI).
    pub mods: u8,
    pub inputs: Vec<Input, CHORD_MAX>,
    /// Twice in quick succession.
    pub double: bool,
}

impl Trigger {
    pub const BYTES: usize = 2 + 4 * CHORD_MAX;

    /// Fixed-size encoding for persistent storage.
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[0] = self.mods;
        b[1] = self.double as u8;
        for (place, input) in b[2..].chunks_exact_mut(4).zip(&self.inputs) {
            place.copy_from_slice(&input.to_bytes());
        }
        b
    }

    pub fn from_bytes(b: &[u8; Self::BYTES]) -> Option<Self> {
        let mut t = Trigger { mods: b[0], inputs: Vec::new(), double: b[1] == 1 };
        for input in b[2..].chunks_exact(4).filter_map(Input::from_bytes) {
            let _ = t.inputs.push(input);
        }
        t.usable().then_some(t)
    }

    /// The single switch key earlier firmware stored.
    pub fn from_old_bytes(b: [u8; 3]) -> Option<Self> {
        let (mods, input) = match b[0] {
            1 if b[2] != 0 => (b[1] & 0x0F, Input::Key(b[2])),
            2 if b[1].count_ones() == 1 => (0, Input::Button(b[1].trailing_zeros() as u8)),
            3 if b[1] != 0 || b[2] != 0 => (0, Input::Consumer(u16::from_le_bytes([b[1], b[2]]))),
            _ => return None,
        };
        Some(Trigger { mods, inputs: [input].into(), double: false })
    }

    /// Just this one control, pressed once.
    pub fn control(device: u8, cid: u16) -> Self {
        Trigger { mods: 0, inputs: [Input::Control { device, cid }].into(), double: false }
    }

    /// The left or right button alone, or pressed twice, is everyday use of
    /// a mouse: as a hotkey it would make the mouse unusable.
    pub fn usable(&self) -> bool {
        match self.inputs.as_slice() {
            [] => self.mods != 0,
            [Input::Button(0 | 1)] => self.mods != 0,
            _ => true,
        }
    }

    /// Whether the keys of this combination are down. (Never for modifiers
    /// alone: those count when they are let go.)
    fn down(&self, held: &Held) -> bool {
        if self.inputs.is_empty() {
            return false;
        }
        // A mouse button works whatever the keyboard's modifiers are doing,
        // a key only with exactly the modifiers it was recorded with.
        let mods_matter = self.mods != 0 || self.inputs.iter().any(|i| matches!(i, Input::Key(_)));
        (!mods_matter || fold_mods(held.mods) == self.mods) && self.inputs.iter().all(|i| held.inputs.contains(i))
    }

    /// Of several hotkeys completed by one press, the one that asks for
    /// the most wins.
    fn rank(&self) -> u32 {
        (self.inputs.len() as u32 + self.mods.count_ones()) * 2 + self.double as u32
    }

    pub fn write(&self, out: &mut impl Write) -> core::fmt::Result {
        let mut first = true;
        let mut plus = |out: &mut dyn Write| {
            if core::mem::replace(&mut first, false) {
                Ok(())
            } else {
                out.write_char('+')
            }
        };
        const SIDES: [&str; 8] = [
            "left ctrl", "left shift", "left alt", "left gui", "right ctrl", "right shift", "right alt", "right gui",
        ];
        const EITHER: [&str; 4] = ["ctrl", "shift", "alt", "gui"];
        let names: &[&str] = if self.inputs.is_empty() { &SIDES } else { &EITHER };
        for (bit, name) in names.iter().enumerate() {
            if self.mods & (1 << bit) != 0 {
                plus(out)?;
                out.write_str(name)?;
            }
        }
        for input in &self.inputs {
            plus(out)?;
            write_input(out, *input)?;
        }
        Ok(())
    }
}

fn write_input(out: &mut impl Write, input: Input) -> core::fmt::Result {
    match input {
        Input::Key(key) => match key {
            0x04..=0x1D => out.write_char((b'a' + key - 0x04) as char),
            0x1E..=0x26 => out.write_char((b'1' + key - 0x1E) as char),
            0x27 => out.write_char('0'),
            0x28 => out.write_str("enter"),
            0x29 => out.write_str("esc"),
            0x2A => out.write_str("backspace"),
            0x2B => out.write_str("tab"),
            0x2C => out.write_str("space"),
            0x39 => out.write_str("caps lock"),
            0x3A..=0x45 => write!(out, "F{}", key - 0x39),
            0x46 => out.write_str("print screen"),
            0x47 => out.write_str("scroll lock"),
            0x48 => out.write_str("pause"),
            0x49 => out.write_str("insert"),
            0x4A => out.write_str("home"),
            0x4B => out.write_str("page up"),
            0x4C => out.write_str("delete"),
            0x4D => out.write_str("end"),
            0x4E => out.write_str("page down"),
            0x4F => out.write_str("right arrow"),
            0x50 => out.write_str("left arrow"),
            0x51 => out.write_str("down arrow"),
            0x52 => out.write_str("up arrow"),
            0x68..=0x73 => write!(out, "F{}", key - 0x68 + 13),
            _ => write!(out, "key 0x{key:02x}"),
        },
        Input::Button(n) => match n {
            0 => out.write_str("left button"),
            1 => out.write_str("right button"),
            2 => out.write_str("middle button"),
            _ => write!(out, "mouse button {}", n + 1),
        },
        Input::Consumer(usage) => write!(out, "media key 0x{usage:03x}"),
        Input::Control { device, cid } => match control_name(cid) {
            Some(name) => write!(out, "{name} button of device {}", device + 1),
            None => write!(out, "button 0x{cid:04x} of device {}", device + 1),
        },
    }
}

/// What a hotkey does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Does {
    Switch(SwitchTo),
    /// Turn keep-awake on or off.
    Awake,
}

impl Does {
    pub fn to_byte(self) -> u8 {
        match self {
            Does::Switch(SwitchTo::Recent) => 1,
            Does::Switch(SwitchTo::Next) => 2,
            Does::Awake => 3,
            Does::Switch(SwitchTo::Usb) => 0x10,
            Does::Switch(SwitchTo::Ble(n)) => 0x11 + n,
        }
    }

    pub fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            1 => Does::Switch(SwitchTo::Recent),
            2 => Does::Switch(SwitchTo::Next),
            3 => Does::Awake,
            0x10 => Does::Switch(SwitchTo::Usb),
            0x11..=0x19 => Does::Switch(SwitchTo::Ble(b - 0x11)),
            _ => return None,
        })
    }

    /// As on the console.
    pub fn write(self, out: &mut impl Write) -> core::fmt::Result {
        match self {
            Does::Switch(SwitchTo::Recent) => out.write_str("recent"),
            Does::Switch(SwitchTo::Next) => out.write_str("next"),
            Does::Switch(SwitchTo::Usb) => out.write_str("usb"),
            Does::Switch(SwitchTo::Ble(n)) => write!(out, "ble{}", n + 1),
            Does::Awake => out.write_str("awake"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub trigger: Trigger,
    pub does: Does,
}

/// Everything that is physically held, on all devices together.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// Bit 0 = left ctrl … bit 7 = right GUI.
    pub mods: u8,
    pub inputs: Vec<Input, 20>,
}

/// What a step of the engine found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    None,
    /// This hotkey was pressed.
    Fired(usize),
    /// A recording finished and the new hotkey is active.
    Recorded(usize),
    /// A recording ended without a result.
    RecordingFailed(&'static str),
}

/// Modifiers pressed with nothing else, which may turn out to be a tap.
#[derive(Clone, Copy)]
struct Tap {
    mods: u8,
    since: u32,
}

struct Recording {
    slot: usize,
    does: Does,
    since: u32,
    /// Whatever was held at the start has been let go: only what is pressed
    /// after that counts, not the Enter that gave the command.
    ready: bool,
    /// Everything seen during the press that is going on.
    pressed: Trigger,
    /// The finished first press and when it began: waiting to see whether
    /// it is repeated.
    first: Option<(Trigger, u32)>,
    began: u32,
}

pub struct Engine {
    slots: [Option<Hotkey>; MAX_HOTKEYS],
    /// Which triggers were down after the last step, one bit each.
    down: u8,
    /// When a double-tap hotkey was last pressed the first time.
    first_press: [Option<u32>; MAX_HOTKEYS],
    last: Held,
    /// Inputs that fired a hotkey: hidden from the host until let go.
    consumed: Vec<Input, 8>,
    tap: Option<Tap>,
    recording: Option<Recording>,
}

impl Engine {
    pub const fn new() -> Self {
        Self {
            slots: [const { None }; MAX_HOTKEYS],
            down: 0,
            first_press: [None; MAX_HOTKEYS],
            last: Held { mods: 0, inputs: Vec::new() },
            consumed: Vec::new(),
            tap: None,
            recording: None,
        }
    }

    pub fn slots(&self) -> &[Option<Hotkey>; MAX_HOTKEYS] {
        &self.slots
    }

    pub fn set(&mut self, slot: usize, hotkey: Option<Hotkey>) {
        self.slots[slot] = hotkey;
        self.first_press[slot] = None;
        self.settle();
    }

    /// A hotkey whose keys are held right now has to be let go and pressed
    /// again before it fires.
    fn settle(&mut self) {
        self.down = 0;
        for (slot, hotkey) in self.slots.iter().enumerate() {
            if hotkey.as_ref().is_some_and(|h| h.trigger.down(&self.last)) {
                self.down |= 1 << slot;
            }
        }
    }

    /// The slot being recorded into.
    pub fn recording(&self) -> Option<usize> {
        self.recording.as_ref().map(|r| r.slot)
    }

    /// The next thing pressed becomes the trigger of `slot`.
    pub fn record(&mut self, slot: usize, does: Does, now: u32) {
        self.recording = Some(Recording {
            slot,
            does,
            since: now,
            ready: self.last.mods == 0 && self.last.inputs.is_empty(),
            pressed: Trigger::default(),
            first: None,
            began: now,
        });
    }

    pub fn cancel_recording(&mut self) {
        self.recording = None;
        self.settle();
    }

    /// Whether the host must not see `input`.
    pub fn hides(&self, input: Input) -> bool {
        self.consumed.contains(&input)
    }

    /// Everything is as in `held` now. `used` says that something without
    /// an up and down happened too, like a turn of the wheel: ctrl with the
    /// wheel is not a tap of ctrl.
    pub fn step(&mut self, held: &Held, used: bool, now: u32) -> Event {
        let last = core::mem::replace(&mut self.last, held.clone());
        self.consumed.retain(|i| held.inputs.contains(i));
        if self.recording.is_some() {
            self.tap = None;
            return self.record_step(held, now);
        }

        let pressed = |i: &&Input| !last.inputs.contains(i);
        // Anything else in between, and it is no double-tap.
        for (slot, hotkey) in self.slots.iter().enumerate() {
            let Some(hotkey) = hotkey else { continue };
            if held.inputs.iter().filter(pressed).any(|i| !hotkey.trigger.inputs.contains(i)) {
                self.first_press[slot] = None;
            }
        }

        let tapped = self.tap_step(held, &last, used, now);

        let mut fired: Option<(u32, usize)> = None;
        for slot in 0..MAX_HOTKEYS {
            let Some(Hotkey { trigger, .. }) = &self.slots[slot] else { continue };
            let (is_down, start) = match tapped {
                Some(tap) if trigger.inputs.is_empty() => (trigger.mods == tap.mods, tap.since),
                _ => (trigger.down(held), now),
            };
            let was_down = self.down & (1 << slot) != 0;
            self.down = self.down & !(1 << slot) | (is_down as u8) << slot;
            // Taps are over as soon as they are known.
            if !is_down || (was_down && !trigger.inputs.is_empty()) {
                continue;
            }
            if trigger.double {
                let first = self.first_press[slot].take();
                if !first.is_some_and(|first| start.wrapping_sub(first) < DOUBLE_MS) {
                    self.first_press[slot] = Some(start);
                    continue;
                }
            }
            if fired.is_none_or(|(rank, _)| trigger.rank() > rank) {
                fired = Some((trigger.rank(), slot));
            }
        }
        let Some((_, slot)) = fired else {
            return Event::None;
        };
        if let Some(hotkey) = &self.slots[slot] {
            for input in &hotkey.trigger.inputs {
                if !self.consumed.contains(input) {
                    let _ = self.consumed.push(*input);
                }
            }
        }
        Event::Fired(slot)
    }

    /// Follows modifiers pressed by themselves; returns a finished tap.
    fn tap_step(&mut self, held: &Held, last: &Held, used: bool, now: u32) -> Option<Tap> {
        if used || !held.inputs.is_empty() {
            self.tap = None;
            // Ctrl, then ctrl+C: not a double-tap of ctrl.
            for (slot, hotkey) in self.slots.iter().enumerate() {
                if hotkey.as_ref().is_some_and(|h| h.trigger.inputs.is_empty()) {
                    self.first_press[slot] = None;
                }
            }
            return None;
        }
        if held.mods == 0 {
            return self.tap.take().filter(|t| now.wrapping_sub(t.since) < TAP_MS);
        }
        match &mut self.tap {
            Some(tap) => tap.mods |= held.mods,
            // Only if it all starts here, not when a key was let go first.
            None if last.mods == 0 && last.inputs.is_empty() => self.tap = Some(Tap { mods: held.mods, since: now }),
            None => {}
        }
        None
    }

    fn record_step(&mut self, held: &Held, now: u32) -> Event {
        let Some(r) = &mut self.recording else {
            return Event::None;
        };
        if !r.ready {
            r.ready = held.mods == 0 && held.inputs.is_empty();
            return Event::None;
        }
        if held.mods != 0 || !held.inputs.is_empty() {
            if r.pressed == Trigger::default() {
                r.began = now;
            }
            r.pressed.mods |= held.mods;
            for input in &held.inputs {
                if !r.pressed.inputs.contains(input) {
                    let _ = r.pressed.inputs.push(*input);
                }
            }
            return Event::None;
        }
        if r.pressed == Trigger::default() {
            return Event::None;
        }
        let mut pressed = core::mem::take(&mut r.pressed);
        if !pressed.inputs.is_empty() {
            pressed.mods = fold_mods(pressed.mods);
        }
        match r.first.take() {
            None => {
                r.first = Some((pressed, r.began));
                Event::None
            }
            Some((mut first, _)) => {
                first.double = first == pressed;
                self.recorded(first)
            }
        }
    }

    /// Called now and then: finishes a recording that is not repeated, and
    /// ends one that nothing comes of.
    pub fn tick(&mut self, now: u32) -> Event {
        let Some(r) = &mut self.recording else {
            return Event::None;
        };
        let idle = r.pressed == Trigger::default();
        if idle && r.first.as_ref().is_some_and(|(_, began)| now.wrapping_sub(*began) >= DOUBLE_MS) {
            if let Some((first, _)) = r.first.take() {
                return self.recorded(first);
            }
        }
        if now.wrapping_sub(r.since) >= RECORDING_MS {
            self.cancel_recording();
            return Event::RecordingFailed("nothing was pressed and let go in time");
        }
        Event::None
    }

    fn recorded(&mut self, trigger: Trigger) -> Event {
        let Some(r) = self.recording.take() else {
            return Event::None;
        };
        self.settle();
        if !trigger.usable() {
            return Event::RecordingFailed("the left or right mouse button alone cannot be a hotkey");
        }
        if self.slots.iter().flatten().any(|h| h.trigger == trigger) {
            return Event::RecordingFailed("there is already a hotkey for that");
        }
        self.set(r.slot, Some(Hotkey { trigger, does: r.does }));
        self.tap = None;
        Event::Recorded(r.slot)
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

/// What a diverted button is sent to the host as. It is kept where a remap
/// keeps the control to act as, in values no control ID has.
pub mod divert {
    use super::{Input, Write};

    const FLAG: u16 = 0xE000;
    const NOTHING: u16 = FLAG;
    /// Pick a free key when it is set up.
    pub const AUTO: u16 = FLAG | 1;
    const KEY: u16 = FLAG | 0x100;
    const BUTTON: u16 = FLAG | 0x200;
    const CONSUMER: u16 = FLAG | 0x400;

    const F13: u8 = 0x68;
    const MEDIA: [(&str, u16); 6] = [
        ("mute", 0xE2),
        ("volume-up", 0xE9),
        ("volume-down", 0xEA),
        ("play-pause", 0xCD),
        ("next-track", 0xB5),
        ("previous-track", 0xB6),
    ];

    /// Whether a remap target means "diverted".
    pub fn is(target: u16) -> bool {
        target & 0xF000 == FLAG
    }

    /// What the host sees.
    pub fn shown(target: u16) -> Option<Input> {
        let low = (target & 0xFF) as u8;
        match target & 0xFF00 {
            KEY => Some(Input::Key(low)),
            BUTTON => Some(Input::Button(low)),
            0xE400..=0xE700 => Some(Input::Consumer(target & 0x3FF)),
            _ => None,
        }
    }

    /// The first of F13 to F24 that is not in `taken`.
    pub fn free(taken: impl Iterator<Item = u16> + Clone) -> u16 {
        (0..12)
            .map(|n| KEY | (F13 + n) as u16)
            .find(|key| !taken.clone().any(|t| t == *key))
            .unwrap_or(NOTHING)
    }

    pub fn parse(name: &str) -> Option<u16> {
        if let Some((_, usage)) = MEDIA.iter().find(|(n, _)| *n == name) {
            return Some(CONSUMER | usage);
        }
        match name {
            "auto" => return Some(AUTO),
            "none" => return Some(NOTHING),
            _ => {}
        }
        if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
            return (13..=24).contains(&n).then(|| KEY | (F13 + n - 13) as u16);
        }
        let n = name.strip_prefix("mouse")?.parse::<u8>().ok()?;
        (4..=8).contains(&n).then(|| BUTTON | (n - 1) as u16)
    }

    pub fn write(out: &mut impl Write, target: u16) -> core::fmt::Result {
        match shown(target) {
            Some(Input::Key(key)) if (F13..F13 + 12).contains(&key) => write!(out, "f{}", key - F13 + 13),
            Some(Input::Button(n)) => write!(out, "mouse{}", n + 1),
            Some(Input::Consumer(usage)) => match MEDIA.iter().find(|(_, u)| *u == usage) {
                Some((name, _)) => out.write_str(name),
                None => write!(out, "media 0x{usage:03x}"),
            },
            _ => out.write_str("none"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RCTRL: u8 = 0x10;
    const LCTRL: u8 = 0x01;
    const C: Input = Input::Key(0x06);
    const F12: Input = Input::Key(0x45);
    const LEFT: Input = Input::Button(0);
    const RIGHT: Input = Input::Button(1);
    const DPI: Input = Input::Control { device: 0, cid: 0xED };

    fn held(mods: u8, inputs: &[Input]) -> Held {
        Held { mods, inputs: Vec::from_slice(inputs).unwrap() }
    }

    fn trigger(mods: u8, inputs: &[Input], double: bool) -> Trigger {
        Trigger { mods, inputs: Vec::from_slice(inputs).unwrap(), double }
    }

    fn engine(triggers: &[Trigger]) -> Engine {
        let mut e = Engine::new();
        for (i, t) in triggers.iter().enumerate() {
            e.set(i, Some(Hotkey { trigger: t.clone(), does: Does::Switch(SwitchTo::Recent) }));
        }
        e.step(&Held::default(), false, 0);
        e
    }

    #[test]
    fn recording_ignores_what_was_held_when_it_began() {
        let enter = Input::Key(0x28);
        let mut e = engine(&[]);
        e.step(&held(0, &[enter]), false, 10);
        e.record(0, Does::Awake, 20);
        e.step(&held(0, &[enter]), true, 30);
        e.step(&held(0, &[]), false, 40);
        assert_eq!(e.tick(40 + DOUBLE_MS * 2), Event::None);
        e.step(&held(0, &[F12]), false, 1000);
        e.step(&held(0, &[]), false, 1050);
        assert_eq!(e.tick(1000 + DOUBLE_MS), Event::Recorded(0));
        assert_eq!(e.slots()[0].as_ref().unwrap().trigger, trigger(0, &[F12], false));
    }

    #[test]
    fn combination_fires_once_and_is_hidden_until_released() {
        let mut e = engine(&[trigger(LCTRL, &[F12], false)]);
        assert_eq!(e.step(&held(RCTRL, &[]), false, 10), Event::None);
        assert_eq!(e.step(&held(RCTRL, &[F12]), false, 20), Event::Fired(0));
        assert_eq!(e.step(&held(RCTRL, &[F12]), false, 30), Event::None);
        // Ctrl goes up first: F12 must not turn into a key press.
        assert_eq!(e.step(&held(0, &[F12]), false, 40), Event::None);
        assert!(e.hides(F12));
        e.step(&held(0, &[]), false, 50);
        assert!(!e.hides(F12));
        // Without ctrl it is an ordinary key.
        assert_eq!(e.step(&held(0, &[F12]), false, 60), Event::None);
        assert!(!e.hides(F12));
    }

    #[test]
    fn a_modifier_alone_fires_on_release_unless_it_was_used() {
        let mut e = engine(&[trigger(RCTRL, &[], false)]);
        e.step(&held(RCTRL, &[]), false, 0);
        assert_eq!(e.step(&held(0, &[]), false, 100), Event::Fired(0));
        // Again: taps do not need a step in between.
        e.step(&held(RCTRL, &[]), false, 1000);
        assert_eq!(e.step(&held(0, &[]), false, 1100), Event::Fired(0));
        // As part of ctrl+C.
        e.step(&held(RCTRL, &[]), false, 2000);
        e.step(&held(RCTRL, &[C]), false, 2050);
        e.step(&held(RCTRL, &[]), false, 2100);
        assert_eq!(e.step(&held(0, &[]), false, 2150), Event::None);
        // With the wheel, held long, the other ctrl, or with shift.
        e.step(&held(RCTRL, &[]), false, 3000);
        e.step(&held(RCTRL, &[]), true, 3050);
        assert_eq!(e.step(&held(0, &[]), false, 3100), Event::None);
        e.step(&held(RCTRL, &[]), false, 4000);
        assert_eq!(e.step(&held(0, &[]), false, 4000 + TAP_MS), Event::None);
        e.step(&held(LCTRL, &[]), false, 5000);
        assert_eq!(e.step(&held(0, &[]), false, 5100), Event::None);
        e.step(&held(RCTRL, &[]), false, 6000);
        e.step(&held(RCTRL | 0x02, &[]), false, 6010);
        e.step(&held(RCTRL, &[]), false, 6020);
        assert_eq!(e.step(&held(0, &[]), false, 6030), Event::None);
        // Let go of C last: the modifier was not tapped either.
        e.step(&held(0, &[C]), false, 7000);
        e.step(&held(RCTRL, &[C]), false, 7010);
        e.step(&held(RCTRL, &[]), false, 7020);
        assert_eq!(e.step(&held(0, &[]), false, 7030), Event::None);
    }

    #[test]
    fn double_tap_hides_only_the_second_press() {
        let mut e = engine(&[trigger(0, &[DPI], true)]);
        assert_eq!(e.step(&held(0, &[DPI]), false, 1000), Event::None);
        assert!(!e.hides(DPI));
        e.step(&held(0, &[]), false, 1050);
        assert_eq!(e.step(&held(0, &[DPI]), false, 1200), Event::Fired(0));
        assert!(e.hides(DPI));
        e.step(&held(0, &[]), false, 1250);
        // A third press starts over.
        assert_eq!(e.step(&held(0, &[DPI]), false, 1300), Event::None);
        e.step(&held(0, &[]), false, 1350);
        // Too slow.
        assert_eq!(e.step(&held(0, &[DPI]), false, 1300 + DOUBLE_MS), Event::None);
        e.step(&held(0, &[]), false, 1800);
        // Something else in between.
        e.step(&held(0, &[C]), false, 1820);
        e.step(&held(0, &[]), false, 1840);
        assert_eq!(e.step(&held(0, &[DPI]), false, 1860), Event::None);
    }

    #[test]
    fn double_tap_of_a_modifier() {
        let mut e = engine(&[trigger(RCTRL, &[], true)]);
        e.step(&held(RCTRL, &[]), false, 1000);
        assert_eq!(e.step(&held(0, &[]), false, 1080), Event::None);
        e.step(&held(RCTRL, &[]), false, 1200);
        assert_eq!(e.step(&held(0, &[]), false, 1280), Event::Fired(0));
        // Ctrl, ctrl+C.
        e.step(&held(RCTRL, &[]), false, 2000);
        e.step(&held(0, &[]), false, 2080);
        e.step(&held(RCTRL, &[]), false, 2200);
        e.step(&held(RCTRL, &[C]), false, 2220);
        e.step(&held(0, &[]), false, 2280);
        // ... and the next tap is a first one.
        e.step(&held(RCTRL, &[]), false, 2300);
        assert_eq!(e.step(&held(0, &[]), false, 2350), Event::None);
    }

    #[test]
    fn the_most_specific_hotkey_wins() {
        let mut e = engine(&[
            trigger(0, &[DPI], false),
            trigger(LCTRL, &[DPI], false),
            trigger(0, &[LEFT, RIGHT], false),
            trigger(0, &[DPI], true),
        ]);
        assert_eq!(e.step(&held(LCTRL, &[DPI]), false, 10), Event::Fired(1));
        e.step(&held(0, &[]), false, 20);
        assert_eq!(e.step(&held(0, &[LEFT]), false, 1010), Event::None);
        assert!(!e.hides(LEFT));
        assert_eq!(e.step(&held(0, &[LEFT, RIGHT]), false, 1020), Event::Fired(2));
        assert!(e.hides(LEFT) && e.hides(RIGHT));
        // Either may be let go first without the other coming back.
        e.step(&held(0, &[LEFT]), false, 1030);
        assert!(e.hides(LEFT));
        e.step(&held(0, &[]), false, 1040);
        // One press, then quickly another.
        assert_eq!(e.step(&held(0, &[DPI]), false, 2000), Event::Fired(0));
        e.step(&held(0, &[]), false, 2050);
        assert_eq!(e.step(&held(0, &[DPI]), false, 2200), Event::Fired(3));
    }

    #[test]
    fn mouse_button_hotkey_ignores_modifiers() {
        let mut e = engine(&[trigger(0, &[Input::Button(3)], false)]);
        assert_eq!(e.step(&held(0x02, &[Input::Button(3)]), false, 10), Event::Fired(0));
    }

    fn record(e: &mut Engine, steps: &[(u32, Held)]) -> Event {
        e.record(5, Does::Awake, 0);
        for (at, h) in steps {
            let event = e.step(h, false, *at);
            if event != Event::None {
                return event;
            }
        }
        let end = steps.last().map_or(0, |s| s.0);
        e.tick(end + DOUBLE_MS)
    }

    #[test]
    fn recording_a_combination() {
        let mut e = engine(&[]);
        let event = record(&mut e, &[(10, held(RCTRL, &[])), (20, held(RCTRL, &[F12])), (30, held(0, &[F12])), (40, held(0, &[]))]);
        assert_eq!(event, Event::Recorded(5));
        assert_eq!(e.recording(), None);
        let h = e.slots()[5].clone().unwrap();
        assert_eq!(h, Hotkey { trigger: trigger(LCTRL, &[F12], false), does: Does::Awake });
        // Works right away.
        e.step(&held(LCTRL, &[]), false, 1000);
        assert_eq!(e.step(&held(LCTRL, &[F12]), false, 1010), Event::Fired(5));
    }

    #[test]
    fn recording_a_double_tap_and_a_modifier() {
        let mut e = engine(&[]);
        let tap = [(10, held(0, &[DPI])), (60, held(0, &[])), (200, held(0, &[DPI])), (250, held(0, &[]))];
        assert_eq!(record(&mut e, &tap), Event::Recorded(5));
        assert_eq!(e.slots()[5].as_ref().unwrap().trigger, trigger(0, &[DPI], true));

        let mut e = engine(&[]);
        assert_eq!(record(&mut e, &[(10, held(RCTRL, &[])), (60, held(0, &[]))]), Event::Recorded(5));
        assert_eq!(e.slots()[5].as_ref().unwrap().trigger, trigger(RCTRL, &[], false));
    }

    #[test]
    fn recording_refuses_everyday_clicks_and_duplicates_and_gives_up() {
        let mut e = engine(&[trigger(0, &[F12], false)]);
        assert!(matches!(record(&mut e, &[(10, held(0, &[LEFT])), (60, held(0, &[]))]), Event::RecordingFailed(_)));
        assert!(matches!(record(&mut e, &[(10, held(0, &[F12])), (60, held(0, &[]))]), Event::RecordingFailed(_)));
        assert_eq!(record(&mut e, &[(10, held(0, &[LEFT])), (20, held(0, &[LEFT, RIGHT])), (60, held(0, &[]))]), Event::Recorded(5));
        e.record(6, Does::Awake, 5000);
        assert_eq!(e.tick(5000 + RECORDING_MS - 1), Event::None);
        assert!(matches!(e.tick(5000 + RECORDING_MS), Event::RecordingFailed(_)));
        assert_eq!(e.recording(), None);
    }

    #[test]
    fn storage_round_trips() {
        for t in [
            trigger(5, &[F12], false),
            trigger(0, &[LEFT, RIGHT], false),
            trigger(0, &[DPI], true),
            trigger(RCTRL, &[], false),
            trigger(0, &[Input::Consumer(0x223), C, F12], false),
        ] {
            assert_eq!(Trigger::from_bytes(&t.to_bytes()), Some(t));
        }
        assert_eq!(Trigger::from_bytes(&[0; Trigger::BYTES]), None);
        assert_eq!(Trigger::from_bytes(&trigger(0, &[LEFT], true).to_bytes()), None);
        assert_eq!(Trigger::from_old_bytes([1, 1, 0x45]), Some(trigger(1, &[F12], false)));
        assert_eq!(Trigger::from_old_bytes([2, 0x10, 0]), Some(trigger(0, &[Input::Button(4)], false)));
        assert_eq!(Trigger::from_old_bytes([0; 3]), None);
        for b in 0..=255 {
            if let Some(does) = Does::from_byte(b) {
                assert_eq!(does.to_byte(), b);
            }
        }
    }

    #[test]
    fn names() {
        let name = |t: Trigger| {
            let mut s = std::string::String::new();
            t.write(&mut s).unwrap();
            s
        };
        assert_eq!(name(trigger(5, &[F12], false)), "ctrl+alt+F12");
        assert_eq!(name(trigger(RCTRL, &[], true)), "right ctrl");
        assert_eq!(name(trigger(0, &[LEFT, RIGHT], false)), "left button+right button");
        assert_eq!(name(trigger(0, &[DPI], false)), "dpi button of device 1");
    }

    #[test]
    fn diverted_outputs() {
        let name = |t| {
            let mut s = std::string::String::new();
            divert::write(&mut s, t).unwrap();
            s
        };
        for n in ["f13", "f24", "mouse6", "mouse8", "mute", "volume-up", "previous-track", "none"] {
            let target = divert::parse(n).unwrap();
            assert!(divert::is(target), "{n}");
            assert_eq!(name(target), n);
        }
        for n in ["f12", "f25", "mouse3", "mouse9", "mouse", "switch", ""] {
            assert_eq!(divert::parse(n), None, "{n}");
        }
        assert_eq!(divert::shown(divert::parse("f13").unwrap()), Some(Input::Key(0x68)));
        assert_eq!(divert::shown(divert::parse("mouse6").unwrap()), Some(Input::Button(5)));
        assert_eq!(divert::shown(divert::parse("mute").unwrap()), Some(Input::Consumer(0xE2)));
        assert_eq!(divert::shown(divert::parse("none").unwrap()), None);
        assert!(!divert::is(0x00ED) && !divert::is(0));
        let f13 = divert::parse("f13").unwrap();
        assert_eq!(name(divert::free([0x53, f13].into_iter())), "f14");
    }
}
