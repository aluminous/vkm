//! The canonical reports vkm presents to hosts, and their HID descriptors.
//!
//! Whatever the upstream keyboards and mice send is translated into these
//! three fixed reports, so the host-facing descriptors never change — that
//! is what lets a switch happen without the host seeing a reconnect.

/// Report ID of the keyboard report in the BLE report map.
pub const RID_KEYBOARD: u8 = 1;
/// Report ID of the mouse report (USB pointer interface and BLE).
pub const RID_MOUSE: u8 = 2;
/// Report ID of the consumer-control report (USB pointer interface and BLE).
pub const RID_CONSUMER: u8 = 3;
/// Report ID of a HID++ long message.
pub const RID_HIDPP_LONG: u8 = 0x11;

/// Payload length of a HID++ long message, without the report ID.
pub const HIDPP_LONG_LEN: usize = 19;

/// Boot-protocol compatible keyboard report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyboardReport {
    /// Bit 0 = left ctrl … bit 7 = right GUI.
    pub modifiers: u8,
    /// Up to six pressed key usages (keyboard page), zero-filled.
    pub keys: [u8; 6],
}

impl KeyboardReport {
    pub const LEN: usize = 8;

    pub fn to_bytes(&self) -> [u8; 8] {
        let k = &self.keys;
        [self.modifiers, 0, k[0], k[1], k[2], k[3], k[4], k[5]]
    }

    pub fn is_neutral(&self) -> bool {
        self.modifiers == 0 && self.keys == [0; 6]
    }
}

/// Relative mouse report: 8 buttons, 16-bit X/Y, wheel and horizontal pan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseReport {
    pub buttons: u8,
    pub x: i16,
    pub y: i16,
    pub wheel: i8,
    pub pan: i8,
}

impl MouseReport {
    pub const LEN: usize = 7;

    pub fn to_bytes(&self) -> [u8; 7] {
        let x = self.x.to_le_bytes();
        let y = self.y.to_le_bytes();
        [self.buttons, x[0], x[1], y[0], y[1], self.wheel as u8, self.pan as u8]
    }
}

/// Consumer-control report: up to two simultaneously pressed usages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConsumerReport {
    pub usages: [u16; 2],
}

impl ConsumerReport {
    pub const LEN: usize = 4;

    pub fn to_bytes(&self) -> [u8; 4] {
        let a = self.usages[0].to_le_bytes();
        let b = self.usages[1].to_le_bytes();
        [a[0], a[1], b[0], b[1]]
    }

    pub fn is_neutral(&self) -> bool {
        self.usages == [0; 2]
    }
}

/// A report on its way to a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    Keyboard(KeyboardReport),
    Mouse(MouseReport),
    Consumer(ConsumerReport),
}

const KEYBOARD_HEAD: [u8; 6] = [
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
];

const KEYBOARD_BODY: [u8; 59] = [
    0x05, 0x07, //   Usage Page (Keyboard)
    0x19, 0xE0, //   Usage Minimum (Left Control)
    0x29, 0xE7, //   Usage Maximum (Right GUI)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x08, //   Report Count (8)
    0x81, 0x02, //   Input (Data, Variable, Absolute)   modifiers
    0x95, 0x01, //   Report Count (1)
    0x75, 0x08, //   Report Size (8)
    0x81, 0x01, //   Input (Constant)                   reserved
    0x95, 0x05, //   Report Count (5)
    0x75, 0x01, //   Report Size (1)
    0x05, 0x08, //   Usage Page (LEDs)
    0x19, 0x01, //   Usage Minimum (Num Lock)
    0x29, 0x05, //   Usage Maximum (Kana)
    0x91, 0x02, //   Output (Data, Variable, Absolute)  LEDs
    0x95, 0x01, //   Report Count (1)
    0x75, 0x03, //   Report Size (3)
    0x91, 0x01, //   Output (Constant)                  padding
    0x95, 0x06, //   Report Count (6)
    0x75, 0x08, //   Report Size (8)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x00, // Logical Maximum (255)
    0x05, 0x07, //   Usage Page (Keyboard)
    0x19, 0x00, //   Usage Minimum (0)
    0x2A, 0xFF, 0x00, // Usage Maximum (255)
    0x81, 0x00, //   Input (Data, Array)                keys
    0xC0, // End Collection
];

const MOUSE: [u8; 75] = [
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x85, RID_MOUSE, // Report ID
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Buttons)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x08, //     Usage Maximum (8)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x08, //     Report Count (8)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x16, 0x01, 0x80, // Logical Minimum (-32767)
    0x26, 0xFF, 0x7F, // Logical Maximum (32767)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0x05, 0x0C, //     Usage Page (Consumer)
    0x0A, 0x38, 0x02, // Usage (AC Pan)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0xC0, //   End Collection
    0xC0, // End Collection
];

