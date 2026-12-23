//! The HID host: finds keyboards and mice, pairs with them, keeps their
//! connections and hands on their input reports.
//!
//! How a device gets connected (HID profile 1.1, sections 5 and 6):
//!
//! * **Pairing** starts with us: we page the device, authenticate (which
//!   pairs: Secure Simple Pairing, or a PIN for devices from before 2009),
//!   switch on encryption, read the report descriptor with SDP and open the
//!   HID control and interrupt channels.
//! * **Reconnecting** starts with the device, when a key is pressed or the
//!   mouse is moved: it pages us and opens the channels itself. We only
//!   accept devices we are paired with, and authenticate and encrypt the
//!   link before any of their input counts. If the device leaves the
//!   channels to us, we open them.
//!
//! Give the host what the controller sends ([`Host::on_event`],
//! [`Host::on_acl`]) and the time ([`Host::tick`]); send what it wants sent
//! ([`Host::poll_command`], [`Host::poll_acl`]). What happens is told to
//! an [`App`].

use bt_classic::l2cap::{ChannelEvent, L2cap, Outbound, MAX_CONNECTIONS, MTU};
use bt_hci::data::AclPacketBoundary;
use bt_hci::param::ConnHandle;
use heapless::{Deque, String, Vec};

use crate::hci::{ev, op, status, Cmd, EVENT_MASK};
use crate::sdp;

/// Places for paired devices, numbered like vkm's device slots.
pub const SLOTS: usize = 3;
/// Devices that can be paired, and connected at once.
pub const LINKS: usize = MAX_CONNECTIONS;
/// [`Host::tick`] is to be called this often.
pub const TICKS_PER_SECOND: u16 = 4;
/// Devices kept from one search.
pub const MAX_FOUND: usize = 8;
/// The longest report descriptor read. vkm's Bluetooth LE side reads up to 600 bytes.
const MAX_ANSWER: usize = 1024;
/// Input reports of up to this length are kept while the report
/// descriptor is still being read.
const EARLY_LEN: usize = 24;

const PSM_SDP: u16 = 0x0001;
const PSM_HID_CONTROL: u16 = 0x0011;
const PSM_HID_INTERRUPT: u16 = 0x0013;

/// HID transaction headers (HID profile 1.1, section 3.1).
const HID_VIRTUAL_CABLE_UNPLUG: u8 = 0x15;
const HID_DATA_INPUT: u8 = 0xA1;
const HID_DATA_OUTPUT: u8 = 0xA2;

/// What a paired device and we share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bond {
    pub addr: [u8; 6],
    pub key: [u8; 16],
    /// The kind of link key, as the controller named it.
    pub kind: u8,
}

