//! Sharing one dual-mode controller between two hosts.
//!
//! The ESP32-S31's controller speaks Bluetooth LE and BR/EDR through the
//! same HCI. vkm's Bluetooth LE host (TrouBLE) knows nothing of BR/EDR, and
//! the Classic host here knows nothing of LE, so each packet from the
//! controller has to be given to the right one. [`Router`] decides:
//!
//! * ACL data and events that name a connection go by the connection:
//!   those that began with a `Connection Complete` event are Classic.
//! * The answer to a command goes to the host that sent it. To know which
//!   that is, only one command is in flight at a time.
//! * `Number Of Completed Packets` can name connections of both hosts and
//!   is taken apart.
//! * Other events are Classic if only BR/EDR has them, and LE otherwise.
//!
//! The LE host resets the controller when it starts, and so decides when
//! the Classic host may start (and has to start again).

use crate::hci::{ev, op};

/// BR/EDR connections kept track of.
const HANDLES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Le,
    Classic,
}

/// Where an event goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    Le,
    Classic,
    /// `Number Of Completed Packets`: see [`Router::completed`].
    Split,
}

/// What to do with an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub to: To,
    /// The controller takes the next command.
    pub command_done: bool,
    /// The LE host has reset the controller: every BR/EDR connection and
    /// setting is gone.
    pub le_reset: bool,
    /// The LE host has set the controller up; the Classic host may now.
    pub le_ready: bool,
}

impl Verdict {
    const fn to(to: To) -> Self {
        Self { to, command_done: false, le_reset: false, le_ready: false }
    }
}

pub struct Router {
    classic: [Option<u16>; HANDLES],
    /// The command that has not been answered yet, and whose it is.
    in_flight: Option<(Side, u16)>,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

impl Router {
    pub const fn new() -> Self {
        Self { classic: [None; HANDLES], in_flight: None }
    }

    /// Whether the controller answers this command at all.
    pub fn is_answered(opcode: u16) -> bool {
        opcode != op::HOST_NUMBER_OF_COMPLETED_PACKETS
    }

    /// `side` is about to send a command. Only call this for commands
    /// that are answered, once the last one has been.
    pub fn command_sent(&mut self, side: Side, opcode: u16) {
        self.in_flight = Some((side, opcode));
    }

    /// The command in flight was never answered: stop waiting for it.
    pub fn command_lost(&mut self) {
        self.in_flight = None;
    }

    pub fn is_classic(&self, handle: u16) -> bool {
        self.classic.contains(&Some(handle & 0x0FFF))
    }

    /// Whose the ACL data packet with this header is.
    pub fn acl(&self, handle: u16) -> Side {
        if self.is_classic(handle) {
            Side::Classic
        } else {
            Side::Le
        }
    }

    fn by_handle(&self, params: &[u8], at: usize) -> To {
        match params.get(at..at + 2) {
            Some(h) if self.is_classic(u16::from_le_bytes([h[0], h[1]])) => To::Classic,
            _ => To::Le,
        }
    }

