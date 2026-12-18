//! Merges the input of every upstream device and sends it to exactly one
//! host ("target"), and decides when to switch targets.
//!
//! The router never talks to hardware. Reports go out through a [`Sink`];
//! the firmware decides which targets exist and performs the switch by
//! calling [`Router::switch_to`].

use crate::descriptor::{bits, signed_bits, Axis, Kind, Layout};
use crate::hotkey::{Does, Engine, Event, Held, Hotkey, Input, MAX_HOTKEYS};
use crate::report::{ConsumerReport, KeyboardReport, MouseReport, Out};

/// Where reports go: `target` is the host index chosen by the firmware.
pub trait Sink {
    fn send(&mut self, target: u8, out: Out);
}

/// What the firmware has to do after feeding a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// A hotkey was pressed. `button` says that it is a single diverted
    /// button, which can also be held.
    Hotkey { does: Does, button: bool },
    /// The hotkey in this slot was recorded (and is now active): persist it.
    Recorded(usize),
    RecordingFailed(&'static str),
}

/// A diverted button that is held, and what the host sees of it.
pub type Control = (u16, Option<Input>);
/// Diverted buttons a device can report as held at the same time.
pub const CONTROLS_HELD: usize = 4;

const KEYS_PER_REPORT: usize = 6;

#[derive(Clone, Copy, Default)]
struct KeySlot {
    report_id: u8,
    used: bool,
    modifiers: u8,
    keys: [u8; KEYS_PER_REPORT],
}

#[derive(Clone, Copy, Default)]
struct ConsumerSlot {
    report_id: u8,
    used: bool,
    usages: [u16; 2],
}

/// What one upstream device currently holds down. A device may spread its
/// keys over several reports (for example a boot report plus an NKRO
/// bitmap), so state is kept per report ID.
#[derive(Clone, Copy, Default)]
struct Device {
    keys: [KeySlot; 3],
    consumer: [ConsumerSlot; 2],
    buttons: u8,
    controls: [Control; CONTROLS_HELD],
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Merged {
    keyboard: KeyboardReport,
    consumer: ConsumerReport,
    buttons: u8,
}

fn add_key(keys: &mut [u8; 6], key: u8) {
    // 0 = none, 1..=3 = rollover / error codes.
    if key < 4 || keys.contains(&key) {
        return;
    }
    if let Some(free) = keys.iter_mut().find(|k| **k == 0) {
        *free = key;
    }
}

fn add_usage(usages: &mut [u16; 2], usage: u16) {
    if usage == 0 || usages.contains(&usage) {
        return;
    }
    if let Some(free) = usages.iter_mut().find(|u| **u == 0) {
        *free = usage;
    }
}

pub struct Router<const D: usize> {
    devices: [Device; D],
    active: u8,
    hotkeys: Engine,
    /// What the active host currently believes is held.
    sent: Merged,
    /// After a switch (or a recording), swallow input until everything has
    /// been released so the new host never sees half a key press.
    mute_keyboard: bool,
    mute_consumer: bool,
    mute_buttons: bool,
}

impl<const D: usize> Router<D> {
    pub const fn new() -> Self {
        const DEVICE: Device = Device {
            keys: [KeySlot { report_id: 0, used: false, modifiers: 0, keys: [0; 6] }; 3],
            consumer: [ConsumerSlot { report_id: 0, used: false, usages: [0; 2] }; 2],
            buttons: 0,
            controls: [(0, None); CONTROLS_HELD],
        };
        Self {
            devices: [DEVICE; D],
            active: 0,
            hotkeys: Engine::new(),
            sent: Merged {
                keyboard: KeyboardReport { modifiers: 0, keys: [0; 6] },
                consumer: ConsumerReport { usages: [0; 2] },
                buttons: 0,
            },
            mute_keyboard: false,
            mute_consumer: false,
            mute_buttons: false,
        }
    }

    pub fn active(&self) -> u8 {
        self.active
    }

    pub fn hotkeys(&self) -> &[Option<Hotkey>; MAX_HOTKEYS] {
        self.hotkeys.slots()
    }

    pub fn set_hotkey(&mut self, slot: usize, hotkey: Option<Hotkey>) {
        self.hotkeys.set(slot, hotkey);
    }