/// A keyboard or mouse that answered a search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub addr: [u8; 6],
    /// Empty until the device has told it.
    pub name: String<24>,
    pub rssi: i8,
    pub keyboard: bool,
    pub mouse: bool,
    /// How to page it sooner.
    page_scan_mode: u8,
    clock_offset: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The controller is set up. `addr` is its own address.
    Ready { addr: [u8; 6] },
    /// Found in a search, or now known by name.
    Found(Found),
    /// The search is over.
    ScanDone,
    /// The device being paired has answered; pairing starts.
    Pairing { slot: usize },
    /// A keyboard is being paired: this is to be typed on it.
    Passkey { slot: usize, value: u32 },
    /// A device from before 2009 is being paired: 0000 is to be typed on it, if it has keys.
    Pin { slot: usize },
    /// Paired, or the key has changed: `bond` is to be kept.
    Paired { slot: usize, bond: Bond },
    /// Pairing did not work out; the slot is free again.
    PairFailed { slot: usize, reason: &'static str },
    /// The device is connected and its input counts.
    Connected { slot: usize, handle: u16 },
    Disconnected { slot: usize },
    /// A connection to a paired device was given up.
    Dropped { slot: usize, reason: &'static str },
    /// The device does not know us any more: it was reset or paired again elsewhere.
    BondLost { slot: usize },
    /// The controller refused a command.
    CommandFailed { opcode: u16, status: u8 },
}

/// Who the host tells what happens.
pub trait App {
    fn notice(&mut self, notice: Notice);
    /// The HID report descriptor of the device in `slot`. Comes before the
    /// first report, once per pairing or restart.
    fn descriptor(&mut self, slot: usize, descriptor: &[u8]);
    /// An input report. If the descriptor uses report IDs, the first byte is one.
    fn report(&mut self, slot: usize, report: &[u8]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Waiting for the connection.
    Paging,
    Authenticating,
    Encrypting,
    /// Reading the report descriptor.
    Describing,
    /// Waiting for both HID channels.
    Channels,
    Up,
}

struct Link {
    addr: [u8; 6],
    slot: usize,
    handle: Option<u16>,
    /// This is a new device, not one we are paired with.
    pairing: bool,
    /// We connected; otherwise the device did.
    outgoing: bool,
    stage: Stage,
    /// Since the stage began.
    ticks: u16,
    encrypted: bool,
    /// The key made by pairing, kept once everything else worked too.
    new_key: Option<([u8; 16], u8)>,
    /// Our ends of the channels: SDP once asked for, HID once open.
    sdp: Option<u16>,
    control: Option<u16>,
    interrupt: Option<u16>,
    /// We have asked for the channel ourselves.
    asked_control: bool,
    asked_interrupt: bool,
    /// Why the link is being closed, if we are closing it.
    failed: Option<&'static str>,
    /// ACL packets the controller has not sent yet.
    unsent: u16,
    early: Vec<Vec<u8, EARLY_LEN>, 4>,
}

pub struct Host {
    l2cap: L2cap,
    links: [Option<Link>; LINKS],
    bonds: [Option<Bond>; SLOTS],
    /// The report descriptor has been handed to the app.
    described: [bool; SLOTS],
    commands: Deque<Cmd, 24>,
    /// The controller is set up and has said how it takes data.
    ready: bool,
    acl_len: usize,
    credits: u16,
    /// What the controller was last told to listen for.
    scan_enable: u8,
    /// The PDU being sent, and how much of it has gone.
    sending: Option<(Outbound, usize)>,
    scanning: bool,
    /// The entry of `found` whose name is being asked for.
    naming: Option<usize>,
    found: Vec<Found, MAX_FOUND>,
    /// The link that is using `answer`.
    describing: Option<usize>,
    transaction: u16,
    answer: Vec<u8, MAX_ANSWER>,
}

impl Default for Host {
    fn default() -> Self {
        Self::new()
    }
}

fn addr_at(params: &[u8], at: usize) -> Option<[u8; 6]> {
    params.get(at..at + 6)?.try_into().ok()
}

fn u16_at(params: &[u8], at: usize) -> Option<u16> {
    params.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

impl Host {
    pub fn new() -> Self {
        let mut l2cap = L2cap::new();
        // Devices that reconnect open these themselves.
        l2cap.register(PSM_HID_CONTROL);
        l2cap.register(PSM_HID_INTERRUPT);
        Self {
            l2cap,
            links: [const { None }; LINKS],
            bonds: [None; SLOTS],
            described: [false; SLOTS],
            commands: Deque::new(),
            ready: false,
            acl_len: 0,
            credits: 0,
            scan_enable: 0,
            sending: None,
            scanning: false,
            naming: None,
            found: Vec::new(),
            describing: None,
            transaction: 0,
            answer: Vec::new(),
        }
    }

    // ---- What the firmware asks for ----

    /// Sets the controller up. `le_event_mask` is the event mask a
    /// Bluetooth LE host on the same controller has set (all zero if there
    /// is none): ours is added to it.
    ///
    /// The controller must have been reset, and whoever did that calls
    /// [`Host::reset`] first if this host was running.
    pub fn start(&mut self, le_event_mask: [u8; 8]) {
        let mut mask = EVENT_MASK;
        for (ours, theirs) in mask.iter_mut().zip(le_event_mask) {
            *ours |= theirs;
        }
        self.command(op::SET_EVENT_MASK, &mask);
        self.command(op::READ_BUFFER_SIZE, &[]);
        self.command(op::WRITE_SIMPLE_PAIRING_MODE, &[1]);
        // A desktop computer.
        self.command(op::WRITE_CLASS_OF_DEVICE, &[0x04, 0x01, 0x00]);
        self.command(op::WRITE_LOCAL_NAME, b"VKM");
        // Inquiry results with names.
        self.command(op::WRITE_INQUIRY_MODE, &[2]);
        // Devices may swap roles with us, and may sleep between reports
        // (sniff mode), which is what makes their batteries last.
        self.command(op::WRITE_DEFAULT_LINK_POLICY, &[0x05, 0x00]);
        self.scan_enable = 0;
        self.listen();
        // The answer to this one makes us ready.
        self.command(op::READ_BD_ADDR, &[]);
    }

    /// The controller was reset under us: everything is gone.
    pub fn reset(&mut self, app: &mut impl App) {
        for index in 0..LINKS {
            if let Some(link) = self.links[index].take() {
                Self::link_gone(&link, app);
            }
        }
        if self.scanning || self.naming.is_some() {
            app.notice(Notice::ScanDone);
        }
        let (bonds, described) = (self.bonds, self.described);
        *self = Self::new();
        (self.bonds, self.described) = (bonds, described);
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Makes the device in `slot` one we are paired with (after a restart).
    pub fn set_bond(&mut self, slot: usize, bond: Bond) {
        self.bonds[slot] = Some(bond);
        self.listen();
    }

    pub fn bond(&self, slot: usize) -> Option<Bond> {
        self.bonds[slot]
    }

    /// Forgets the device in `slot` and closes its connection.
    pub fn forget(&mut self, slot: usize) {
        self.bonds[slot] = None;
        self.described[slot] = false;
        for link in self.links.iter_mut().flatten().filter(|l| l.slot == slot) {
            link.failed = Some("forgotten");
            link.pairing = false;
            if let Some(handle) = link.handle {
                let h = handle.to_le_bytes();
                let _ = self.commands.push_back(Cmd::new(op::DISCONNECT, &[h[0], h[1], status::REMOTE_USER_TERMINATED]));
            }
        }
        self.listen();
    }

    /// Looks for keyboards and mice that are in pairing mode, for about
    /// `seconds`. They are told with [`Notice::Found`]; [`Notice::ScanDone`] ends it.
    pub fn scan(&mut self, seconds: u8, app: &mut impl App) {
        if !self.ready || self.scanning || self.naming.is_some() || self.links.iter().flatten().any(|l| l.pairing) {
            app.notice(Notice::ScanDone);
            return;
        }
        self.found.clear();
        self.scanning = true;
        // In units of 1.28 s. One less than asked for leaves time to ask for names.
        let length = (u16::from(seconds) * 100 / 128).saturating_sub(1).clamp(1, 0x30) as u8;
        // The general inquiry access code: every device that is discoverable.
        self.command(op::INQUIRY, &[0x33, 0x8B, 0x9E, length, 0]);
    }

    /// Pairs with the device at `addr` and puts it in `slot`.
    /// [`Notice::Paired`] or [`Notice::PairFailed`] follows, unless this
    /// returns the reason why it cannot be tried.
    pub fn pair(&mut self, addr: [u8; 6], slot: usize) -> Result<(), &'static str> {
        if !self.ready {
            return Err("Bluetooth Classic is not running");
        }
        if self.bonds.iter().flatten().any(|b| b.addr == addr) {
            return Err("that device is paired already");
        }
        if self.bonds[slot].is_some() || self.links.iter().flatten().any(|l| l.slot == slot) {
            return Err("that slot is in use");
        }
        if self.links.iter().flatten().any(|l| l.pairing) {
            return Err("another device is being paired");
        }
        if self.bonds.iter().flatten().count() >= LINKS {
            return Err("two Bluetooth Classic devices are paired already");
        }
        let Some(free) = self.links.iter().position(Option::is_none) else {
            return Err("no room for another connection");
        };
        if self.scanning {
            self.scanning = false;
            self.command(op::INQUIRY_CANCEL, &[]);
        }
        self.naming = None;
        // What the search learned makes the page quicker.
        let (mode, clock) = match self.found.iter().find(|f| f.addr == addr) {
            Some(f) => (f.page_scan_mode, f.clock_offset | 0x8000),
            None => (0x01, 0),
        };
        let mut params = [0u8; 13];
        params[..6].copy_from_slice(&addr);
        // All packet types of basic rate; the controller uses what both sides can.
        params[6..8].copy_from_slice(&0xCC18u16.to_le_bytes());
        params[8] = mode;
        params[10..12].copy_from_slice(&clock.to_le_bytes());
        params[12] = 1; // the device may ask to swap roles
        self.command(op::CREATE_CONNECTION, &params);
        self.links[free] = Some(Link::new(addr, slot, true, true));
        Ok(())
    }

    /// Sends an output report (keyboard LEDs) to the device in `slot`. If
    /// its descriptor uses report IDs, the first byte is one.
    pub fn send_output(&mut self, slot: usize, report: &[u8]) {
        let Some(link) = self.links.iter().flatten().find(|l| l.slot == slot && l.stage == Stage::Up) else {
            return;
        };
        let (Some(cid), true) = (link.interrupt, report.len() < 16) else { return };
        let mut data = [0u8; 16];
        data[0] = HID_DATA_OUTPUT;
        data[1..1 + report.len()].copy_from_slice(report);
        let _ = self.l2cap.send(cid, &data[..1 + report.len()]);
    }

    /// Whether the device in `slot` is connected and in use.
    pub fn connected(&self, slot: usize) -> bool {
        self.links.iter().flatten().any(|l| l.slot == slot && l.stage == Stage::Up)
    }

    // ---- What goes to the controller ----

    /// The next command to send. One at a time: the next when the
    /// controller has answered the last.
    pub fn poll_command(&mut self) -> Option<Cmd> {
        self.commands.pop_front()
    }

    /// The next ACL data packet to send, with its header, written to
    /// `out`. Returns its length, or `None` if there is nothing or the
    /// controller has no room.
    pub fn poll_acl(&mut self, out: &mut [u8]) -> Option<usize> {
        loop {
            if self.credits == 0 || self.acl_len == 0 {
                return None;
            }
            if self.sending.is_none() {
                self.sending = Some((self.l2cap.pop_outbound()?, 0));
            }
            let (pdu, sent) = self.sending.as_mut()?;
            let handle = pdu.handle.raw();
            // The connection may have closed since this was queued.
            let Some(link) = self.links.iter_mut().flatten().find(|l| l.handle == Some(handle)) else {
                self.sending = None;
                continue;
            };
            let bytes = pdu.as_bytes();
            let n = (bytes.len() - *sent).min(self.acl_len).min(out.len().saturating_sub(4));
            // Packet boundary: 10 starts a PDU, 01 continues it.
            let flags: u16 = if *sent == 0 { 0x2000 } else { 0x1000 };
            out[..2].copy_from_slice(&(handle | flags).to_le_bytes());
            out[2..4].copy_from_slice(&(n as u16).to_le_bytes());
            out[4..4 + n].copy_from_slice(&bytes[*sent..*sent + n]);
            *sent += n;
            if *sent >= bytes.len() {
                self.sending = None;
            }
            self.credits -= 1;
            link.unsent += 1;
            return Some(4 + n);
        }
    }

    fn command(&mut self, opcode: u16, params: &[u8]) {
        // Full only if the controller has stopped answering.
        let _ = self.commands.push_back(Cmd::new(opcode, params));
    }

    fn command_addr(&mut self, opcode: u16, addr: [u8; 6], more: &[u8]) {
        let mut params = [0u8; 23];
        params[..6].copy_from_slice(&addr);
        params[6..6 + more.len()].copy_from_slice(more);
        self.command(opcode, &params[..6 + more.len()]);
    }

    fn command_handle(&mut self, opcode: u16, handle: u16, more: &[u8]) {
        let mut params = [0u8; 4];
        params[..2].copy_from_slice(&handle.to_le_bytes());
        params[2..2 + more.len()].copy_from_slice(more);
        self.command(opcode, &params[..2 + more.len()]);
    }

    /// Listens for the devices we are paired with (page scan), if there
    /// are any. Never for searches: we are not discoverable.
    fn listen(&mut self) {
        let wanted = if self.bonds.iter().any(Option::is_some) { 0x02 } else { 0x00 };
        if wanted != self.scan_enable {
            self.scan_enable = wanted;
            self.command(op::WRITE_SCAN_ENABLE, &[wanted]);
        }
    }

    // ---- Links ----

    fn link_by_addr(&self, addr: [u8; 6]) -> Option<usize> {
        self.links.iter().position(|l| l.as_ref().is_some_and(|l| l.addr == addr))
    }

    fn link_by_handle(&self, handle: u16) -> Option<usize> {
        let handle = handle & 0x0FFF;
        self.links.iter().position(|l| l.as_ref().is_some_and(|l| l.handle == Some(handle)))
    }

    fn pairing_with(&self, addr: [u8; 6]) -> Option<&Link> {
        self.links.iter().flatten().find(|l| l.addr == addr && l.pairing)
    }

    /// Tells the app that a link is no more.
    fn link_gone(link: &Link, app: &mut impl App) {
        if link.pairing {
            app.notice(Notice::PairFailed { slot: link.slot, reason: link.failed.unwrap_or("the device disconnected") });
        } else if link.stage == Stage::Up {
            app.notice(Notice::Disconnected { slot: link.slot });
        } else if let Some(reason) = link.failed.filter(|r| *r != "forgotten") {
            app.notice(Notice::Dropped { slot: link.slot, reason });
        }
    }

    /// Gives a link up: closes it if it is open, and says why once it is closed.
    fn fail(&mut self, index: usize, reason: &'static str, app: &mut impl App) {
        let Some(link) = self.links[index].as_mut() else { return };
        if link.failed.is_none() {
            link.failed = Some(reason);
        }
        match link.handle {
            Some(handle) => self.command_handle(op::DISCONNECT, handle, &[status::REMOTE_USER_TERMINATED]),
            None => {
                if let Some(link) = self.links[index].take() {
                    Self::link_gone(&link, app);
                }
            }
        }
    }

    fn set_stage(&mut self, index: usize, stage: Stage) {
        if let Some(link) = self.links[index].as_mut() {
            link.stage = stage;
            link.ticks = 0;
        }
    }

    /// Does what the link's stage calls for next.
    fn advance(&mut self, index: usize, app: &mut impl App) {
        let Some(link) = self.links[index].as_mut() else { return };
        let Some(handle) = link.handle else { return };
        if link.failed.is_some() {
            return;
        }
        match link.stage {
            Stage::Paging | Stage::Authenticating | Stage::Up => {}
            Stage::Encrypting => {
                if link.encrypted {
                    let next = if self.described[link.slot] { Stage::Channels } else { Stage::Describing };
                    self.set_stage(index, next);
                    self.advance(index, app);
                }
            }
            Stage::Describing => {
                // One answer is put together at a time.
                if link.sdp.is_none() && self.describing.is_none() {
                    if let Some(cid) = self.l2cap.connect(ConnHandle::new(handle), PSM_SDP) {
                        link.sdp = Some(cid);
                        self.describing = Some(index);
                        self.answer.clear();
                    }
                }
            }
            Stage::Channels => {
                // A device that connected to us opens the channels too,
                // most of the time. One that does not within three
                // seconds wants us to.
                let ours = link.outgoing || link.ticks >= 3 * TICKS_PER_SECOND;
                if link.control.is_none() {
                    if ours && !link.asked_control {
                        link.asked_control = self.l2cap.connect(ConnHandle::new(handle), PSM_HID_CONTROL).is_some();
                    }
                } else if link.interrupt.is_none() {
                    if ours && !link.asked_interrupt {
                        link.asked_interrupt = self.l2cap.connect(ConnHandle::new(handle), PSM_HID_INTERRUPT).is_some();
                    }
                } else {
                    self.up(index, app);
                }
            }
        }
    }

    fn up(&mut self, index: usize, app: &mut impl App) {
        let Some(link) = self.links[index].as_mut() else { return };
        let (slot, addr, handle) = (link.slot, link.addr, link.handle.unwrap_or(0));
        if link.pairing {
            let Some((key, kind)) = link.new_key.take() else {
                return self.fail(index, "the device did not bond", app);
            };
            link.pairing = false;
            let bond = Bond { addr, key, kind };
            self.bonds[slot] = Some(bond);
            self.listen();
            app.notice(Notice::Paired { slot, bond });
        }
        self.set_stage(index, Stage::Up);
        app.notice(Notice::Connected { slot, handle });
    }

    /// To be called [`TICKS_PER_SECOND`] times a second.
    pub fn tick(&mut self, app: &mut impl App) {
        for index in 0..LINKS {
            let Some(link) = self.links[index].as_mut() else { continue };
            link.ticks = link.ticks.saturating_add(1);
            let seconds = link.ticks / TICKS_PER_SECOND;
            let late = match link.stage {
                // The controller gives up paging after 5 s by itself.
                Stage::Paging if seconds >= 15 => Some("no answer"),
                // A passkey may have to be typed.
                Stage::Authenticating if seconds >= 60 => Some("pairing took too long"),
                Stage::Encrypting if seconds >= 10 => Some("could not encrypt the link"),
                Stage::Describing if seconds >= 15 => Some("could not read the report descriptor"),
                Stage::Channels if seconds >= 15 => Some("the HID channels did not open"),
                _ => None,
            };
            match late {
                // Only once: closing takes a moment too.
                Some(reason) if link.failed.is_none() => self.fail(index, reason, app),
                // The controller does not answer for this link any more.
                Some(_) if seconds >= 90 => {
                    if let Some(link) = self.links[index].take() {
                        self.l2cap.disconnected(ConnHandle::new(link.handle.unwrap_or(0x0FFF)));
                        if self.describing == Some(index) {
                            self.describing = None;
                        }
                        Self::link_gone(&link, app);
                    }
                }
                _ => self.advance(index, app),
            }
        }
        while self.l2cap.pop_event().is_some() {}
    }

    // ---- Events ----

    /// An HCI event from the controller: its code and its parameters.
    pub fn on_event(&mut self, code: u8, p: &[u8], app: &mut impl App) {
        match code {
            ev::COMMAND_COMPLETE => {
                let (Some(opcode), Some(&result)) = (u16_at(p, 1), p.get(3)) else { return };
                self.on_command_complete(opcode, result, &p[3..], app);
            }
            ev::COMMAND_STATUS => {
                let (Some(&result), Some(opcode)) = (p.first(), u16_at(p, 2)) else { return };
                if result != status::SUCCESS {
                    self.on_command_refused(opcode, result, app);
                }
            }
            ev::NUMBER_OF_COMPLETED_PACKETS => {
                for entry in p.get(1..).unwrap_or(&[]).chunks_exact(4) {
                    let count = u16::from_le_bytes([entry[2], entry[3]]);
                    if let Some(index) = self.link_by_handle(u16::from_le_bytes([entry[0], entry[1]])) {
                        if let Some(link) = self.links[index].as_mut() {
                            let count = count.min(link.unsent);
                            link.unsent -= count;
                            self.credits += count;
                        }
                    }
                }
            }
            ev::INQUIRY_RESULT | ev::INQUIRY_RESULT_WITH_RSSI | ev::EXTENDED_INQUIRY_RESULT => {
                if self.scanning {
                    self.on_inquiry_result(code, p, app);
                }
            }
            ev::INQUIRY_COMPLETE => {
                if core::mem::replace(&mut self.scanning, false) {
                    self.name_next(0, app);
                }
            }
            ev::REMOTE_NAME_REQUEST_COMPLETE => {
                let (Some(&result), Some(addr), Some(index)) = (p.first(), addr_at(p, 1), self.naming) else { return };
                let Some(found) = self.found.get_mut(index).filter(|f| f.addr == addr) else { return };
                if result == status::SUCCESS {
                    set_name(&mut found.name, p.get(7..).unwrap_or(&[]));
                    app.notice(Notice::Found(found.clone()));
                }
                self.name_next(index + 1, app);
            }
            ev::CONNECTION_REQUEST => {
                let (Some(addr), Some(&link_type)) = (addr_at(p, 0), p.get(9)) else { return };
                self.on_connection_request(addr, link_type);
            }
            ev::CONNECTION_COMPLETE => {
                let (Some(&result), Some(handle), Some(addr)) = (p.first(), u16_at(p, 1), addr_at(p, 3)) else { return };
                self.on_connection_complete(result, handle & 0x0FFF, addr, app);
            }
            ev::DISCONNECTION_COMPLETE => {
                let (Some(&status::SUCCESS), Some(handle)) = (p.first(), u16_at(p, 1)) else { return };
                let Some(index) = self.link_by_handle(handle) else { return };
                self.l2cap.disconnected(ConnHandle::new(handle & 0x0FFF));
                while self.l2cap.pop_event().is_some() {}
                if self.describing == Some(index) {
                    self.describing = None;
                }
                if let Some(link) = self.links[index].take() {
                    self.credits += link.unsent;
                    Self::link_gone(&link, app);
                }
            }
            ev::AUTHENTICATION_COMPLETE => {
                let (Some(&result), Some(handle)) = (p.first(), u16_at(p, 1)) else { return };
                let Some(index) = self.link_by_handle(handle) else { return };
                let Some(link) = self.links[index].as_mut() else { return };
                if link.stage != Stage::Authenticating {
                    return;
                }
                if result != status::SUCCESS {
                    let (slot, pairing) = (link.slot, link.pairing);
                    if !pairing && matches!(result, status::KEY_MISSING | status::AUTHENTICATION_FAILURE) {
                        app.notice(Notice::BondLost { slot });
                    }
                    let reason = if pairing { "the device rejected the pairing" } else { "the device could not prove who it is" };
                    return self.fail(index, reason, app);
                }
                let (handle, encrypted) = (link.handle.unwrap_or(0), link.encrypted);
                self.set_stage(index, Stage::Encrypting);
                if !encrypted {
                    self.command_handle(op::SET_CONNECTION_ENCRYPTION, handle, &[1]);
                }
                self.advance(index, app);
            }
            ev::ENCRYPTION_CHANGE => {
                let (Some(&result), Some(handle), Some(&enabled)) = (p.first(), u16_at(p, 1), p.get(3)) else { return };
                let Some(index) = self.link_by_handle(handle) else { return };
                let Some(link) = self.links[index].as_mut() else { return };
                link.encrypted = result == status::SUCCESS && enabled != 0;
                if !link.encrypted && link.stage >= Stage::Encrypting {
                    return self.fail(index, "could not encrypt the link", app);
                }
                self.advance(index, app);
            }
            ev::PIN_CODE_REQUEST => {
                let Some(addr) = addr_at(p, 0) else { return };
                match self.pairing_with(addr).map(|l| l.slot) {
                    Some(slot) => {
                        let mut pin = [0u8; 17];
                        pin[0] = 4;
                        pin[1..5].copy_from_slice(b"0000");
                        self.command_addr(op::PIN_CODE_REPLY, addr, &pin);
                        app.notice(Notice::Pin { slot });
                    }
                    None => self.command_addr(op::PIN_CODE_NEGATIVE_REPLY, addr, &[]),
                }
            }
            ev::LINK_KEY_REQUEST => {
                let Some(addr) = addr_at(p, 0) else { return };
                // A device being paired has no key yet: saying so starts the pairing.
                match self.bonds.iter().flatten().find(|b| b.addr == addr) {
                    Some(bond) if self.pairing_with(addr).is_none() => {
                        let key = bond.key;
                        self.command_addr(op::LINK_KEY_REPLY, addr, &key);
                    }
                    _ => self.command_addr(op::LINK_KEY_NEGATIVE_REPLY, addr, &[]),
                }
            }
            ev::LINK_KEY_NOTIFICATION => {
                let (Some(addr), Some(key), Some(&kind)) = (addr_at(p, 0), p.get(6..22), p.get(22)) else { return };
                let Ok(key) = <[u8; 16]>::try_from(key) else { return };
                let Some(index) = self.link_by_addr(addr) else { return };
                let Some(link) = self.links[index].as_mut() else { return };
                if link.pairing {
                    link.new_key = Some((key, kind));
                } else if let Some(bond) = self.bonds[link.slot].as_mut().filter(|b| b.addr == addr) {
                    // The devices agreed on a new key for an old pairing.
                    (bond.key, bond.kind) = (key, kind);
                    app.notice(Notice::Paired { slot: link.slot, bond: *bond });
                }
            }
            ev::IO_CAPABILITY_REQUEST => {
                let Some(addr) = addr_at(p, 0) else { return };
                if self.pairing_with(addr).is_some() {
                    // We can show a number (on the console) and nothing else;
                    // no out-of-band data; protect against a man in the
                    // middle where the device can, and keep the key. A
                    // keyboard then has the user type a passkey, as on
                    // Bluetooth LE; a mouse just pairs.
                    self.command_addr(op::IO_CAPABILITY_REPLY, addr, &[0x00, 0x00, 0x05]);
                } else {
                    self.command_addr(op::IO_CAPABILITY_NEGATIVE_REPLY, addr, &[status::PAIRING_NOT_ALLOWED]);
                }
            }
            ev::USER_CONFIRMATION_REQUEST => {
                let Some(addr) = addr_at(p, 0) else { return };
                // Nobody is there to compare numbers: yes, for a device the user chose.
                let opcode = match self.pairing_with(addr) {
                    Some(_) => op::USER_CONFIRMATION_REPLY,
                    None => op::USER_CONFIRMATION_NEGATIVE_REPLY,
                };
                self.command_addr(opcode, addr, &[]);
            }
            ev::USER_PASSKEY_REQUEST => {
                // We have no keys to type one with.
                if let Some(addr) = addr_at(p, 0) {
                    self.command_addr(op::USER_PASSKEY_NEGATIVE_REPLY, addr, &[]);
                }
            }
            ev::USER_PASSKEY_NOTIFICATION => {
                let (Some(addr), Some(value)) = (addr_at(p, 0), p.get(6..10)) else { return };
                if let Some(slot) = self.pairing_with(addr).map(|l| l.slot) {
                    let value = u32::from_le_bytes([value[0], value[1], value[2], value[3]]);
                    app.notice(Notice::Passkey { slot, value });
                }
            }
            ev::SIMPLE_PAIRING_COMPLETE => {
                let (Some(&result), Some(addr)) = (p.first(), addr_at(p, 1)) else { return };
                if result != status::SUCCESS {
                    if let Some(link) = self.links.iter_mut().flatten().find(|l| l.addr == addr && l.pairing) {
                        // Authentication fails next, and closes the link.
                        link.failed = Some("the device rejected the pairing");
                    }
                }
            }
            _ => {}
        }
    }

    fn on_command_complete(&mut self, opcode: u16, result: u8, ret: &[u8], app: &mut impl App) {
        if result != status::SUCCESS {
            return self.on_command_refused(opcode, result, app);
        }
        match opcode {
            op::READ_BUFFER_SIZE => {
                // Status, ACL length, SCO length, ACL packets, SCO packets.
                if let (Some(len), Some(packets)) = (u16_at(ret, 1), u16_at(ret, 4)) {
                    self.acl_len = usize::from(len);
                    self.credits = packets;
                }
            }
            op::READ_BD_ADDR => {
                if let Some(addr) = addr_at(ret, 1) {
                    self.ready = true;
                    app.notice(Notice::Ready { addr });
                }
            }
            _ => {}
        }
    }

    fn on_command_refused(&mut self, opcode: u16, result: u8, app: &mut impl App) {
        match opcode {
            op::CREATE_CONNECTION => {
                if let Some(index) = self.links.iter().position(|l| l.as_ref().is_some_and(|l| l.handle.is_none() && l.outgoing)) {
                    return self.fail(index, "the controller could not connect", app);
                }
            }
            op::INQUIRY => {
                if core::mem::replace(&mut self.scanning, false) {
                    app.notice(Notice::ScanDone);
                }
            }
            op::REMOTE_NAME_REQUEST => {
                if let Some(index) = self.naming {
                    return self.name_next(index + 1, app);
                }
            }
            _ => {}
        }
        app.notice(Notice::CommandFailed { opcode, status: result });
    }

    fn on_inquiry_result(&mut self, code: u8, p: &[u8], app: &mut impl App) {
        // Each response: address, page scan repetition mode, reserved,
        // class of device, clock offset; then RSSI, then data, by kind.
        let (reserved, size) = match code {
            ev::INQUIRY_RESULT => (2, 14),
            ev::INQUIRY_RESULT_WITH_RSSI => (1, 14),
            _ => (1, 254),
        };
        for response in p.get(1..).unwrap_or(&[]).chunks_exact(size) {
            let Some(addr) = addr_at(response, 0) else { continue };
            let class = &response[7 + reserved..10 + reserved];
            let rssi = if code == ev::INQUIRY_RESULT { 0 } else { response[13] as i8 };
            let data = if code == ev::EXTENDED_INQUIRY_RESULT { &response[14..] } else { &[][..] };
            let (name, hid) = inquiry_data(data);
            // Major class "peripheral", and a keyboard or a pointing device.
            let (keyboard, mouse) = (class[0] & 0x40 != 0, class[0] & 0x80 != 0);
            let peripheral = class[1] & 0x1F == 0x05 && (keyboard || mouse);
            if !peripheral && !hid {
                continue;
            }
            let index = match self.found.iter().position(|f| f.addr == addr) {
                Some(index) => index,
                None => {
                    let found = Found {
                        addr,
                        name: String::new(),
                        rssi,
                        keyboard,
                        mouse,
                        page_scan_mode: response[6],
                        clock_offset: u16::from_le_bytes([response[10 + reserved], response[11 + reserved]]),
                    };
                    if self.found.push(found).is_err() {
                        continue;
                    }
                    self.found.len() - 1
                }
            };
            let found = &mut self.found[index];
            found.rssi = rssi;
            if let Some(name) = name {
                set_name(&mut found.name, name);
            }
            app.notice(Notice::Found(found.clone()));
        }
    }

    /// Asks the first device from `from` on that has not told its name.
    fn name_next(&mut self, from: usize, app: &mut impl App) {
        match (from..self.found.len()).find(|i| self.found[*i].name.is_empty()) {
            Some(index) => {
                self.naming = Some(index);
                let found = &self.found[index];
                let clock = (found.clock_offset | 0x8000).to_le_bytes();
                let (addr, more) = (found.addr, [found.page_scan_mode, 0, clock[0], clock[1]]);
                self.command_addr(op::REMOTE_NAME_REQUEST, addr, &more);
            }
            None => {
                self.naming = None;
                app.notice(Notice::ScanDone);
            }
        }
    }

    fn on_connection_request(&mut self, addr: [u8; 6], link_type: u8) {
        const ACL: u8 = 0x01;
        let slot = self.bonds.iter().position(|b| b.is_some_and(|b| b.addr == addr));
        let free = self.links.iter().position(Option::is_none);
        match (slot, free) {
            (Some(slot), Some(free)) if link_type == ACL && self.link_by_addr(addr).is_none() => {
                self.links[free] = Some(Link::new(addr, slot, false, false));
                // Stay the peripheral of this link; the device may swap later.
                self.command_addr(op::ACCEPT_CONNECTION, addr, &[0x01]);
            }
            (Some(_), _) => self.command_addr(op::REJECT_CONNECTION, addr, &[status::LIMITED_RESOURCES]),
            // Not a device of ours.
            (None, _) => self.command_addr(op::REJECT_CONNECTION, addr, &[status::UNACCEPTABLE_ADDRESS]),
        }
    }

    fn on_connection_complete(&mut self, result: u8, handle: u16, addr: [u8; 6], app: &mut impl App) {
        let waiting = self.links.iter().position(|l| l.as_ref().is_some_and(|l| l.addr == addr && l.handle.is_none()));
        let Some(index) = waiting else {
            // Nothing we asked for or accepted.
            if result == status::SUCCESS {
                self.command_handle(op::DISCONNECT, handle, &[status::REMOTE_USER_TERMINATED]);
            }
            return;
        };
        if result != status::SUCCESS {
            let reason = match result {
                status::PAGE_TIMEOUT => "no answer (is it still in pairing mode?)",
                _ => "could not connect",
            };
            return self.fail(index, reason, app);
        }
        let Some(link) = self.links[index].as_mut() else { return };
        link.handle = Some(handle);
        let (slot, pairing, forgotten) = (link.slot, link.pairing, link.failed.is_some());
        self.l2cap.connected(ConnHandle::new(handle));
        if forgotten {
            // Forgotten while it was connecting.
            return self.command_handle(op::DISCONNECT, handle, &[status::REMOTE_USER_TERMINATED]);
        }
        self.set_stage(index, Stage::Authenticating);
        // With a key this proves the device is the one we paired with;
        // without one it pairs.
        self.command_handle(op::AUTHENTICATION_REQUESTED, handle, &[]);
        if pairing {
            app.notice(Notice::Pairing { slot });
        }
    }

    // ---- Data ----

    /// An ACL data packet from the controller: the first two bytes of its
    /// header (connection and flags) and its data.
    pub fn on_acl(&mut self, handle_and_flags: u16, data: &[u8], app: &mut impl App) {
        let handle = handle_and_flags & 0x0FFF;
        let boundary = match (handle_and_flags >> 12) & 3 {
            0 => AclPacketBoundary::FirstNonFlushable,
            1 => AclPacketBoundary::Continuing,
            2 => AclPacketBoundary::FirstFlushable,
            _ => AclPacketBoundary::Complete,
        };
        let mut sdu = [0u8; MTU as usize];
        let received = self.l2cap.on_acl(ConnHandle::new(handle), boundary, data).map(|r| {
            let len = r.data.len().min(sdu.len());
            sdu[..len].copy_from_slice(&r.data[..len]);
            (r.channel, len)
        });
        if let (Some((channel, len)), Some(index)) = (received, self.link_by_handle(handle)) {
            let sdu = &sdu[..len];
            match channel.psm {
                PSM_SDP => self.on_sdp(index, channel.local_cid, sdu, app),
                PSM_HID_INTERRUPT => self.on_interrupt(index, sdu, app),
                PSM_HID_CONTROL => {
                    if sdu.first() == Some(&HID_VIRTUAL_CABLE_UNPLUG) {
                        // The device has removed its pairing with us.
                        if let Some(link) = self.links[index].as_ref() {
                            app.notice(Notice::BondLost { slot: link.slot });
                        }
                        self.fail(index, "the device unpaired", app);
                    }
                }
                _ => {}
            }
        }
        while let Some(event) = self.l2cap.pop_event() {
            self.on_channel(event, app);
        }
    }

    fn on_channel(&mut self, event: ChannelEvent, app: &mut impl App) {
        let (ChannelEvent::Opened(channel) | ChannelEvent::Closed(channel) | ChannelEvent::Failed(channel)) = event;
        let Some(index) = self.link_by_handle(channel.handle.raw()) else { return };
        let Some(link) = self.links[index].as_mut() else { return };
        let cid = Some(channel.local_cid);
        match (event, channel.psm) {
            (ChannelEvent::Opened(_), PSM_SDP) if link.sdp == cid => self.ask(index),
            (ChannelEvent::Opened(_), PSM_HID_CONTROL) => {
                link.control.get_or_insert(channel.local_cid);
                self.advance(index, app);
            }
            (ChannelEvent::Opened(_), PSM_HID_INTERRUPT) => {
                link.interrupt.get_or_insert(channel.local_cid);
                self.advance(index, app);
            }
            (ChannelEvent::Failed(_), PSM_SDP) if link.sdp == cid && link.stage == Stage::Describing => {
                self.fail(index, "the device does not answer questions about itself", app);
            }
            (ChannelEvent::Closed(_), PSM_SDP) if link.sdp == cid && link.stage == Stage::Describing => {
                self.fail(index, "could not read the report descriptor", app);
            }
            (ChannelEvent::Failed(_), PSM_HID_CONTROL | PSM_HID_INTERRUPT) => {
                self.fail(index, "the device refused the HID channels", app);
            }
            (ChannelEvent::Closed(_), PSM_HID_CONTROL | PSM_HID_INTERRUPT) => {
                if link.control == cid || link.interrupt == cid {
                    // That is how a device says goodbye.
                    self.fail(index, "the device closed its HID channels", app);
                }
            }
            _ => {}
        }
    }

    /// Sends the (next) request for the report descriptor.
    fn ask(&mut self, index: usize) {
        let Some(cid) = self.links[index].as_ref().and_then(|l| l.sdp) else { return };
        self.transaction = self.transaction.wrapping_add(1);
        let mut request = [0u8; sdp::MAX_REQUEST];
        let len = sdp::request(self.transaction, &[], &mut request);
        let _ = self.l2cap.send(cid, &request[..len]);
    }

    fn on_sdp(&mut self, index: usize, cid: u16, pdu: &[u8], app: &mut impl App) {
        let Some(link) = self.links[index].as_ref() else { return };
        if link.sdp != Some(cid) || link.stage != Stage::Describing || self.describing != Some(index) {
            return;
        }
        let slot = link.slot;
        let sdp::Response::Part { bytes, continuation } = sdp::response(pdu) else {
            return self.fail(index, "the device has no HID service", app);
        };
        if self.answer.extend_from_slice(bytes).is_err() {
            return self.fail(index, "the report descriptor is too long", app);
        }
        if !continuation.is_empty() {
            self.transaction = self.transaction.wrapping_add(1);
            let mut request = [0u8; sdp::MAX_REQUEST];
            let len = sdp::request(self.transaction, continuation, &mut request);
            let _ = self.l2cap.send(cid, &request[..len]);
            return;
        }
        self.describing = None;
        let Some(descriptor) = sdp::report_descriptor(&self.answer) else {
            return self.fail(index, "not a HID device", app);
        };
        app.descriptor(slot, descriptor);
        self.described[slot] = true;
        self.l2cap.disconnect(cid);
        if let Some(link) = self.links[index].as_mut() {
            // Reports that came while we were asking.
            for report in core::mem::take(&mut link.early) {
                app.report(slot, &report);
            }
        }
        self.set_stage(index, Stage::Channels);
        self.advance(index, app);
    }

    fn on_interrupt(&mut self, index: usize, sdu: &[u8], app: &mut impl App) {
        let Some(link) = self.links[index].as_mut() else { return };
        let Some((&HID_DATA_INPUT, report)) = sdu.split_first() else { return };
        // Nothing counts before the device has proven who it is.
        if !link.encrypted || link.failed.is_some() {
            return;
        }
        if self.described[link.slot] {
            app.report(link.slot, report);
        } else if let Ok(report) = Vec::from_slice(report) {
            let _ = link.early.push(report);
        }
    }
}

impl Link {
    fn new(addr: [u8; 6], slot: usize, pairing: bool, outgoing: bool) -> Self {
        Self {
            addr,
            slot,
            handle: None,
            pairing,
            outgoing,
            stage: Stage::Paging,
            ticks: 0,
            encrypted: false,
            new_key: None,
            sdp: None,
            control: None,
            interrupt: None,
            asked_control: false,
            asked_interrupt: false,
            failed: None,
            unsent: 0,
            early: Vec::new(),
        }
    }
}

impl PartialOrd for Stage {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        (*self as u8).partial_cmp(&(*other as u8))
    }
}

/// Takes a name (UTF-8, up to the first zero) as far as it fits.
fn set_name(name: &mut String<24>, bytes: &[u8]) {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    // A name cut off inside a character still has a valid beginning.
    let text = match core::str::from_utf8(&bytes[..end]) {
        Ok(text) => text,
        Err(e) => core::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""),
    };
    name.clear();
    for c in text.chars() {
        if name.push(c).is_err() {
            break;
        }
    }
}

/// The name in extended inquiry response data, and whether it lists the
/// HID service. The data is a list of [length, type, data...] structures.
fn inquiry_data(mut data: &[u8]) -> (Option<&[u8]>, bool) {
    let (mut name, mut hid) = (None, false);
    while let [len, rest @ ..] = data {
        let len = usize::from(*len);
        if len == 0 || len > rest.len() {
            break;
        }
        let (kind, value) = (rest[0], &rest[1..len]);
        match kind {
            // 16-bit service UUIDs (incomplete / complete list)
            0x02 | 0x03 => hid |= value.chunks_exact(2).any(|u| u == sdp::HID_SERVICE.to_le_bytes()),
            0x08 | 0x09 => name = Some(value),
            _ => {}
        }
        data = &rest[len..];
    }
    (name, hid)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec as StdVec;

    #[derive(Default)]
    struct Seen {
        notices: StdVec<Notice>,
        reports: StdVec<StdVec<u8>>,
        descriptors: usize,
    }

    impl App for Seen {
        fn notice(&mut self, notice: Notice) {
            self.notices.push(notice);
        }
        fn descriptor(&mut self, _slot: usize, _descriptor: &[u8]) {
            self.descriptors += 1;
        }
        fn report(&mut self, _slot: usize, report: &[u8]) {
            self.reports.push(report.to_vec());
        }
    }

    const DEVICE: [u8; 6] = [1, 2, 3, 4, 5, 6];
    const STRANGER: [u8; 6] = [9, 9, 9, 9, 9, 9];
    const BOND: Bond = Bond { addr: DEVICE, key: [7; 16], kind: 4 };

    /// A host that is set up, with the controller's answers.
    fn ready(seen: &mut Seen) -> Host {
        let mut host = Host::new();
        host.start([0; 8]);
        // Status, ACL length 1021, SCO length, 4 ACL packets, SCO packets.
        host.on_event(ev::COMMAND_COMPLETE, &[1, 0x05, 0x10, 0, 0xFD, 0x03, 0, 4, 0, 0, 0], seen);
        host.on_event(ev::COMMAND_COMPLETE, &[1, 0x09, 0x10, 0, 6, 5, 4, 3, 2, 1], seen);
        assert!(host.is_ready());
        while host.poll_command().is_some() {}
        host
    }

    fn commands(host: &mut Host) -> StdVec<Cmd> {
        core::iter::from_fn(|| host.poll_command()).collect()
    }

    fn with_addr(addr: [u8; 6], more: &[u8]) -> StdVec<u8> {
        [&addr[..], more].concat()
    }

    #[test]
    fn sets_the_controller_up() {
        let mut host = Host::new();
        // The LE host wants LE events (bit 61).
        host.start([0, 0, 0, 0, 0, 0, 0, 0x20]);
        let sent = commands(&mut host);
        assert_eq!(sent[0].opcode, op::SET_EVENT_MASK);
        assert_eq!(sent[0].params(), &[0xFF, 0x80, 0xE0, 0x02, 0x02, 0xC0, 0x2F, 0x24]);
        // Nothing paired: not even connectable.
        assert!(!sent.iter().any(|c| c.opcode == op::WRITE_SCAN_ENABLE));
        assert_eq!(sent.last().map(|c| c.opcode), Some(op::READ_BD_ADDR));
        assert!(!host.is_ready());
    }

    #[test]
    fn listens_only_for_paired_devices() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        host.set_bond(0, BOND);
        assert_eq!(commands(&mut host), vec![Cmd::new(op::WRITE_SCAN_ENABLE, &[0x02])]);
        host.forget(0);
        assert_eq!(commands(&mut host), vec![Cmd::new(op::WRITE_SCAN_ENABLE, &[0x00])]);
    }

    #[test]
    fn strangers_are_turned_away() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        host.set_bond(0, BOND);
        commands(&mut host);
        host.on_event(ev::CONNECTION_REQUEST, &with_addr(STRANGER, &[0x40, 0x25, 0, 1]), &mut seen);
        assert_eq!(commands(&mut host), vec![Cmd::new(op::REJECT_CONNECTION, &with_addr(STRANGER, &[0x0F]))]);
        // No key for them, no pairing with them.
        host.on_event(ev::LINK_KEY_REQUEST, &STRANGER, &mut seen);
        host.on_event(ev::IO_CAPABILITY_REQUEST, &STRANGER, &mut seen);
        host.on_event(ev::PIN_CODE_REQUEST, &STRANGER, &mut seen);
        host.on_event(ev::USER_CONFIRMATION_REQUEST, &with_addr(STRANGER, &[0; 4]), &mut seen);
        let opcodes: StdVec<u16> = commands(&mut host).iter().map(|c| c.opcode).collect();
        assert_eq!(
            opcodes,
            [
                op::LINK_KEY_NEGATIVE_REPLY,
                op::IO_CAPABILITY_NEGATIVE_REPLY,
                op::PIN_CODE_NEGATIVE_REPLY,
                op::USER_CONFIRMATION_NEGATIVE_REPLY
            ]
        );
        // A connection nobody accepted is closed.
        host.on_event(ev::CONNECTION_COMPLETE, &[0, 0x42, 0, 9, 9, 9, 9, 9, 9, 1, 0], &mut seen);
        assert_eq!(commands(&mut host), vec![Cmd::new(op::DISCONNECT, &[0x42, 0, 0x13])]);
    }

    /// The paired device connects, up to where its link is authenticated.
    fn reconnect(host: &mut Host, seen: &mut Seen) {
        host.set_bond(0, BOND);
        commands(host);
        host.on_event(ev::CONNECTION_REQUEST, &with_addr(DEVICE, &[0x40, 0x25, 0, 1]), seen);
        assert_eq!(commands(host), vec![Cmd::new(op::ACCEPT_CONNECTION, &with_addr(DEVICE, &[1]))]);
        host.on_event(ev::CONNECTION_COMPLETE, &[0, 0x42, 0, 1, 2, 3, 4, 5, 6, 1, 0], seen);
        assert_eq!(commands(host), vec![Cmd::new(op::AUTHENTICATION_REQUESTED, &[0x42, 0])]);
        host.on_event(ev::LINK_KEY_REQUEST, &DEVICE, seen);
        assert_eq!(commands(host), vec![Cmd::new(op::LINK_KEY_REPLY, &with_addr(DEVICE, &[7; 16]))]);
    }

    /// An L2CAP frame in one ACL packet.
    fn frame(host: &mut Host, seen: &mut Seen, cid: u16, payload: &[u8]) {
        let mut data = vec![payload.len() as u8, 0, cid as u8, (cid >> 8) as u8];
        data.extend_from_slice(payload);
        host.on_acl(0x2042, &data, seen);
    }

    /// The device opens a channel to `psm` from its channel `theirs`.
    /// Returns our end.
    fn device_opens(host: &mut Host, seen: &mut Seen, psm: u8, theirs: u8) -> u16 {
        // Connection request; then its configuration request (no options)
        // and the response to ours.
        frame(host, seen, 1, &[0x02, 1, 4, 0, psm, 0, theirs, 0]);
        let mut out = [0u8; 64];
        let n = host.poll_acl(&mut out).expect("a connection response");
        assert_eq!(out[8], 0x03, "{:02x?}", &out[..n]);
        let ours = u16::from_le_bytes([out[12], out[13]]);
        let n = host.poll_acl(&mut out).expect("our configuration request");
        let ident = out[9];
        assert_eq!(out[8], 0x04, "{:02x?}", &out[..n]);
        let o = ours.to_le_bytes();
        frame(host, seen, 1, &[0x04, 2, 4, 0, o[0], o[1], 0, 0]);
        frame(host, seen, 1, &[0x05, ident, 6, 0, theirs, 0, 0, 0, 0, 0]);
        while host.poll_acl(&mut out).is_some() {}
        // The controller has sent all of it.
        host.on_event(ev::NUMBER_OF_COMPLETED_PACKETS, &[1, 0x42, 0, 4, 0], seen);
        ours
    }

    #[test]
    fn input_counts_only_once_the_link_is_encrypted() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        reconnect(&mut host, &mut seen);
        let _control = device_opens(&mut host, &mut seen, 0x11, 0x50);
        let interrupt = device_opens(&mut host, &mut seen, 0x13, 0x51);
        // Before the device has proven that it has the key: nothing.
        frame(&mut host, &mut seen, interrupt, &[0xA1, 1, 0, 0, 4]);
        assert!(seen.reports.is_empty());

        host.on_event(ev::AUTHENTICATION_COMPLETE, &[0, 0x42, 0], &mut seen);
        assert_eq!(commands(&mut host), vec![Cmd::new(op::SET_CONNECTION_ENCRYPTION, &[0x42, 0, 1])]);
        host.on_event(ev::ENCRYPTION_CHANGE, &[0, 0x42, 0, 1], &mut seen);
        // Kept until the descriptor is known...
        frame(&mut host, &mut seen, interrupt, &[0xA1, 1, 0, 0, 5]);
        assert!(seen.reports.is_empty());
        assert!(!host.connected(0));
        // ...which is being asked for: an SDP channel is wanted.
        let mut out = [0u8; 64];
        let n = host.poll_acl(&mut out).expect("a connection request");
        assert_eq!(&out[8..n], &[0x02, out[9], 4, 0, 0x01, 0, out[14], out[15]]);
    }

    #[test]
    fn a_device_that_lost_its_key_is_dropped() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        reconnect(&mut host, &mut seen);
        host.on_event(ev::AUTHENTICATION_COMPLETE, &[0x06, 0x42, 0], &mut seen);
        assert_eq!(commands(&mut host), vec![Cmd::new(op::DISCONNECT, &[0x42, 0, 0x13])]);
        host.on_event(ev::DISCONNECTION_COMPLETE, &[0, 0x42, 0, 0x16], &mut seen);
        assert_eq!(
            seen.notices,
            [
                Notice::Ready { addr: [6, 5, 4, 3, 2, 1] },
                Notice::BondLost { slot: 0 },
                Notice::Dropped { slot: 0, reason: "the device could not prove who it is" }
            ]
        );
        // Still paired, as far as we are concerned: the user decides.
        assert_eq!(host.bond(0), Some(BOND));
    }

    #[test]
    fn pairing_that_fails_frees_the_slot() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        assert_eq!(host.pair(DEVICE, 2), Ok(()));
        let sent = commands(&mut host);
        assert_eq!(sent[0].opcode, op::CREATE_CONNECTION);
        assert_eq!(&sent[0].params()[..6], &DEVICE);
        assert_eq!(host.pair(STRANGER, 1), Err("another device is being paired"));
        // Page timeout.
        host.on_event(ev::CONNECTION_COMPLETE, &[0x04, 0, 0, 1, 2, 3, 4, 5, 6, 1, 0], &mut seen);
        assert_eq!(
            seen.notices.last(),
            Some(&Notice::PairFailed { slot: 2, reason: "no answer (is it still in pairing mode?)" })
        );
        assert_eq!(host.bond(2), None);
        assert_eq!(host.pair(DEVICE, 2), Ok(()));
    }

    #[test]
    fn a_rejected_pairing_is_reported() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        host.pair(DEVICE, 0).unwrap();
        host.on_event(ev::CONNECTION_COMPLETE, &[0, 0x42, 0, 1, 2, 3, 4, 5, 6, 1, 0], &mut seen);
        commands(&mut host);
        // No key yet, so pairing starts; an old device asks for a PIN.
        host.on_event(ev::LINK_KEY_REQUEST, &DEVICE, &mut seen);
        host.on_event(ev::PIN_CODE_REQUEST, &DEVICE, &mut seen);
        let sent = commands(&mut host);
        assert_eq!(sent[0].opcode, op::LINK_KEY_NEGATIVE_REPLY);
        assert_eq!(sent[1].opcode, op::PIN_CODE_REPLY);
        assert_eq!(&sent[1].params()[6..11], &[4, b'0', b'0', b'0', b'0']);
        host.on_event(ev::AUTHENTICATION_COMPLETE, &[0x05, 0x42, 0], &mut seen);
        assert_eq!(commands(&mut host), vec![Cmd::new(op::DISCONNECT, &[0x42, 0, 0x13])]);
        host.on_event(ev::DISCONNECTION_COMPLETE, &[0, 0x42, 0, 0x16], &mut seen);
        assert_eq!(
            &seen.notices[1..],
            [
                Notice::Pairing { slot: 0 },
                Notice::Pin { slot: 0 },
                Notice::PairFailed { slot: 0, reason: "the device rejected the pairing" }
            ]
        );
    }

    #[test]
    fn two_devices_at_most() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        host.set_bond(0, BOND);
        host.set_bond(1, Bond { addr: STRANGER, ..BOND });
        assert_eq!(host.pair([3; 6], 2), Err("two Bluetooth Classic devices are paired already"));
        assert_eq!(host.pair(DEVICE, 2), Err("that device is paired already"));
    }

    #[test]
    fn finds_keyboards_and_mice_only() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        host.scan(8, &mut seen);
        // 8 s is six units of 1.28 s; one is left for the names.
        assert_eq!(commands(&mut host), vec![Cmd::new(op::INQUIRY, &[0x33, 0x8B, 0x9E, 5, 0])]);
        // With RSSI: a keyboard (class 0x002540) and a phone (0x5A020C).
        let keyboard = [&[1u8][..], &DEVICE, &[1, 0, 0x40, 0x25, 0x00, 0x34, 0x12, 0xD0]].concat();
        let phone = [&[1u8][..], &STRANGER, &[1, 0, 0x0C, 0x02, 0x5A, 0, 0, 0xD0]].concat();
        host.on_event(ev::INQUIRY_RESULT_WITH_RSSI, &keyboard, &mut seen);
        host.on_event(ev::INQUIRY_RESULT_WITH_RSSI, &phone, &mut seen);
        host.on_event(ev::INQUIRY_COMPLETE, &[0], &mut seen);
        // The keyboard is asked for its name, with what makes that quick.
        assert_eq!(
            commands(&mut host),
            vec![Cmd::new(op::REMOTE_NAME_REQUEST, &with_addr(DEVICE, &[1, 0, 0x34, 0x92]))]
        );
        let mut name = with_addr(DEVICE, b"Old Keyboard");
        name.insert(0, 0);
        name.resize(255, 0);
        host.on_event(ev::REMOTE_NAME_REQUEST_COMPLETE, &name, &mut seen);
        let found: StdVec<&Notice> = seen.notices.iter().filter(|n| matches!(n, Notice::Found(_))).collect();
        assert_eq!(found.len(), 2);
        let Notice::Found(last) = found[1] else { unreachable!() };
        assert_eq!((last.name.as_str(), last.rssi, last.keyboard, last.mouse), ("Old Keyboard", -48, true, false));
        assert_eq!(seen.notices.last(), Some(&Notice::ScanDone));
    }

    #[test]
    fn a_controller_reset_ends_everything() {
        let mut seen = Seen::default();
        let mut host = ready(&mut seen);
        host.pair(DEVICE, 1).unwrap();
        host.set_bond(0, Bond { addr: STRANGER, ..BOND });
        host.reset(&mut seen);
        assert_eq!(seen.notices.last(), Some(&Notice::PairFailed { slot: 1, reason: "the device disconnected" }));
        assert!(!host.is_ready());
        assert!(host.poll_command().is_none());
        // What is paired stays paired.
        assert!(host.bond(0).is_some());
    }
}
