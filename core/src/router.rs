//! Merges the input of every upstream device and sends it to exactly one
//! host ("target"), and decides when to switch targets.
//!
//! The router never talks to hardware. Reports go out through a [`Sink`];
//! the firmware decides which targets exist and performs the switch by
//! calling [`Router::switch_to`].

use crate::descriptor::{bits, signed_bits, Axis, Kind, Layout};
use crate::report::{ConsumerReport, KeyboardReport, MouseReport, Out};

/// Where reports go: `target` is the host index chosen by the firmware.
pub trait Sink {
    fn send(&mut self, target: u8, out: Out);
}

/// The recorded key or button that switches hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// A key, pressed with exactly these modifiers. Left and right
    /// modifiers are not distinguished: bit 0 ctrl, 1 shift, 2 alt, 3 GUI.
    Key { mods: u8, key: u8 },
    /// A mouse button, as a single-bit mask of the canonical button byte.
    Button(u8),
    /// A consumer-control usage (media keys and the like).
    Consumer(u16),
}

impl Trigger {
    /// Fixed-size encoding for persistent storage.
    pub fn to_bytes(self) -> [u8; 3] {
        match self {
            Trigger::Key { mods, key } => [1, mods, key],
            Trigger::Button(mask) => [2, mask, 0],
            Trigger::Consumer(usage) => {
                let u = usage.to_le_bytes();
                [3, u[0], u[1]]
            }
        }
    }

    pub fn from_bytes(b: [u8; 3]) -> Option<Self> {
        match b[0] {
            1 if b[2] != 0 => Some(Trigger::Key { mods: b[1] & 0x0F, key: b[2] }),
            2 if b[1].count_ones() == 1 => Some(Trigger::Button(b[1])),
            3 if b[1] != 0 || b[2] != 0 => Some(Trigger::Consumer(u16::from_le_bytes([b[1], b[2]]))),
            _ => None,
        }
    }
}

/// What the firmware has to do after feeding a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// The trigger was pressed: pick the next host and call `switch_to`.
    Switch,
    /// A trigger was recorded (and is now active): persist it.
    Recorded(Trigger),
}