    /// Decides about the event with this code and these parameters.
    pub fn event(&mut self, code: u8, params: &[u8]) -> Verdict {
        match code {
            ev::COMMAND_COMPLETE | ev::COMMAND_STATUS => {
                // Complete: packets, opcode, return values. Status: status, packets, opcode.
                let at = if code == ev::COMMAND_COMPLETE { 0 } else { 1 };
                let Some(&[credits, o0, o1]) = params.get(at..at + 3).and_then(|p| p.first_chunk()) else {
                    return Verdict::to(To::Le);
                };
                let opcode = u16::from_le_bytes([o0, o1]);
                let mut verdict = Verdict::to(To::Le);
                match self.in_flight {
                    Some((side, sent)) if sent == opcode => {
                        self.in_flight = None;
                        verdict.to = if side == Side::Classic { To::Classic } else { To::Le };
                        verdict.command_done = credits > 0;
                        if side == Side::Le && opcode == op::RESET {
                            self.classic = [None; HANDLES];
                            verdict.le_reset = true;
                        }
                        // The last command of the LE host's set-up that every controller answers.
                        verdict.le_ready = side == Side::Le && opcode == op::HOST_BUFFER_SIZE;
                    }
                    // Opcode 0 only says how many commands the controller takes.
                    None if opcode == 0 => verdict.command_done = credits > 0,
                    _ => {}
                }
                verdict
            }
            ev::NUMBER_OF_COMPLETED_PACKETS => Verdict::to(To::Split),
            ev::CONNECTION_COMPLETE => {
                if let Some(&[0, h0, h1]) = params.first_chunk() {
                    let handle = u16::from_le_bytes([h0, h1]) & 0x0FFF;
                    if !self.is_classic(handle) {
                        if let Some(free) = self.classic.iter_mut().find(|h| h.is_none()) {
                            *free = Some(handle);
                        }
                    }
                }
                Verdict::to(To::Classic)
            }
            ev::DISCONNECTION_COMPLETE => {
                let to = self.by_handle(params, 1);
                if let (To::Classic, Some(&[0, h0, h1])) = (to, params.first_chunk()) {
                    let handle = u16::from_le_bytes([h0, h1]) & 0x0FFF;
                    self.classic.iter_mut().filter(|h| **h == Some(handle)).for_each(|h| *h = None);
                }
                Verdict::to(to)
            }
            // Status, then the connection. 0x0B/0x0C: remote features and version; 0x59: encryption change v2.
            ev::AUTHENTICATION_COMPLETE
            | ev::ENCRYPTION_CHANGE
            | ev::ENCRYPTION_KEY_REFRESH_COMPLETE
            | 0x0B
            | 0x0C
            | 0x59 => Verdict::to(self.by_handle(params, 1)),
            // Events that only BR/EDR has: inquiry, connection requests,
            // names, link keys, roles and modes, pairing.
            0x01 | 0x02 | 0x04 | 0x07 | 0x09 | 0x0A | 0x12 | 0x14 | 0x16 | 0x17 | 0x18 | 0x1B | 0x1C | 0x1D
            | 0x20 | 0x22 | 0x23 | 0x2C | 0x2E | 0x2F | 0x31..=0x3D => Verdict::to(To::Classic),
            _ => Verdict::to(To::Le),
        }
    }