const CONSUMER: [u8; 25] = [
    0x05, 0x0C, // Usage Page (Consumer)
    0x09, 0x01, // Usage (Consumer Control)
    0xA1, 0x01, // Collection (Application)
    0x85, RID_CONSUMER, // Report ID
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x03, // Logical Maximum (0x3FF)
    0x19, 0x00, //   Usage Minimum (0)
    0x2A, 0xFF, 0x03, // Usage Maximum (0x3FF)
    0x75, 0x10, //   Report Size (16)
    0x95, 0x02, //   Report Count (2)
    0x81, 0x00, //   Input (Data, Array)
    0xC0, // End Collection
];

/// HID++ long-message collection, exactly as Logitech's own Bluetooth LE
/// devices declare it (usage page 0xFF43, usage 0x0202).
const HIDPP: [u8; 28] = [
    0x06, 0x43, 0xFF, // Usage Page (Vendor 0xFF43)
    0x0A, 0x02, 0x02, // Usage (0x0202)
    0xA1, 0x01, // Collection (Application)
    0x85, RID_HIDPP_LONG, // Report ID (0x11)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x13, //   Report Count (19)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x00, // Logical Maximum (255)
    0x09, 0x02, //   Usage (2)
    0x81, 0x00, //   Input (Data, Array)
    0x09, 0x02, //   Usage (2)
    0x91, 0x00, //   Output (Data, Array)
    0xC0, // End Collection
];

const fn concat<const N: usize>(parts: &[&[u8]]) -> [u8; N] {
    let mut out = [0u8; N];
    let mut n = 0;
    let mut p = 0;
    while p < parts.len() {
        let part = parts[p];
        let mut i = 0;
        while i < part.len() {
            out[n] = part[i];
            n += 1;
            i += 1;
        }
        p += 1;
    }
    assert!(n == N);
    out
}

pub const USB_KEYBOARD_DESC_LEN: usize = KEYBOARD_HEAD.len() + KEYBOARD_BODY.len();
/// USB interface 0: boot keyboard, no report IDs.
pub const USB_KEYBOARD_DESC: [u8; USB_KEYBOARD_DESC_LEN] = concat(&[&KEYBOARD_HEAD, &KEYBOARD_BODY]);

pub const USB_POINTER_DESC_LEN: usize = MOUSE.len() + CONSUMER.len();
/// USB interface 1: mouse (ID 2) and consumer control (ID 3).
pub const USB_POINTER_DESC: [u8; USB_POINTER_DESC_LEN] = concat(&[&MOUSE, &CONSUMER]);

/// USB interface 2: HID++ long messages (ID 0x11).
pub const USB_HIDPP_DESC: [u8; 28] = HIDPP;

pub const BLE_REPORT_MAP_LEN: usize = KEYBOARD_HEAD.len() + 2 + KEYBOARD_BODY.len() + MOUSE.len() + CONSUMER.len() + HIDPP.len();
/// BLE HID service report map: keyboard (ID 1), mouse, consumer, HID++.
pub const BLE_REPORT_MAP: [u8; BLE_REPORT_MAP_LEN] = concat(&[
    &KEYBOARD_HEAD,
    &[0x85, RID_KEYBOARD],
    &KEYBOARD_BODY,
    &MOUSE,
    &CONSUMER,
    &HIDPP,
]);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::{parse, Kind};

    #[test]
    fn own_descriptors_parse_to_the_canonical_layout() {
        let l = parse(&BLE_REPORT_MAP);
        assert!(l.has_keyboard && l.has_mouse && l.has_consumer && l.hidpp_long);
        assert_eq!(l.led_report, Some(RID_KEYBOARD));
        let key_array = l
            .extracts
            .iter()
            .find(|e| matches!(e.kind, Kind::KeyArray { .. }))
            .unwrap();
        assert_eq!((key_array.report_id, key_array.bit_offset, key_array.count), (1, 16, 6));
        // Mouse report is 7 bytes: the pan axis is the last byte.
        let pan = l
            .extracts
            .iter()
            .find(|e| matches!(e.kind, Kind::Axis(crate::descriptor::Axis::Pan)))
            .unwrap();
        assert_eq!((pan.report_id, pan.bit_offset, pan.size), (2, 48, 8));
    }

    #[test]
    fn report_encodings() {
        let m = MouseReport { buttons: 5, x: -2, y: 300, wheel: -1, pan: 1 };
        assert_eq!(m.to_bytes(), [5, 0xFE, 0xFF, 0x2C, 0x01, 0xFF, 1]);
        let k = KeyboardReport { modifiers: 2, keys: [4, 5, 0, 0, 0, 0] };
        assert_eq!(k.to_bytes(), [2, 0, 4, 5, 0, 0, 0, 0]);
        assert_eq!(ConsumerReport { usages: [0xE9, 0x223] }.to_bytes(), [0xE9, 0, 0x23, 0x02]);
    }
}