/// Fold right-hand modifiers onto the left-hand bits.
fn fold_mods(mods: u8) -> u8 {
    (mods | (mods >> 4)) & 0x0F
}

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
    trigger: Option<Trigger>,
    recording: bool,
    trigger_down: bool,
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
        };
        Self {
            devices: [DEVICE; D],
            active: 0,
            trigger: None,
            recording: false,
            trigger_down: false,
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

    pub fn trigger(&self) -> Option<Trigger> {
        self.trigger
    }

    pub fn set_trigger(&mut self, trigger: Option<Trigger>) {
        self.trigger = trigger;
        self.trigger_down = false;
    }

    pub fn is_recording(&self) -> bool {
        self.recording
    }

    /// The next key, mouse button (other than left/right) or consumer key
    /// pressed becomes the trigger instead of being sent to a host.
    pub fn start_recording(&mut self, sink: &mut impl Sink) {
        self.release_all(sink);
        self.recording = true;
    }

    pub fn cancel_recording(&mut self) {
        self.recording = false;
    }

    /// Feed one input report from upstream device `device`.
    pub fn on_report(&mut self, device: usize, layout: &Layout, report_id: u8, data: &[u8], sink: &mut impl Sink) -> Action {
        let Some(dev) = self.devices.get_mut(device) else {
            return Action::None;
        };
        let motion = decode(dev, layout, report_id, data);
        self.update(motion, sink)
    }

    /// Forget everything device `device` holds down (it disconnected).
    pub fn clear_device(&mut self, device: usize, sink: &mut impl Sink) {
        if let Some(dev) = self.devices.get_mut(device) {
            *dev = Device::default();
            self.update(MouseReport::default(), sink);
        }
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

    fn merged(&self) -> Merged {
        let mut m = Merged::default();
        for dev in &self.devices {
            for slot in dev.keys.iter().filter(|s| s.used) {
                m.keyboard.modifiers |= slot.modifiers;
                for key in slot.keys {
                    add_key(&mut m.keyboard.keys, key);
                }
            }
            for slot in dev.consumer.iter().filter(|s| s.used) {
                for usage in slot.usages {
                    add_usage(&mut m.consumer.usages, usage);
                }
            }
            m.buttons |= dev.buttons;
        }
        m
    }

    fn update(&mut self, motion: MouseReport, sink: &mut impl Sink) -> Action {
        let mut m = self.merged();

        if self.recording {
            let recorded = if let Some(key) = m.keyboard.keys.iter().copied().find(|k| *k != 0) {
                Some(Trigger::Key { mods: fold_mods(m.keyboard.modifiers), key })
            } else if m.buttons & !0x03 != 0 {
                // Never the left or right button: that would make the mouse unusable.
                let extra = m.buttons & !0x03;
                Some(Trigger::Button(1 << extra.trailing_zeros()))
            } else if m.consumer.usages[0] != 0 {
                Some(Trigger::Consumer(m.consumer.usages[0]))
            } else {
                None
            };
            let Some(trigger) = recorded else {
                return Action::None;
            };
            self.recording = false;
            self.trigger = Some(trigger);
            // The press that was just recorded must not fire the trigger.
            self.trigger_down = true;
            self.mute_keyboard = true;
            self.mute_consumer = true;
            self.mute_buttons = true;
            return Action::Recorded(trigger);
        }

        // Detect the trigger and hide it from the hosts.
        let mut action = Action::None;
        let down = match self.trigger {
            Some(Trigger::Key { mods, key }) => {
                let hit = fold_mods(m.keyboard.modifiers) == mods && m.keyboard.keys.contains(&key);
                if hit {
                    for k in m.keyboard.keys.iter_mut().filter(|k| **k == key) {
                        *k = 0;
                    }
                }
                hit
            }
            Some(Trigger::Button(mask)) => {
                let hit = m.buttons & mask != 0;
                m.buttons &= !mask;
                hit
            }
            Some(Trigger::Consumer(usage)) => {
                let hit = m.consumer.usages.contains(&usage);
                for u in m.consumer.usages.iter_mut().filter(|u| **u == usage) {
                    *u = 0;
                }
                hit
            }
            None => false,
        };
        if down && !self.trigger_down {
            action = Action::Switch;
        }
        self.trigger_down = down;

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
    use crate::descriptor::parse;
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
        assert_eq!(r.on_report(0, &layout, 1, &key_report(0, &[A]), &mut log), Action::None);
        r.on_report(1, &layout, 2, &mouse_report(1, 5, -3), &mut log);
        // An identical keyboard report produces nothing new.
        r.on_report(0, &layout, 1, &key_report(0, &[A]), &mut log);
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
        r.on_report(0, &layout, 1, &key_report(CTRL, &[A]), &mut log);
        r.on_report(1, &layout, 1, &key_report(0, &[B]), &mut log);
        r.clear_device(0, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(CTRL, &[A])), (0, kbd(CTRL, &[A, B])), (0, kbd(0, &[B]))]);
    }

    #[test]
    fn trigger_switches_without_leaking_keys() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.set_trigger(Some(Trigger::Key { mods: 0x01, key: F12 }));

        // Ctrl goes to host 0 as usual.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[]), &mut log), Action::None);
        // Ctrl+F12 (either ctrl) fires; F12 itself is never forwarded.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[F12]), &mut log), Action::Switch);
        r.switch_to(1, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(RIGHT_CTRL, &[])), (0, kbd(0, &[]))]);

        // Still holding: no repeat, and host 1 hears nothing yet.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[F12]), &mut log), Action::None);
        r.on_report(0, &layout, 1, &key_report(RIGHT_CTRL, &[]), &mut log);
        r.on_report(0, &layout, 1, &key_report(0, &[]), &mut log);
        assert!(log.take().is_empty());

        // Fresh input goes to host 1.
        r.on_report(0, &layout, 1, &key_report(0, &[A]), &mut log);
        assert_eq!(log.take(), vec![(1, kbd(0, &[A]))]);

        // F12 alone is an ordinary key.
        r.on_report(0, &layout, 1, &key_report(0, &[]), &mut log);
        assert_eq!(r.on_report(0, &layout, 1, &key_report(0, &[F12]), &mut log), Action::None);
        assert_eq!(log.take(), vec![(1, kbd(0, &[])), (1, kbd(0, &[F12]))]);
    }

    #[test]
    fn switching_with_nothing_held_does_not_swallow_the_next_key() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.switch_to(1, &mut log); // hardware button
        r.on_report(0, &layout, 1, &key_report(0, &[A]), &mut log);
        assert_eq!(log.take(), vec![(1, kbd(0, &[A]))]);
    }

    #[test]
    fn mouse_button_trigger_is_hidden_but_motion_passes() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.set_trigger(Some(Trigger::Button(0x10)));
        assert_eq!(r.on_report(0, &layout, 2, &mouse_report(0x11, 2, 0), &mut log), Action::Switch);
        assert_eq!(log.take(), vec![(0, Out::Mouse(MouseReport { buttons: 1, x: 2, y: 0, wheel: 0, pan: 0 }))]);
        r.switch_to(1, &mut log);
        // Left button is still down: host 0 gets a release, host 1 only motion.
        r.on_report(0, &layout, 2, &mouse_report(0x01, 1, 1), &mut log);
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
        r.start_recording(&mut log);
        // Modifiers alone do not complete a recording, and nothing is forwarded.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(CTRL, &[]), &mut log), Action::None);
        let want = Trigger::Key { mods: 0x01, key: F12 };
        assert_eq!(r.on_report(0, &layout, 1, &key_report(CTRL, &[F12]), &mut log), Action::Recorded(want));
        assert_eq!(r.trigger(), Some(want));
        r.on_report(0, &layout, 1, &key_report(0, &[]), &mut log);
        assert!(log.take().is_empty());
        // The second press is a real trigger.
        assert_eq!(r.on_report(0, &layout, 1, &key_report(CTRL, &[F12]), &mut log), Action::Switch);
    }

    #[test]
    fn recording_refuses_left_and_right_buttons() {
        let layout = parse(&BLE_REPORT_MAP);
        let mut r: Router<1> = Router::new();
        let mut log = Log::default();
        r.start_recording(&mut log);
        assert_eq!(r.on_report(0, &layout, 2, &mouse_report(0x03, 0, 0), &mut log), Action::None);
        assert_eq!(r.on_report(0, &layout, 2, &mouse_report(0x08, 0, 0), &mut log), Action::Recorded(Trigger::Button(0x08)));
    }

    #[test]
    fn trigger_round_trips_through_storage() {
        for t in [Trigger::Key { mods: 5, key: 0x45 }, Trigger::Button(0x10), Trigger::Consumer(0x223)] {
            assert_eq!(Trigger::from_bytes(t.to_bytes()), Some(t));
        }
        assert_eq!(Trigger::from_bytes([0xFF; 3]), None);
        assert_eq!(Trigger::from_bytes([0; 3]), None);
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
        r.on_report(0, &layout, 7, &report, &mut log);
        assert_eq!(log.take(), vec![(0, kbd(0x02, &[A, B]))]);
    }
}