    /// The part of a `Number Of Completed Packets` event that is about the
    /// connections of `side`: its parameters are written to `out`. Returns
    /// their length, or 0 if the event says nothing about that side.
    pub fn completed(&self, params: &[u8], side: Side, out: &mut [u8]) -> usize {
        let Some((_, entries)) = params.split_first() else { return 0 };
        let mut len = 1;
        let mut count = 0;
        for entry in entries.chunks_exact(4) {
            if self.acl(u16::from_le_bytes([entry[0], entry[1]])) != side || len + 4 > out.len() {
                continue;
            }
            out[len..len + 4].copy_from_slice(entry);
            len += 4;
            count += 1;
        }
        out[0] = count;
        if count == 0 {
            0
        } else {
            len
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(opcode: u16) -> [u8; 4] {
        let o = opcode.to_le_bytes();
        [1, o[0], o[1], 0]
    }

    #[test]
    fn answers_go_to_whoever_asked() {
        let mut r = Router::new();
        r.command_sent(Side::Classic, op::WRITE_SCAN_ENABLE);
        let v = r.event(ev::COMMAND_COMPLETE, &complete(op::WRITE_SCAN_ENABLE));
        assert_eq!((v.to, v.command_done), (To::Classic, true));

        r.command_sent(Side::Le, 0x2002);
        let v = r.event(ev::COMMAND_COMPLETE, &complete(0x2002));
        assert_eq!((v.to, v.command_done, v.le_ready), (To::Le, true, false));

        // A command status: status, packets, opcode.
        r.command_sent(Side::Classic, op::CREATE_CONNECTION);
        let v = r.event(ev::COMMAND_STATUS, &[0, 1, 0x05, 0x04]);
        assert_eq!((v.to, v.command_done), (To::Classic, true));

        // Nothing in flight: the LE host gets it and nothing is released.
        let v = r.event(ev::COMMAND_COMPLETE, &complete(0x2002));
        assert_eq!((v.to, v.command_done), (To::Le, false));
    }

    #[test]
    fn controller_can_hold_commands_back() {
        let mut r = Router::new();
        r.command_sent(Side::Classic, op::INQUIRY);
        // Status with no room for another command...
        let v = r.event(ev::COMMAND_STATUS, &[0, 0, 0x01, 0x04]);
        assert_eq!((v.to, v.command_done), (To::Classic, false));
        // ...then room, said with opcode 0.
        let v = r.event(ev::COMMAND_STATUS, &[0, 1, 0, 0]);
        assert_eq!((v.to, v.command_done), (To::Le, true));
    }

    #[test]
    fn le_reset_and_set_up() {
        let mut r = Router::new();
        r.event(ev::CONNECTION_COMPLETE, &[0, 0x80, 0x00, 1, 2, 3, 4, 5, 6, 1, 0]);
        assert!(r.is_classic(0x80));
        r.command_sent(Side::Le, op::RESET);
        let v = r.event(ev::COMMAND_COMPLETE, &complete(op::RESET));
        assert!(v.le_reset && !v.le_ready && v.command_done);
        assert!(!r.is_classic(0x80));
        r.command_sent(Side::Le, op::HOST_BUFFER_SIZE);
        let v = r.event(ev::COMMAND_COMPLETE, &complete(op::HOST_BUFFER_SIZE));
        assert!(v.le_ready && !v.le_reset);
        // The Classic host's own commands do not count.
        r.command_sent(Side::Classic, op::RESET);
        let v = r.event(ev::COMMAND_COMPLETE, &complete(op::RESET));
        assert!(!v.le_reset);
    }

    #[test]
    fn connections_decide() {
        let mut r = Router::new();
        // A failed connection is nobody's.
        assert_eq!(r.event(ev::CONNECTION_COMPLETE, &[4, 0x81, 0, 1, 2, 3, 4, 5, 6, 1, 0]).to, To::Classic);
        assert!(!r.is_classic(0x81));
        r.event(ev::CONNECTION_COMPLETE, &[0, 0x80, 0x00, 1, 2, 3, 4, 5, 6, 1, 0]);
        assert_eq!(r.acl(0x2080), Side::Classic);
        assert_eq!(r.acl(0x2001), Side::Le);
        assert_eq!(r.event(ev::ENCRYPTION_CHANGE, &[0, 0x80, 0, 1]).to, To::Classic);
        assert_eq!(r.event(ev::ENCRYPTION_CHANGE, &[0, 0x01, 0, 1]).to, To::Le);
        assert_eq!(r.event(ev::DISCONNECTION_COMPLETE, &[0, 0x01, 0, 0x13]).to, To::Le);
        assert_eq!(r.event(ev::DISCONNECTION_COMPLETE, &[0, 0x80, 0, 0x13]).to, To::Classic);
        assert!(!r.is_classic(0x80));
        assert_eq!(r.event(ev::DISCONNECTION_COMPLETE, &[0, 0x80, 0, 0x13]).to, To::Le);
    }

    #[test]
    fn events_by_kind() {
        let mut r = Router::new();
        assert_eq!(r.event(ev::LE_META, &[1, 0]).to, To::Le);
        assert_eq!(r.event(ev::INQUIRY_RESULT_WITH_RSSI, &[0]).to, To::Classic);
        assert_eq!(r.event(ev::LINK_KEY_REQUEST, &[0; 6]).to, To::Classic);
        assert_eq!(r.event(ev::USER_PASSKEY_NOTIFICATION, &[0; 10]).to, To::Classic);
        assert_eq!(r.event(0x10, &[0]).to, To::Le); // hardware error
        assert_eq!(r.event(0xFF, &[0]).to, To::Le); // vendor
    }

    #[test]
    fn completed_packets_are_taken_apart() {
        let mut r = Router::new();
        r.event(ev::CONNECTION_COMPLETE, &[0, 0x80, 0x00, 1, 2, 3, 4, 5, 6, 1, 0]);
        let params = [3, 0x01, 0, 2, 0, 0x80, 0, 1, 0, 0x02, 0, 5, 0];
        assert_eq!(r.event(ev::NUMBER_OF_COMPLETED_PACKETS, &params).to, To::Split);
        let mut out = [0; 16];
        let n = r.completed(&params, Side::Le, &mut out);
        assert_eq!(&out[..n], &[2, 0x01, 0, 2, 0, 0x02, 0, 5, 0]);
        let n = r.completed(&params, Side::Classic, &mut out);
        assert_eq!(&out[..n], &[1, 0x80, 0, 1, 0]);
        assert_eq!(r.completed(&[1, 0x01, 0, 2, 0], Side::Classic, &mut out), 0);
    }
}
