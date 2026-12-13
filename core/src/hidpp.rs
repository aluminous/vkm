//! Bookkeeping for relaying Logitech HID++ messages between hosts and
//! upstream devices.
//!
//! A HID++ message starts with a device index. A Logitech device that is
//! connected directly over Bluetooth LE answers to index 0xFF. vkm sits in
//! between like a receiver does, so a host can address either
//!
//! * index 0xFF — the default HID++ device (the lowest-numbered connected
//!   one), which is what software expecting a directly connected device
//!   uses, or
//! * index 1..=N — the device in input slot N, like a receiver's pairing
//!   slots.
//!
//! Messages are always sent upstream with index 0xFF, and answers come back
//! to whichever host last talked to that device, carrying the index it used.

use crate::report::HIDPP_LONG_LEN;

/// A HID++ long message without the report ID: `[index, feature, function|sw, params…]`.
pub type Message = [u8; HIDPP_LONG_LEN];

/// Index a directly connected device answers to.
pub const DIRECT_INDEX: u8 = 0xFF;

/// Software ID the console uses in its own requests (low nibble of byte 2).
pub const CONSOLE_SW_ID: u8 = 0x0E;

/// Who sent a request, and therefore who gets the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A host, by target index.
    Host(u8),
    /// The console's `hidpp` commands.
    Console,
}

#[derive(Clone, Copy)]
struct Route {
    origin: Origin,
    index: u8,
}

pub struct HidppRelay<const D: usize> {
    /// Which slots hold a connected HID++ capable device.
    capable: [bool; D],
    routes: [Option<Route>; D],
}

impl<const D: usize> HidppRelay<D> {
    pub const fn new() -> Self {
        Self {
            capable: [false; D],
            routes: [None; D],
        }
    }

    /// Record that the device in `slot` connected (with or without HID++)
    /// or disconnected.
    pub fn set_capable(&mut self, slot: usize, capable: bool) {
        if let Some(c) = self.capable.get_mut(slot) {
            *c = capable;
            self.routes[slot] = None;
        }
    }

    pub fn is_capable(&self, slot: usize) -> bool {
        self.capable.get(slot).copied().unwrap_or(false)
    }

    fn default_slot(&self) -> Option<usize> {
        self.capable.iter().position(|c| *c)
    }

    /// Route a message from a host (or the console) to a device. Returns
    /// the slot to send to and the message as the device expects it.
    pub fn to_device(&mut self, origin: Origin, mut msg: Message) -> Option<(usize, Message)> {
        let index = msg[0];
        let slot = match index {
            DIRECT_INDEX => self.default_slot()?,
            n if n >= 1 && (n as usize) <= D => n as usize - 1,
            _ => return None,
        };
        if !self.capable[slot] {
            return None;
        }
        self.routes[slot] = Some(Route { origin, index });
        msg[0] = DIRECT_INDEX;
        Some((slot, msg))
    }

    /// Route a message from the device in `slot` back to a host. `active`
    /// is the host that currently receives input; it gets messages from
    /// devices nobody has talked to yet.
    pub fn to_host(&self, slot: usize, active: u8, mut msg: Message) -> (Origin, Message) {
        let route = self.routes.get(slot).copied().flatten().unwrap_or(Route {
            origin: Origin::Host(active),
            index: if self.default_slot() == Some(slot) { DIRECT_INDEX } else { slot as u8 + 1 },
        });
        // Notifications the console did not ask for belong to the host.
        let sw_id = msg[2] & 0x0F;
        let origin = match route.origin {
            Origin::Console if sw_id != CONSOLE_SW_ID && msg[1] != 0x8F && msg[1] != 0xFF => Origin::Host(active),
            o => o,
        };
        msg[0] = route.index;
        (origin, msg)
    }
}

impl<const D: usize> Default for HidppRelay<D> {
    fn default() -> Self {
        Self::new()
    }
}

/// HID++ 2.0 root feature ping (`IRoot::getProtocolVersion`). The device
/// echoes `token` in the third parameter byte together with its protocol
/// version in the first two.
pub fn ping(token: u8) -> Message {
    let mut m = [0u8; HIDPP_LONG_LEN];
    m[0] = DIRECT_INDEX;
    m[1] = 0x00; // feature index 0: IRoot
    m[2] = 0x10 | CONSOLE_SW_ID; // function 1, our software ID
    m[5] = token;
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(index: u8) -> Message {
        let mut m = [0u8; HIDPP_LONG_LEN];
        m[0] = index;
        m[2] = 0x01;
        m
    }

    #[test]
    fn direct_index_goes_to_the_first_capable_device_and_back() {
        let mut r: HidppRelay<3> = HidppRelay::new();
        assert_eq!(r.to_device(Origin::Host(0), msg(0xFF)), None);
        r.set_capable(1, true);
        r.set_capable(2, true);
        let (slot, out) = r.to_device(Origin::Host(1), msg(0xFF)).unwrap();
        assert_eq!((slot, out[0]), (1, 0xFF));
        let (origin, back) = r.to_host(1, 0, msg(0xFF));
        assert_eq!((origin, back[0]), (Origin::Host(1), 0xFF));
    }

    #[test]
    fn slot_index_is_restored_on_the_way_back() {
        let mut r: HidppRelay<3> = HidppRelay::new();
        r.set_capable(0, true);
        r.set_capable(2, true);
        let (slot, out) = r.to_device(Origin::Host(0), msg(3)).unwrap();
        assert_eq!((slot, out[0]), (2, 0xFF));
        assert_eq!(r.to_host(2, 1, msg(0xFF)).1[0], 3);
        // Nobody has talked to slot 0: it is the default device, sent to the active host.
        let (origin, back) = r.to_host(0, 1, msg(0xFF));
        assert_eq!((origin, back[0]), (Origin::Host(1), 0xFF));
        assert_eq!(r.to_device(Origin::Host(0), msg(2)), None); // empty slot
        assert_eq!(r.to_device(Origin::Host(0), msg(9)), None); // out of range
    }

    #[test]
    fn console_only_gets_its_own_answers() {
        let mut r: HidppRelay<1> = HidppRelay::new();
        r.set_capable(0, true);
        let (_, sent) = r.to_device(Origin::Console, ping(0x5A)).unwrap();
        // The answer carries our software ID.
        assert_eq!(r.to_host(0, 0, sent).0, Origin::Console);
        // An unsolicited notification (software ID 0) goes to the host.
        let mut notification = msg(0xFF);
        notification[2] = 0x00;
        assert_eq!(r.to_host(0, 0, notification).0, Origin::Host(0));
        // Errors (0x8F / 0xFF) answer the console's request.
        let mut error = msg(0xFF);
        error[1] = 0xFF;
        error[2] = 0x00;
        assert_eq!(r.to_host(0, 0, error).0, Origin::Console);
    }
}
