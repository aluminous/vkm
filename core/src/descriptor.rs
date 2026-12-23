//! A small HID report descriptor parser.
//!
//! It does not build a general model of the descriptor. It walks the items
//! once and keeps only what vkm needs to translate an upstream device's
//! input reports into the canonical keyboard / mouse / consumer reports:
//! a flat list of [`Extract`]s saying "these bits of report N are the
//! modifier keys", "this field is the X axis", and so on.

use heapless::Vec;

/// Upper bound on the number of fields kept per device.
pub const MAX_EXTRACTS: usize = 48;

const PAGE_GENERIC_DESKTOP: u16 = 0x01;
const PAGE_KEYBOARD: u16 = 0x07;
const PAGE_LED: u16 = 0x08;
const PAGE_BUTTON: u16 = 0x09;
const PAGE_CONSUMER: u16 = 0x0C;
/// Vendor pages Logitech uses for HID++ collections.
const PAGE_HIDPP_BLE: u16 = 0xFF43;
const PAGE_HIDPP_USB: u16 = 0xFF00;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    X,
    Y,
    Wheel,
    Pan,
}

/// What a field of an input report means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `count` one-bit flags for keyboard usages `usage_min..`, all within
    /// the modifier range 0xE0..=0xE7.
    Modifiers { usage_min: u8 },
    /// `count` one-bit flags for keyboard usages `usage_min..` (NKRO bitmap).
    KeyBitmap { usage_min: u8 },
    /// `count` elements of `size` bits; element value + `base` is a keyboard usage.
    KeyArray { base: i16 },
    /// `count` one-bit flags; the first is button number `first` (1-based).
    Buttons { first: u8 },
    /// One signed value of `size` bits.
    Axis(Axis),
    /// `count` elements of `size` bits; element value + `base` is a consumer usage.
    ConsumerArray { base: i16 },
    /// A single bit that is set while consumer usage `usage` is pressed.
    ConsumerBit { usage: u16 },
}

/// A field (or run of identical fields) inside an input report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extract {
    /// Report ID, 0 when the descriptor does not use report IDs.
    pub report_id: u8,
    /// Bit offset inside the report payload (the report ID byte excluded).
    pub bit_offset: u16,
    /// Size in bits of one element.
    pub size: u8,
    /// Number of elements.
    pub count: u8,
    pub kind: Kind,
}

/// The parts of a device's report descriptor that vkm cares about.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub extracts: Vec<Extract, MAX_EXTRACTS>,
    /// More fields were found than fit in `extracts`, or one field listed
    /// more usages than are kept.
    pub truncated: bool,
    pub has_keyboard: bool,
    pub has_mouse: bool,
    pub has_consumer: bool,
    /// Has a HID++ long (0x11) input report.
    pub hidpp_long: bool,
    /// Report ID of the output report carrying the keyboard LEDs.
    pub led_report: Option<u8>,
}

#[derive(Clone, Copy, Default)]
struct Global {
    usage_page: u16,
    logical_min: i32,
    size: u32,
    count: u32,
    report_id: u8,
}

#[derive(Clone, Copy, Default)]
struct Offsets {
    report_id: u8,
    input: u32,
    output: u32,
}

#[derive(Default)]
struct Local {
    /// Usages as (page, usage); page 0 means "use the global page".
    usages: Vec<(u16, u16), 32>,
    /// More usages were listed than fit: the elements past the list are
    /// unknown, not repeats of the last one.
    dropped: bool,
    min: Option<(u16, u16)>,
    max: Option<(u16, u16)>,
}