    /// The hotkey slot being recorded into.
    pub fn recording(&self) -> Option<usize> {
        self.hotkeys.recording()
    }

    /// The next key, button or combination becomes a hotkey instead of
    /// being sent to a host.
    pub fn start_recording(&mut self, slot: usize, does: Does, now: u32, sink: &mut impl Sink) {
        self.release_all(sink);
        self.hotkeys.record(slot, does, now);
    }

    pub fn cancel_recording(&mut self, sink: &mut impl Sink) {
        self.hotkeys.cancel_recording();
        self.release_all(sink);
    }

    /// Call every now and then, with the time in milliseconds: a recording
    /// also ends when nothing more happens.
    pub fn tick(&mut self, now: u32, sink: &mut impl Sink) -> Action {
        let event = self.hotkeys.tick(now);
        self.finished(event, sink)
    }

    /// Feed one input report from upstream device `device`. `now` is the
    /// time in milliseconds.
    pub fn on_report(
        &mut self,
        device: usize,
        layout: &Layout,
        report_id: u8,
        data: &[u8],
        now: u32,
        sink: &mut impl Sink,
    ) -> Action {
        let Some(dev) = self.devices.get_mut(device) else {
            return Action::None;
        };
        let motion = decode(dev, layout, report_id, data);
        self.update(motion, now, sink)
    }

    /// The diverted buttons of `device` that are held now.
    pub fn on_controls(&mut self, device: usize, held: &[Control], now: u32, sink: &mut impl Sink) -> Action {
        let Some(dev) = self.devices.get_mut(device) else {
            return Action::None;
        };
        dev.controls = Default::default();
        for (place, control) in dev.controls.iter_mut().zip(held) {
            *place = *control;
        }
        self.update(MouseReport::default(), now, sink)
    }

    /// Whether the active host sees a mouse button held.
    pub fn dragging(&self) -> bool {
        self.sent.buttons != 0
    }

    /// Whether the active host sees anything held.
    pub fn holding(&self) -> bool {
        self.sent != Merged::default()
    }

    /// Press a key (or modifier) on any host, or let go of it again, without
    /// it counting as input. Letting go leaves the host with what is held
    /// for it by then, whichever host is active by then.
    pub fn press(&mut self, target: u8, key: u8, down: bool, sink: &mut impl Sink) {
        let mut report = if target == self.active { self.sent.keyboard } else { KeyboardReport::default() };
        match key {
            _ if !down => {}
            0xE0..=0xE7 => report.modifiers |= 1 << (key - 0xE0),
            _ => add_key(&mut report.keys, key),
        }
        sink.send(target, Out::Keyboard(report));
    }

    /// Move the pointer of any host a little, without it counting as input.
    pub fn nudge(&mut self, target: u8, x: i16, y: i16, sink: &mut impl Sink) {
        let buttons = if target == self.active { self.sent.buttons } else { 0 };
        sink.send(target, Out::Mouse(MouseReport { buttons, x, y, ..Default::default() }));
    }

    /// Forget everything device `device` holds down (it disconnected).
    pub fn clear_device(&mut self, device: usize, now: u32, sink: &mut impl Sink) -> Action {
        if let Some(dev) = self.devices.get_mut(device) {
            *dev = Device::default();
            // What the disappearing device let go of is nobody pressing a
            // hotkey, but it may end a recording.
            let action = self.update(MouseReport::default(), now, sink);
            if !matches!(action, Action::Hotkey { .. }) {
                return action;
            }
        }
        Action::None
    }

    /// Make `target` the host that receives input. The old host is told
    /// that everything was released; the new one sees nothing until every
    /// key and button that is physically held has been let go.
    pub fn switch_to(&mut self, target: u8, sink: &mut impl Sink) {
        if target == self.active {
            return;
        }
        self.release_all(sink);
        self.active = target;
    }

