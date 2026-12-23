//! Bluetooth Classic keyboards and mice (ESP32-S31 only).
//!
//! The host itself is the `vkm-classic` crate (`../../../classic`), which
//! knows Bluetooth and nothing else. This is what stands around it in the
//! firmware:
//!
//! * [`task`] carries packets between the host and the controller, which
//!   it shares with the Bluetooth LE host through [`mux`];
//! * the functions at the top are what the rest of the firmware calls -
//!   the same ones `fw/src/classic.rs` has for chips without Classic;
//! * `Glue` turns what the host reports into what the firmware knows:
//!   device slots, their status, the console, input reports for the router.
//!
//! A Classic device takes one of the three device slots, like a Bluetooth
//! LE one. At most two of them can be Classic.

use core::cell::RefCell;
use core::future::pending;

use alloc::boxed::Box;
use embassy_futures::select::{select4, select_array, Either4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{with_timeout, Duration, Ticker};
use esp_radio::ble::controller::BleConnector;
use heapless::{String, Vec};
use vkm_classic::hci::MAX_COMMAND;
use vkm_classic::host::{SLOTS, TICKS_PER_SECOND};
use vkm_classic::{App, Bond, Host, Notice};
use vkm_core::descriptor::{self, Layout};

use crate::shared::{self, BleCmd, BLE_CMD, DEVICE_LEDS, MAX_DEVICES};
use crate::store::ClassicRecord;

pub mod mux;

// Slots are numbered the same here and there.
const _: () = assert!(SLOTS == MAX_DEVICES);

/// Whether Bluetooth Classic devices can be used at all.
pub const AVAILABLE: bool = true;

/// Classic connections the controller is asked to make room for.
pub const LINKS: u8 = vkm_classic::host::LINKS as u8;

pub type Port = mux::ClassicPort<BleConnector<'static>>;

type M = CriticalSectionRawMutex;

/// A device that answered a search.
#[derive(Clone)]
pub struct Found {
    pub addr: [u8; 6],
    pub name: String<24>,
    pub rssi: i8,
}

enum Request {
    Scan { seconds: u8 },
    Pair { addr: [u8; 6], name: String<24>, slot: usize },
}

static REQUESTS: Channel<M, Request, 4> = Channel::new();
/// What is stored about each paired device. The task makes the host agree
/// with this.
static RECORDS: Mutex<M, RefCell<[Option<ClassicRecord>; MAX_DEVICES]>> =
    Mutex::new(RefCell::new([const { None }; MAX_DEVICES]));
static FOUND: Mutex<M, RefCell<Vec<Found, 8>>> = Mutex::new(RefCell::new(Vec::new()));
static SCAN_DONE: Signal<M, ()> = Signal::new();

/// Makes the stored pairing of `slot` known (at start).
pub fn restore(slot: usize, record: &ClassicRecord) {
    RECORDS.lock(|r| r.borrow_mut()[slot] = Some(record.clone()));
}

/// What is to be stored about the device in `slot`.
pub fn record(slot: usize) -> Option<ClassicRecord> {
    RECORDS.lock(|r| r.borrow()[slot].clone())
}

/// Starts a search of about `seconds`.
pub fn scan(seconds: u8) {
    FOUND.lock(|f| f.borrow_mut().clear());
    SCAN_DONE.reset();
    if REQUESTS.try_send(Request::Scan { seconds }).is_err() {
        SCAN_DONE.signal(());
    }
}

/// Returns when the search is over. The last devices may still be asked
/// for their names when the time is up; that is given a few seconds.
pub async fn scan_done() {
    let _ = with_timeout(Duration::from_secs(8), SCAN_DONE.wait()).await;
}

/// The devices the last search found, numbered from 0.
pub fn found(index: usize) -> Option<Found> {
    FOUND.lock(|f| f.borrow().get(index).cloned())
}

/// Starts pairing with a found device, for `slot`. False if that cannot be
/// tried now. How it goes is announced on the console, and the Bluetooth
/// task hears of the end with `BleCmd::ClassicSaved` or `ClassicFreed`.
pub fn pair(index: usize, slot: usize) -> bool {
    let Some(device) = found(index) else { return false };
    let mut name = device.name;
    if name.is_empty() {
        let _ = name.push_str("(unnamed)");
    }
    REQUESTS.try_send(Request::Pair { addr: device.addr, name, slot }).is_ok()
}

/// Forgets the device in `slot`. False if there was none.
pub fn forget(slot: usize) -> bool {
    // The task sees that the record is gone and has the host forget too.
    RECORDS.lock(|r| r.borrow_mut()[slot].take()).is_some()
}

/// The firmware's side of the host.
struct Glue {
    layouts: [Option<Layout>; SLOTS],
    /// The device's reports begin with a report ID.
    ids: [bool; SLOTS],
    /// The name of the device being paired.
    names: [String<24>; SLOTS],
    /// For the Bluetooth task, once there is time to wait for it.
    outbox: Vec<BleCmd, 8>,
}

impl App for Glue {
    fn notice(&mut self, notice: Notice) {
        match notice {
            Notice::Ready { addr } => {
                defmt::info!("bluetooth classic ready, address {=[u8; 6]:02x}", addr);
                shared::log(format_args!("Bluetooth Classic ready"));
            }
            Notice::Found(found) => FOUND.lock(|list| {
                let mut list = list.borrow_mut();
                let entry = Found { addr: found.addr, name: found.name.clone(), rssi: found.rssi };
                match list.iter_mut().find(|f| f.addr == found.addr) {
                    Some(known) => *known = entry,
                    None => drop(list.push(entry)),
                }
            }),
            Notice::ScanDone => SCAN_DONE.signal(()),
            Notice::Pairing { .. } => shared::announce(format_args!("connected, pairing ...")),
            Notice::Passkey { value, .. } => {
                shared::announce(format_args!("type {:06} on the keyboard, then press Enter", value));
            }
            Notice::Pin { .. } => shared::announce(format_args!(
                "the device asks for a PIN: on a keyboard, type 0000 and press Enter"
            )),
            Notice::Paired { slot, bond } => {
                let known = RECORDS.lock(|r| {
                    let mut records = r.borrow_mut();
                    let known = records[slot].as_ref().map(|r| r.name.clone());
                    let name = known.clone().unwrap_or_else(|| self.names[slot].clone());
                    records[slot] = Some(ClassicRecord { addr: bond.addr, key: bond.key, kind: bond.kind, name });
                    known.is_some()
                });
                let _ = self.outbox.push(BleCmd::ClassicSaved { slot: slot as u8 });
                if !known {
                    shared::with_status(|s| {
                        let d = &mut s.devices[slot];
                        d.paired = true;
                        d.classic = true;
                        d.name = self.names[slot].clone();
                        d.addr = bond.addr;
                    });
                    shared::announce(format_args!("paired {} as device {}", self.names[slot].as_str(), slot + 1));
                }
            }
            Notice::PairFailed { slot, reason } => {
                self.layouts[slot] = None;
                shared::with_status(|s| s.devices[slot] = Default::default());
                let _ = self.outbox.push(BleCmd::ClassicFreed { slot: slot as u8 });
                shared::announce(format_args!("pairing failed: {}", reason));
            }
            Notice::Connected { slot, handle } => {
                let (keyboard, mouse) = self.layouts[slot].as_ref().map_or((false, false), |l| (l.has_keyboard, l.has_mouse));
                shared::device_hidpp(slot, false);
                shared::with_status(|s| {
                    let d = &mut s.devices[slot];
                    d.connected = true;
                    d.handle = handle;
                    (d.reports, d.gaps, d.longest_gap_ms) = (0, 0, 0);
                    (d.keyboard, d.mouse, d.hidpp) = (keyboard, mouse, false);
                });
                shared::log(format_args!(
                    "device {} ready: Bluetooth Classic{}{}",
                    slot + 1,
                    if keyboard { ", keyboard" } else { "" },
                    if mouse { ", mouse" } else { "" },
                ));
                defmt::info!("device {} ready (classic)", slot + 1);
            }
            Notice::Disconnected { slot } => {
                shared::device_gone(slot);
                shared::with_status(|s| s.devices[slot].connected = false);
                shared::log(format_args!("device {} disconnected", slot + 1));
            }
            Notice::Dropped { slot, reason } => shared::log(format_args!("device {} dropped: {}", slot + 1, reason)),
            Notice::BondLost { slot } => shared::announce(format_args!(
                "device {} no longer knows us (it was reset or re-paired): 'device forget {}' and pair again",
                slot + 1,
                slot + 1
            )),
            Notice::CommandFailed { opcode, status } => {
                defmt::warn!("classic: command {=u16:04x} refused: {=u8:02x}", opcode, status);
            }
        }
    }

    fn descriptor(&mut self, slot: usize, bytes: &[u8]) {
        let layout = descriptor::parse(bytes);
        if layout.truncated {
            defmt::warn!("device {}: report descriptor has more fields than we keep", slot + 1);
        }
        self.ids[slot] = layout.extracts.iter().any(|e| e.report_id != 0) || layout.led_report.is_some_and(|id| id != 0);
        self.layouts[slot] = Some(layout);
    }

    fn report(&mut self, slot: usize, report: &[u8]) {
        let Some(layout) = &self.layouts[slot] else { return };
        let (id, data) = match (self.ids[slot], report.split_first()) {
            (false, _) => (0, report),
            (true, Some((id, data))) => (*id, data),
            (true, None) => return,
        };
        shared::input_report(slot, layout, id, data);
    }
}

/// Waits for new keyboard LEDs for a slot that has a Classic device.
async fn leds(ours: [bool; SLOTS]) -> (usize, u8) {
    let mut slot = 0;
    let waits = ours.map(|ours| {
        slot += 1;
        let signal = &DEVICE_LEDS[slot - 1];
        async move {
            if ours {
                signal.wait().await
            } else {
                // A Bluetooth LE device's: the central waits for this one.
                pending().await
            }
        }
    });
    let (leds, slot) = select_array(waits).await;
    (slot, leds)
}

#[embassy_executor::task]
pub async fn task(port: Port) -> ! {
    let mut host = Box::new(Host::new());
    let mut glue = Box::new(Glue {
        layouts: [const { None }; SLOTS],
        ids: [false; SLOTS],
        names: [const { String::new() }; SLOTS],
        outbox: Vec::new(),
    });
    let mut packet = Box::new([0u8; mux::MAX_PACKET]);
    let mut ticker = Ticker::every(Duration::from_millis(1000 / TICKS_PER_SECOND as u64));
    loop {
        // What the host wants sent. A command waits here until the
        // controller has answered the one before.
        loop {
            let mut bytes = [0u8; MAX_COMMAND];
            if let Some(cmd) = host.poll_command() {
                let len = cmd.encode(&mut bytes);
                if port.command(&bytes[..len]).await.is_err() {
                    defmt::warn!("classic: could not send command {=u16:04x}", cmd.opcode);
                }
            } else if let Some(len) = host.poll_acl(&mut packet[..]) {
                if port.acl(&packet[..len]).await.is_err() {
                    defmt::warn!("classic: could not send data");
                }
            } else {
                break;
            }
        }
        for cmd in core::mem::take(&mut glue.outbox) {
            BLE_CMD.send(cmd).await;
        }

        let ours: [bool; SLOTS] = core::array::from_fn(|slot| host.connected(slot));
        match select4(port.receive(&mut packet), REQUESTS.receive(), ticker.next(), leds(ours)).await {
            Either4::First(mux::Received::Event(len)) => host.on_event(packet[0], &packet[2..len.max(2)], &mut *glue),
            Either4::First(mux::Received::Acl(len)) => {
                let handle = u16::from_le_bytes([packet[0], packet[1]]);
                host.on_acl(handle, &packet[4..len.max(4)], &mut *glue);
            }
            Either4::First(mux::Received::LeReset) => host.reset(&mut *glue),
            Either4::First(mux::Received::LeReady(le_event_mask)) => {
                host.start(le_event_mask);
                for slot in 0..SLOTS {
                    if let Some(record) = record(slot) {
                        host.set_bond(slot, Bond { addr: record.addr, key: record.key, kind: record.kind });
                    }
                }
            }
            Either4::Second(Request::Scan { seconds }) => host.scan(seconds, &mut *glue),
            Either4::Second(Request::Pair { addr, name, slot }) => {
                glue.names[slot] = name;
                if let Err(reason) = host.pair(addr, slot) {
                    glue.notice(Notice::PairFailed { slot, reason });
                }
            }
            Either4::Third(()) => {
                host.tick(&mut *glue);
                for slot in 0..SLOTS {
                    // Forgotten on the console.
                    if host.bond(slot).is_some() && record(slot).is_none() {
                        host.forget(slot);
                        glue.layouts[slot] = None;
                    }
                }
                let dropped = port.dropped();
                if dropped > 0 {
                    defmt::warn!("classic: {} packets from the controller were lost", dropped);
                }
            }
            Either4::Fourth((slot, leds)) => {
                if let Some(id) = glue.layouts[slot].as_ref().and_then(|l| l.led_report) {
                    if glue.ids[slot] {
                        host.send_output(slot, &[id, leds]);
                    } else {
                        host.send_output(slot, &[leds]);
                    }
                }
            }
        }
    }
}