impl Local {
    /// The usage of the `i`th element of a variable field.
    fn usage(&self, i: u32, global_page: u16) -> Option<(u16, u16)> {
        let fix = |(page, usage): (u16, u16)| (if page == 0 { global_page } else { page }, usage);
        if let Some(u) = self.usages.get(i as usize) {
            return Some(fix(*u));
        }
        if let (Some(min), Some(max)) = (self.min, self.max) {
            // A usage list followed by a range continues into the range.
            let i = i - self.usages.len() as u32;
            let usage = (min.1 as u32 + i).min(max.1 as u32) as u16;
            return Some(fix((min.0, usage)));
        }
        if self.dropped {
            return None;
        }
        // Fewer usages than elements: the last one repeats.
        self.usages.last().map(|u| fix(*u))
    }
}

/// Parse a HID report descriptor. Never fails: malformed or unknown parts
/// are skipped, and whatever was understood is returned.
pub fn parse(desc: &[u8]) -> Layout {
    let mut layout = Layout::default();
    let mut global = Global::default();
    let mut stack: Vec<Global, 4> = Vec::new();
    let mut local = Local::default();
    let mut offsets: Vec<Offsets, 24> = Vec::new();
    // Usage of the enclosing application collection, and nesting depth.
    let mut app: (u16, u16) = (0, 0);
    let mut depth = 0u32;

    let mut i = 0;
    while i < desc.len() {
        let prefix = desc[i];
        i += 1;
        if prefix == 0xFE {
            // Long item: size byte, tag byte, data.
            let Some(&len) = desc.get(i) else { break };
            i += 2 + len as usize;
            continue;
        }
        let len = match prefix & 3 {
            3 => 4,
            n => n as usize,
        };
        let Some(data) = desc.get(i..i + len) else { break };
        i += len;
        let unsigned = data.iter().rev().fold(0u32, |acc, b| (acc << 8) | *b as u32);
        let signed = match len {
            1 => unsigned as u8 as i8 as i32,
            2 => unsigned as u16 as i16 as i32,
            _ => unsigned as i32,
        };
        let tag = prefix >> 4;
        match (prefix >> 2) & 3 {
            // Main items
            0 => {
                match tag {
                    0x8 => {
                        let mut off = offsets_for(&mut offsets, global.report_id);
                        let start = off.as_ref().map(|o| o.input).unwrap_or(0);
                        if unsigned & 1 == 0 {
                            input_item(&mut layout, &global, &local, app, unsigned & 2 != 0, start);
                        }
                        if let Some(o) = off.as_mut() {
                            o.input = o.input.saturating_add(global.size.saturating_mul(global.count));
                        }
                    }
                    0x9 => {
                        let page = local.usage(0, global.usage_page).map(|u| u.0).unwrap_or(global.usage_page);
                        if unsigned & 1 == 0 && page == PAGE_LED && layout.led_report.is_none() {
                            layout.led_report = Some(global.report_id);
                        }
                        if let Some(o) = offsets_for(&mut offsets, global.report_id) {
                            o.output = o.output.saturating_add(global.size.saturating_mul(global.count));
                        }
                    }
                    0xA => {
                        if depth == 0 && unsigned == 1 {
                            app = local.usage(0, global.usage_page).unwrap_or((0, 0));
                        }
                        depth += 1;
                    }
                    0xC => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            app = (0, 0);
                        }
                    }
                    _ => {}
                }
                local = Local::default();
            }
            // Global items
            1 => match tag {
                0x0 => global.usage_page = unsigned as u16,
                0x1 => global.logical_min = signed,
                0x7 => global.size = unsigned,
                0x8 => global.report_id = unsigned as u8,
                0x9 => global.count = unsigned,
                0xA => {
                    let _ = stack.push(global);
                }
                0xB => {
                    if let Some(g) = stack.pop() {
                        global = g;
                    }
                }
                _ => {}
            },
            // Local items
            2 => {
                let usage = if len == 4 {
                    ((unsigned >> 16) as u16, unsigned as u16)
                } else {
                    (0, unsigned as u16)
                };
                match tag {
                    0x0 => {
                        if local.usages.push(usage).is_err() {
                            local.dropped = true;
                            layout.truncated = true;
                        }
                    }
                    0x1 => local.min = Some(usage),
                    0x2 => local.max = Some(usage),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    layout
}

fn offsets_for(offsets: &mut Vec<Offsets, 24>, report_id: u8) -> Option<&mut Offsets> {
    if let Some(i) = offsets.iter().position(|o| o.report_id == report_id) {
        return offsets.get_mut(i);
    }
    offsets
        .push(Offsets {
            report_id,
            ..Default::default()
        })
        .ok()?;
    offsets.last_mut()
}

fn input_item(layout: &mut Layout, global: &Global, local: &Local, app: (u16, u16), variable: bool, start: u32) {
    let size = global.size;
    let count = global.count;
    if size == 0 || count == 0 || size > 32 || count > 255 || start.saturating_add(size * count) > u16::MAX as u32 {
        return;
    }
    let in_pointer = app == (PAGE_GENERIC_DESKTOP, 0x02) || app == (PAGE_GENERIC_DESKTOP, 0x01);

    if !variable {
        // Array: every element holds the index of a pressed usage.
        let Some(first) = local.min.or_else(|| local.usages.first().copied()) else {
            return;
        };
        let page = if first.0 == 0 { global.usage_page } else { first.0 };
        if page == PAGE_HIDPP_BLE || page == PAGE_HIDPP_USB {
            match global.report_id {
                0x11 => layout.hidpp_long = true,
                _ => {}
            }
            return;
        }
        // Only usage ranges can be mapped back to usages without the list.
        let Some(min) = local.min else { return };
        let base = (min.1 as i32 - global.logical_min).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let kind = match page {
            PAGE_KEYBOARD => Kind::KeyArray { base },
            PAGE_CONSUMER => Kind::ConsumerArray { base },
            _ => return,
        };
        push(layout, global.report_id, start, size, count, kind);
        return;
    }

    for n in 0..count {
        let Some((page, usage)) = local.usage(n, global.usage_page) else {
            return;
        };
        let offset = start + n * size;
        let kind = match page {
            PAGE_KEYBOARD if size == 1 && usage <= 0xFF => {
                if (0xE0..=0xE7).contains(&usage) {
                    Kind::Modifiers { usage_min: usage as u8 }
                } else {
                    Kind::KeyBitmap { usage_min: usage as u8 }
                }
            }
            PAGE_BUTTON if size == 1 && in_pointer && (1..=255).contains(&usage) => Kind::Buttons { first: usage as u8 },
            PAGE_GENERIC_DESKTOP if in_pointer => match usage {
                0x30 => Kind::Axis(Axis::X),
                0x31 => Kind::Axis(Axis::Y),
                0x38 => Kind::Axis(Axis::Wheel),
                _ => continue,
            },
            PAGE_CONSUMER if usage == 0x238 && size > 1 => Kind::Axis(Axis::Pan),
            PAGE_CONSUMER if size == 1 => Kind::ConsumerBit { usage },
            PAGE_HIDPP_BLE | PAGE_HIDPP_USB => {
                match global.report_id {
                    0x11 => layout.hidpp_long = true,
                    _ => {}
                }
                return;
            }
            _ => continue,
        };
        // Extend the previous run when this bit simply continues it.
        if let Some(prev) = layout.extracts.last_mut() {
            let contiguous = prev.report_id == global.report_id
                && prev.size == 1
                && prev.count < 255
                && prev.bit_offset as u32 + prev.count as u32 == offset;
            let next = match (prev.kind, kind) {
                (Kind::Modifiers { usage_min: a }, Kind::Modifiers { usage_min: b })
                | (Kind::KeyBitmap { usage_min: a }, Kind::KeyBitmap { usage_min: b })
                | (Kind::Buttons { first: a }, Kind::Buttons { first: b }) => a as u32 + prev.count as u32 == b as u32,
                _ => false,
            };
            if contiguous && next {
                prev.count += 1;
                continue;
            }
        }
        push(layout, global.report_id, offset, size, 1, kind);
    }
}

fn push(layout: &mut Layout, report_id: u8, offset: u32, size: u32, count: u32, kind: Kind) {
    match kind {
        Kind::Modifiers { .. } | Kind::KeyBitmap { .. } | Kind::KeyArray { .. } => layout.has_keyboard = true,
        Kind::Buttons { .. } | Kind::Axis(_) => layout.has_mouse = true,
        Kind::ConsumerArray { .. } | Kind::ConsumerBit { .. } => layout.has_consumer = true,
    }
    let extract = Extract {
        report_id,
        bit_offset: offset as u16,
        size: size as u8,
        count: count as u8,
        kind,
    };
    if layout.extracts.push(extract).is_err() {
        layout.truncated = true;
    }
}

/// Read `size` bits (at most 32) at `bit_offset` from a little-endian report.
/// Bits beyond the end of `data` read as zero.
pub fn bits(data: &[u8], bit_offset: u32, size: u32) -> u32 {
    let mut value = 0u64;
    let first = (bit_offset / 8) as usize;
    for n in 0..5 {
        if let Some(b) = data.get(first + n) {
            value |= (*b as u64) << (8 * n);
        }
    }
    let value = value >> (bit_offset % 8);
    if size >= 32 {
        value as u32
    } else {
        (value as u32) & ((1u32 << size) - 1)
    }
}

/// Like [`bits`], sign-extended.
pub fn signed_bits(data: &[u8], bit_offset: u32, size: u32) -> i32 {
    let raw = bits(data, bit_offset, size);
    if size == 0 || size >= 32 {
        raw as i32
    } else {
        let shift = 32 - size;
        ((raw << shift) as i32) >> shift
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A typical BLE mouse: report ID 2, 16 buttons, 12-bit X/Y packed into
    /// three bytes, 8-bit wheel and pan. (The layout Logitech mice use.)
    const MOUSE_12BIT: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x02, 0x09, 0x01, 0xA1, 0x00, //
        0x95, 0x10, 0x75, 0x01, 0x15, 0x00, 0x25, 0x01, 0x05, 0x09, 0x19, 0x01, 0x29, 0x10, 0x81, 0x02, //
        0x95, 0x02, 0x75, 0x0C, 0x16, 0x01, 0xF8, 0x26, 0xFF, 0x07, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x81, 0x06, //
        0x95, 0x01, 0x75, 0x08, 0x15, 0x81, 0x25, 0x7F, 0x09, 0x38, 0x81, 0x06, //
        0x95, 0x01, 0x05, 0x0C, 0x0A, 0x38, 0x02, 0x81, 0x06, //
        0xC0, 0xC0,
    ];

    /// NKRO keyboard: modifiers, then a bitmap of usages 4..=0x73, plus a
    /// consumer array with report ID 3 and a HID++ collection.
    const NKRO: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x01, //
        0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, //
        0x19, 0x04, 0x29, 0x73, 0x95, 0x70, 0x81, 0x02, //
        0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x95, 0x05, 0x91, 0x02, 0x95, 0x03, 0x91, 0x01, //
        0xC0, //
        0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x03, //
        0x15, 0x01, 0x26, 0x8C, 0x02, 0x19, 0x01, 0x2A, 0x8C, 0x02, 0x75, 0x10, 0x95, 0x02, 0x81, 0x00, //
        0xC0, //
        0x06, 0x43, 0xFF, 0x0A, 0x02, 0x02, 0xA1, 0x01, 0x85, 0x11, 0x75, 0x08, 0x95, 0x13, 0x15, 0x00, 0x26, 0xFF, 0x00,
        0x09, 0x02, 0x81, 0x00, 0x09, 0x02, 0x91, 0x00, 0xC0,
    ];

    #[test]
    fn mouse_with_packed_axes() {
        let l = parse(MOUSE_12BIT);
        assert!(l.has_mouse && !l.has_keyboard && !l.truncated);
        let want = [
            (0, 1, 16, Kind::Buttons { first: 1 }),
            (16, 12, 1, Kind::Axis(Axis::X)),
            (28, 12, 1, Kind::Axis(Axis::Y)),
            (40, 8, 1, Kind::Axis(Axis::Wheel)),
            (48, 8, 1, Kind::Axis(Axis::Pan)),
        ];
        assert_eq!(l.extracts.len(), want.len());
        for (e, (offset, size, count, kind)) in l.extracts.iter().zip(want) {
            assert_eq!((e.report_id, e.bit_offset, e.size, e.count, e.kind), (2, offset, size, count, kind));
        }
    }

    #[test]
    fn usages_past_the_kept_list_are_not_repeats_of_the_last() {
        // Consumer page, 40 one-bit fields, each with a usage of its own.
        let mut desc = std::vec![0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x03, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 40];
        for usage in 0xB0..0xB0 + 40u8 {
            desc.extend([0x09, usage]);
        }
        desc.extend([0x81, 0x02, 0xC0]);
        let l = parse(&desc);
        assert!(l.truncated);
        let usages: std::vec::Vec<u16> = l
            .extracts
            .iter()
            .map(|e| match e.kind {
                Kind::ConsumerBit { usage } => usage,
                other => panic!("{other:?}"),
            })
            .collect();
        let mut distinct = usages.clone();
        distinct.dedup();
        assert_eq!(usages, distinct);
        assert_eq!(usages[0], 0xB0);
    }

    #[test]
    fn nkro_keyboard_with_consumer_and_hidpp() {
        let l = parse(NKRO);
        assert!(l.has_keyboard && l.has_consumer && l.hidpp_long && !l.has_mouse);
        assert_eq!(l.led_report, Some(1));
        assert_eq!(l.extracts.len(), 3);
        assert_eq!(l.extracts[0].kind, Kind::Modifiers { usage_min: 0xE0 });
        assert_eq!(l.extracts[0].count, 8);
        assert_eq!(l.extracts[1].kind, Kind::KeyBitmap { usage_min: 4 });
        assert_eq!((l.extracts[1].bit_offset, l.extracts[1].count), (8, 0x70));
        // Logical minimum 1 maps to usage minimum 1: value == usage.
        assert_eq!(l.extracts[2].kind, Kind::ConsumerArray { base: 0 });
        assert_eq!((l.extracts[2].report_id, l.extracts[2].size, l.extracts[2].count), (3, 16, 2));
    }

    #[test]
    fn buttons_outside_a_pointer_collection_are_ignored() {
        // A gamepad: buttons and X/Y under Generic Desktop / Game Pad.
        let gamepad = [
            0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x05, 0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
            0x95, 0x08, 0x81, 0x02, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02, 0xC0,
        ];
        let l = parse(&gamepad);
        assert!(l.extracts.is_empty() && !l.has_mouse);
    }

    #[test]
    fn garbage_does_not_panic() {
        for seed in 0..2000u32 {
            let mut x = seed.wrapping_mul(2654435761).wrapping_add(1);
            let mut buf = [0u8; 96];
            for b in buf.iter_mut() {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *b = x as u8;
            }
            let _ = parse(&buf[..(seed as usize % 97)]);
        }
        let _ = parse(&[0x95, 0xFF, 0x75, 0xFF, 0x81, 0x02, 0xFE]);
    }

    #[test]
    fn bit_extraction() {
        let data = [0xAB, 0xCD, 0xEF, 0x01];
        assert_eq!(bits(&data, 0, 8), 0xAB);
        assert_eq!(bits(&data, 4, 12), 0xCDA);
        assert_eq!(bits(&data, 28, 8), 0x00);
        assert_eq!(bits(&data, 0, 32), 0x01EFCDAB);
        assert_eq!(signed_bits(&[0xFF, 0x0F], 0, 12), -1);
        assert_eq!(signed_bits(&[0x00, 0x08], 0, 12), -2048);
        assert_eq!(signed_bits(&[0xFF, 0x07], 0, 12), 2047);
    }
}