    /// Tell the active host that everything was released, and keep quiet
    /// until that is actually true.
    pub fn release_all(&mut self, sink: &mut impl Sink) {
        if !self.sent.keyboard.is_neutral() {
            sink.send(self.active, Out::Keyboard(KeyboardReport::default()));
        }
        if !self.sent.consumer.is_neutral() {
            sink.send(self.active, Out::Consumer(ConsumerReport::default()));
        }
        if self.sent.buttons != 0 {
            sink.send(self.active, Out::Mouse(MouseReport::default()));
        }
        self.sent = Merged::default();
        let held = self.merged();
        self.mute_keyboard = !held.keyboard.is_neutral();
        self.mute_consumer = !held.consumer.is_neutral();
        self.mute_buttons = held.buttons != 0;
    }

    /// What is physically held, as the hotkeys see it.
    fn held(&self) -> Held {
        let mut held = Held::default();
        let mut add = |input| {
            if !held.inputs.contains(&input) {
                let _ = held.inputs.push(input);
            }
        };
        for (n, dev) in self.devices.iter().enumerate() {
            for slot in dev.keys.iter().filter(|s| s.used) {
                held.mods |= slot.modifiers;
                slot.keys.iter().filter(|k| **k != 0).for_each(|k| add(Input::Key(*k)));
            }
            for slot in dev.consumer.iter().filter(|s| s.used) {
                slot.usages.iter().filter(|u| **u != 0).for_each(|u| add(Input::Consumer(*u)));
            }
            (0..8).filter(|b| dev.buttons & (1 << b) != 0).for_each(|b| add(Input::Button(b)));
            dev.controls.iter().filter(|c| c.0 != 0).for_each(|c| add(Input::Control { device: n as u8, cid: c.0 }));
        }
        held
    }

    /// What the host is to see of it.
    fn merged(&self) -> Merged {
        let mut m = Merged::default();
        for (n, dev) in self.devices.iter().enumerate() {
            for slot in dev.keys.iter().filter(|s| s.used) {
                m.keyboard.modifiers |= slot.modifiers;
                for key in slot.keys.into_iter().filter(|k| !self.hotkeys.hides(Input::Key(*k))) {
                    add_key(&mut m.keyboard.keys, key);
                }
            }
            for slot in dev.consumer.iter().filter(|s| s.used) {
                for usage in slot.usages.into_iter().filter(|u| !self.hotkeys.hides(Input::Consumer(*u))) {
                    add_usage(&mut m.consumer.usages, usage);
                }
            }
            for b in (0..8).filter(|b| !self.hotkeys.hides(Input::Button(*b))) {
                m.buttons |= dev.buttons & (1 << b);
            }
            for (cid, shown) in dev.controls {
                if self.hotkeys.hides(Input::Control { device: n as u8, cid }) {
                    continue;
                }
                match shown {
                    Some(Input::Key(key)) => add_key(&mut m.keyboard.keys, key),
                    Some(Input::Button(b)) => m.buttons |= 1 << b,
                    Some(Input::Consumer(usage)) => add_usage(&mut m.consumer.usages, usage),
                    Some(Input::Control { .. }) | None => {}
                }
            }
        }
        m
    }

    /// Translates what the hotkeys report; after a recording the host sees
    /// nothing until everything has been let go.
    fn finished(&mut self, event: Event, sink: &mut impl Sink) -> Action {
        match event {
            Event::None => Action::None,
            Event::Fired(slot) => match &self.hotkeys.slots()[slot] {
                Some(hotkey) => Action::Hotkey {
                    does: hotkey.does,
                    button: matches!(hotkey.trigger.inputs.as_slice(), [Input::Control { .. }]),
                },
                None => Action::None,
            },
            Event::Recorded(slot) => {
                self.release_all(sink);
                Action::Recorded(slot)
            }
            Event::RecordingFailed(why) => {
                self.release_all(sink);
                Action::RecordingFailed(why)
            }
        }
    }

    fn update(&mut self, motion: MouseReport, now: u32, sink: &mut impl Sink) -> Action {
        let recording = self.hotkeys.recording().is_some();
        let event = self.hotkeys.step(&self.held(), motion.wheel != 0 || motion.pan != 0, now);
        let action = self.finished(event, sink);
        if recording {
            return action;
        }
        let m = self.merged();

        if self.mute_keyboard {
            self.mute_keyboard = !m.keyboard.is_neutral();
        } else if m.keyboard != self.sent.keyboard {
            self.sent.keyboard = m.keyboard;
            sink.send(self.active, Out::Keyboard(m.keyboard));
        }

        if self.mute_consumer {
            self.mute_consumer = !m.consumer.is_neutral();
        } else if m.consumer != self.sent.consumer {
            self.sent.consumer = m.consumer;
            sink.send(self.active, Out::Consumer(m.consumer));
        }

        let buttons = if self.mute_buttons {
            self.mute_buttons = m.buttons != 0;
            0
        } else {
            m.buttons
        };
        let moved = motion.x != 0 || motion.y != 0 || motion.wheel != 0 || motion.pan != 0;
        if moved || buttons != self.sent.buttons {
            self.sent.buttons = buttons;
            sink.send(self.active, Out::Mouse(MouseReport { buttons, ..motion }));
        }
        action
    }
}

impl<const D: usize> Default for Router<D> {
    fn default() -> Self {
        Self::new()
    }
}

/// Apply one report to a device's held state; returns the relative motion
/// it carried (buttons are left at zero).
fn decode(dev: &mut Device, layout: &Layout, report_id: u8, data: &[u8]) -> MouseReport {
    let mut motion = MouseReport::default();
    let mut keys: Option<KeySlot> = None;
    let mut consumer: Option<ConsumerSlot> = None;
    let mut buttons: Option<u8> = None;

    for e in layout.extracts.iter().filter(|e| e.report_id == report_id) {
        let offset = e.bit_offset as u32;
        let size = e.size as u32;
        match e.kind {
            Kind::Modifiers { usage_min } => {
                let slot = keys.get_or_insert_with(Default::default);
                for n in 0..e.count as u32 {
                    let bit = usage_min as u32 + n - 0xE0;
                    if bit < 8 && bits(data, offset + n, 1) != 0 {
                        slot.modifiers |= 1 << bit;
                    }
                }
            }
            Kind::KeyBitmap { usage_min } => {
                let slot = keys.get_or_insert_with(Default::default);
                for n in 0..e.count as u32 {
                    if bits(data, offset + n, 1) != 0 {
                        key_down(slot, usage_min as u32 + n);
                    }
                }
            }
            Kind::KeyArray { base } => {
                let slot = keys.get_or_insert_with(Default::default);
                for n in 0..e.count as u32 {
                    let value = bits(data, offset + n * size, size);
                    if value != 0 || base > 0 {
                        key_down(slot, (value as i32 + base as i32).max(0) as u32);
                    }
                }
            }
            Kind::Buttons { first } => {
                let b = buttons.get_or_insert(0);
                for n in 0..e.count as u32 {
                    let number = first as u32 + n; // 1-based
                    if (1..=8).contains(&number) && bits(data, offset + n, 1) != 0 {
                        *b |= 1 << (number - 1);
                    }
                }
            }
            Kind::Axis(axis) => {
                let v = signed_bits(data, offset, size);
                match axis {
                    Axis::X => motion.x = v.clamp(-32767, 32767) as i16,
                    Axis::Y => motion.y = v.clamp(-32767, 32767) as i16,
                    Axis::Wheel => motion.wheel = v.clamp(-127, 127) as i8,
                    Axis::Pan => motion.pan = v.clamp(-127, 127) as i8,
                }
            }
            Kind::ConsumerArray { base } => {
                let slot = consumer.get_or_insert_with(Default::default);
                for n in 0..e.count as u32 {
                    let value = bits(data, offset + n * size, size);
                    if value != 0 {
                        add_usage(&mut slot.usages, (value as i32 + base as i32).clamp(0, 0xFFFF) as u16);
                    }
                }
            }
            Kind::ConsumerBit { usage } => {
                let slot = consumer.get_or_insert_with(Default::default);
                if bits(data, offset, 1) != 0 {
                    add_usage(&mut slot.usages, usage);
                }
            }
        }
    }

    if let Some(mut new) = keys {
        new.report_id = report_id;
        new.used = true;
        let i = dev
            .keys
            .iter()
            .position(|s| s.used && s.report_id == report_id)
            .or_else(|| dev.keys.iter().position(|s| !s.used))
            .unwrap_or(dev.keys.len() - 1);
        dev.keys[i] = new;
    }
    if let Some(mut new) = consumer {
        new.report_id = report_id;
        new.used = true;
        let i = dev
            .consumer
            .iter()
            .position(|s| s.used && s.report_id == report_id)
            .or_else(|| dev.consumer.iter().position(|s| !s.used))
            .unwrap_or(dev.consumer.len() - 1);
        dev.consumer[i] = new;
    }
    if let Some(b) = buttons {
        dev.buttons = b;
    }
    motion
}

fn key_down(slot: &mut KeySlot, usage: u32) {
    if (0xE0..=0xE7).contains(&usage) {
        slot.modifiers |= 1 << (usage - 0xE0);
    } else if usage <= 0xFF {
        add_key(&mut slot.keys, usage as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::SwitchTo;
    use crate::descriptor::parse;
    use crate::hotkey::Trigger;
    use crate::report::BLE_REPORT_MAP;

    #[derive(Default)]
    struct Log(Vec<(u8, Out)>);

    impl Sink for Log {
        fn send(&mut self, target: u8, out: Out) {
            self.0.push((target, out));
        }
    }

    impl Log {
        fn take(&mut self) -> Vec<(u8, Out)> {
            core::mem::take(&mut self.0)
        }
    }

    fn kbd(modifiers: u8, keys: &[u8]) -> Out {
        let mut k = [0u8; 6];
        k[..keys.len()].copy_from_slice(keys);
        Out::Keyboard(KeyboardReport { modifiers, keys: k })
    }

    /// Keyboard report for the canonical layout (report ID 1).
    fn key_report(modifiers: u8, keys: &[u8]) -> [u8; 8] {
        let mut r = [0u8; 8];
        r[0] = modifiers;
        r[2..2 + keys.len()].copy_from_slice(keys);
        r
    }

    fn mouse_report(buttons: u8, x: i16, y: i16) -> [u8; 7] {
        MouseReport { buttons, x, y, wheel: 0, pan: 0 }.to_bytes()
    }

    const RECENT: Does = Does::Switch(SwitchTo::Recent);
    const SWITCH: Action = Action::Hotkey { does: RECENT, button: false };

    fn hotkey(mods: u8, inputs: &[Input]) -> Option<Hotkey> {
        let trigger = Trigger { mods, inputs: heapless::Vec::from_slice(inputs).unwrap(), double: false };
        Some(Hotkey { trigger, does: RECENT })
    }

    const CTRL: u8 = 0x01;
    const RIGHT_CTRL: u8 = 0x10;
    const F12: u8 = 0x45;
    const A: u8 = 0x04;
    const B: u8 = 0x05;

    #[test]
    fn keys_and_motion_reach_the_active_host() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<2> = Router::new();
        let mut log = Log::default();
        assert_eq!(r.on_report(0, &layout, 1, &key_report(0, &[A]), 0, &mut log), Action::None);
        r.on_report(1, &layout, 2, &mouse_report(1, 5, -3), 0, &mut log);
        // An identical keyboard report produces nothing new.
        r.on_report(0, &layout, 1, &key_report(0, &[A]), 0, &mut log);
        assert_eq!(
            log.take(),
            vec![
                (0, kbd(0, &[A])),
                (0, Out::Mouse(MouseReport { buttons: 1, x: 5, y: -3, wheel: 0, pan: 0 })),
            ]
        );
    }

    #[test]
    fn two_keyboards_are_merged() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<2> = Router::new();
        let mut log = Log::default();
        r.on_report(0, &layout, 1, &key_report(CTRL, &[A]), 0, &mut log);
        r.on_report(1, &layout, 1, &key_report(0, &[B]), 0, &mut log);
        r.clear_device(0, 0, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(CTRL, &[A])), (0, kbd(CTRL, &[A, B])), (0, kbd(0, &[B]))]);
    }

    #[test]
    fn trigger_switches_without_leaking_keys() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.set_hotkey(0, hotkey(CTRL, &[Input::Key(F12)]));

        // Ctrl goes to host 0 as usual.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[]), 0, &mut log), Action::None);
        // Ctrl+F12 (either ctrl) fires; F12 itself is never forwarded.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[F12]), 0, &mut log), SWITCH);
        r.switch_to(1, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(RIGHT_CTRL, &[])), (0, kbd(0, &[]))]);

        // Still holding: no repeat, and host 1 hears nothing yet.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[F12]), 0, &mut log), Action::None);
        r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[]), 0, &mut log);
        r.on_report(0, &layout, 1, &key_report(0, &[]), 0, &mut log);
        assert!(log.take().is_empty());

        // Fresh input goes to host 1.
        r.on_report(0, &layout, 1, &key_report(0, &[A]), 0, &mut log);
        assert_eq!(log.take(), vec![(1, kbd(0, &[A]))]);

        // F12 alone is an ordinary key.
        r.on_report(0, &layout, 1, &key_report(0, &[]), 0, &mut log);
        assert_eq!(r.on_report(0, &layout, 1, &key_report(0, &[F12]), 0, &mut log), Action::None);
        assert_eq!(log.take(), vec![(1, kbd(0, &[])), (1, kbd(0, &[F12]))]);
    }

    #[test]
    fn switching_with_nothing_held_does_not_swallow_the_next_key() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.switch_to(1, &mut log); // hardware button
        r.on_report(0, &layout, 1, &key_report(0, &[A]), 0, &mut log);
        assert_eq!(log.take(), vec![(1, kbd(0, &[A]))]);
    }

    #[test]
    fn mouse_button_trigger_is_hidden_but_motion_passes() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.set_hotkey(0, hotkey(0, &[Input::Button(4)]));
        assert_eq!(r.on_report(0, &layout, 2, &mouse_report(0x11, 2, 0), 0, &mut log), SWITCH);
        assert_eq!(log.take(), vec![(0, Out::Mouse(MouseReport { buttons: 1, x: 2, y: 0, wheel: 0, pan: 0 }))]);
        r.switch_to(1, &mut log);
        // Left button is still down: host 0 gets a release, host 1 only motion.
        r.on_report(0, &layout, 2, &mouse_report(0x01, 1, 1), 0, &mut log);
        assert_eq!(
            log.take(),
            vec![
                (0, Out::Mouse(MouseReport::default())),
                (1, Out::Mouse(MouseReport { buttons: 0, x: 1, y: 1, wheel: 0, pan: 0 })),
            ]
        );
    }

    #[test]
    fn recording_captures_the_next_key_and_does_not_fire() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.start_recording(2, RECENT, 0, &mut log);
        // Nothing is forwarded meanwhile.
        for (at, report) in [(10, key_report(CTRL, &[])), (20, key_report(CTRL, &[F12])), (30, key_report(0, &[]))] {
            assert_eq!(r.on_report(0, &layout, 1, &report, at, &mut log), Action::None);
        }
        assert_eq!(r.tick(100, &mut log), Action::None);
        assert_eq!(r.tick(1000, &mut log), Action::Recorded(2));
        assert!(log.take().is_empty());
        assert_eq!(r.hotkeys()[2], hotkey(CTRL, &[Input::Key(F12)]));
        // The next press is for real.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(CTRL, &[F12]), 2000, &mut log), SWITCH);
    }

    #[test]
    fn a_modifier_hotkey_does_not_change_what_the_host_sees() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.set_hotkey(0, hotkey(RIGHT_CTRL, &[]));
        assert_eq!(r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[]), 0, &mut log), Action::None);
        assert_eq!(log.take(), vec![(0, kbd(RIGHT_CTRL, &[]))]);
        r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[A]), 50, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(RIGHT_CTRL, &[A]))]);
        assert_eq!(r.on_report(0, &layout, 1, &key_report(0, &[]), 100, &mut log), Action::None);
        assert_eq!(log.take(), vec![(0, kbd(0, &[]))]);
        // Tapped alone: the release has reached the host when it fires.
        r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[]), 200, &mut log);
        assert_eq!(r.on_report(0, &layout, 1, &key_report(0, &[]), 260, &mut log), SWITCH);
        assert_eq!(log.take(), vec![(0, kbd(RIGHT_CTRL, &[])), (0, kbd(0, &[]))]);
    }

    #[test]
    fn left_and_right_click_together() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.set_hotkey(0, hotkey(0, &[Input::Button(0), Input::Button(1)]));
        let click = |buttons| Out::Mouse(MouseReport { buttons, ..Default::default() });
        r.on_report(0, &layout, 2, &mouse_report(1, 0, 0), 0, &mut log);
        assert_eq!(r.on_report(0, &layout, 2, &mouse_report(3, 0, 0), 20, &mut log), SWITCH);
        // The first button reached the host as a click.
        assert_eq!(log.take(), vec![(0, click(1)), (0, click(0))]);
        // The host it would have switched to was away: letting go of one
        // button first does not click the other.
        r.on_report(0, &layout, 2, &mouse_report(1, 0, 0), 40, &mut log);
        r.on_report(0, &layout, 2, &mouse_report(0, 0, 0), 60, &mut log);
        assert!(log.take().is_empty());
        r.on_report(0, &layout, 2, &mouse_report(1, 0, 0), 80, &mut log);
        assert_eq!(log.take(), vec![(0, click(1))]);
    }

    #[test]
    fn diverted_buttons_reach_the_host_unless_they_fire() {
        const F13: u8 = 0x68;
        const DPI: u16 = 0xED;
        let mut r: Router<2> = Router::new();
        let mut log = Log::default();
        let down = [(DPI, Some(Input::Key(F13)))];
        assert_eq!(r.on_controls(1, &down, 0, &mut log), Action::None);
        r.on_controls(1, &[], 50, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(0, &[F13])), (0, kbd(0, &[]))]);

        r.set_hotkey(0, hotkey(0, &[Input::Control { device: 1, cid: DPI }]));
        assert_eq!(r.on_controls(1, &down, 100, &mut log), Action::Hotkey { does: RECENT, button: true });
        r.on_controls(1, &[], 150, &mut log);
        assert!(log.take().is_empty());
        // Another output, and a button that shows the host nothing.
        r.set_hotkey(0, None);
        r.on_controls(1, &[(DPI, Some(Input::Button(5))), (0xEE, None)], 200, &mut log);
        assert_eq!(log.take(), vec![(0, Out::Mouse(MouseReport { buttons: 0x20, ..Default::default() }))]);
        // Going away lets go.
        r.clear_device(1, 250, &mut log);
        assert_eq!(log.take(), vec![(0, Out::Mouse(MouseReport::default()))]);
    }

    #[test]
    fn nudges_keep_held_buttons() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.on_report(0, &layout, 2, &mouse_report(1, 0, 0), 0, &mut log);
        log.take();
        r.nudge(0, 2, -1, &mut log);
        r.nudge(1, 2, -1, &mut log);
        let moved = |buttons| Out::Mouse(MouseReport { buttons, x: 2, y: -1, ..Default::default() });
        assert_eq!(log.take(), vec![(0, moved(1)), (1, moved(0))]);
    }

    #[test]
    fn own_key_presses_leave_what_is_held_alone() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        let keys = |modifiers, key| {
            Out::Keyboard(KeyboardReport { modifiers, keys: [key, 0, 0, 0, 0, 0] })
        };
        assert!(!r.holding());
        r.press(0, 0xE1, true, &mut log);
        r.press(1, 0x68, true, &mut log);
        assert_eq!(log.take(), vec![(0, keys(2, 0)), (1, keys(0, 0x68))]);
        // Somebody types before it is let go of.
        r.on_report(0, &layout, 1, &key_report(0, &[4]), 0, &mut log);
        assert!(r.holding());
        log.take();
        r.press(0, 0xE1, false, &mut log);
        r.press(1, 0x68, false, &mut log);
        assert_eq!(log.take(), vec![(0, keys(0, 4)), (1, keys(0, 0))]);
    }

    #[test]
    fn nkro_bitmap_keys_translate_to_boot_keys() {
        // Modifiers byte, then a bitmap starting at usage 4.
        let desc = [
            0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x07, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01,
            0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x19, 0x04, 0x29, 0x73, 0x95, 0x70, 0x81, 0x02, 0xC0,
        ];
        let layout = parse(&desc);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        let mut report = [0u8; 15];
        report[0] = 0x02; // left shift
        report[1] = 0b0000_0011; // usages 4 and 5
        r.on_report(0, &layout, 7, &report, 0, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(0x02, &[A, B]))]);
    }
}
