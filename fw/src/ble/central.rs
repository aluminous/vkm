//! Central role: find, pair with and relay the keyboards and mice.

use core::cell::RefCell;
use core::fmt::Write;

use embassy_futures::join::{join, join_array};
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::channel::Channel;
use embassy_time::{with_timeout, Duration, Timer};
use heapless::{String, Vec};
use trouble_host::prelude::*;
use vkm_core::descriptor;
use vkm_core::hidpp::Message;
use vkm_core::report::{HIDPP_LONG_LEN, RID_HIDPP_LONG};

use super::radio::{self, Wish};
use super::{Ctrl, Ctx, Pool};
use crate::classic;
use crate::shared::{self, BleCmd, ButtonOp, Console, BLE_CMD, DEVICE_LEDS, HIDPP_TO_DEVICE, MAX_DEVICES};
use crate::store::{Key, PeerRecord};

const HID_SERVICE: u16 = 0x1812;
const REPORT_MAP: u16 = 0x2A4B;
const REPORT: u16 = 0x2A4D;
const REPORT_REFERENCE: u16 = 0x2908;
/// Largest report map we can read. Typical keyboards and mice need 100-300 bytes.
const REPORT_MAP_MAX: usize = 600;

pub enum Cmd {
    Scan { seconds: u8 },
    Pair { entry: u8 },
    /// The set of devices to reconnect to has changed.
    Refresh,
}

/// A connection handed to an input slot.
struct NewConn<'a> {
    conn: Connection<'a, Pool>,
    /// Set when this is a first connection that still has to pair.
    pairing: Option<String<24>>,
}

type ConnQueue<'a> = Channel<NoopRawMutex, NewConn<'a>, 1>;

#[derive(Clone)]
struct ScanEntry {
    addr: Address,
    name: String<24>,
    rssi: i8,
}

static SCAN: BlockingMutex<CriticalSectionRawMutex, RefCell<Vec<ScanEntry, 12>>> =
    BlockingMutex::new(RefCell::new(Vec::new()));

/// Collects advertisements of HID devices while a scan is running, and the
/// controller's reports about the links.
pub struct ScanHandler;

impl EventHandler for ScanHandler {
    fn on_vendor(&self, vendor: &bt_hci::event::Vendor<'_>) {
        radio::on_vendor(&vendor.params);
    }

    fn on_adv_reports(&self, mut reports: LeAdvReportsIter<'_>) {
        while let Some(Ok(report)) = reports.next() {
            seen(Address::new(report.addr_kind, report.addr), report.rssi, report.data);
        }
    }

    fn on_ext_adv_reports(&self, mut reports: LeExtAdvReportsIter<'_>) {
        while let Some(Ok(report)) = reports.next() {
            seen(Address::new(report.addr_kind, report.addr), report.rssi, report.data);
        }
    }
}

/// Notes one advertisement if it comes from a HID device.
fn seen(addr: Address, rssi: i8, data: &[u8]) {
    let mut hid = false;
    let mut name: Option<&[u8]> = None;
    // Advertising data is a list of [length, type, data…] structures.
    let mut data = data;
    while let [len, rest @ ..] = data {
        let len = *len as usize;
        if len == 0 || len > rest.len() {
            break;
        }
        let (ty, value) = (rest[0], &rest[1..len]);
        match ty {
            // 16-bit service UUIDs (incomplete / complete list)
            0x02 | 0x03 => hid |= value.chunks_exact(2).any(|u| u == HID_SERVICE.to_le_bytes()),
            // Appearance: 0x03C0..=0x03FF is the HID category
            0x19 if value.len() == 2 => hid |= u16::from_le_bytes([value[0], value[1]]) >> 6 == 0x0F,
            0x08 | 0x09 => name = Some(value),
            _ => {}
        }
        data = &rest[len..];
    }
    SCAN.lock(|scan| {
        let mut scan = scan.borrow_mut();
        let index = match scan.iter().position(|e| e.addr == addr) {
            Some(i) => i,
            // The name often arrives separately, in the scan response,
            // so only the first sighting has to look like a HID device.
            None if hid => {
                let entry = ScanEntry { addr, name: String::new(), rssi };
                if scan.push(entry).is_err() {
                    return;
                }
                scan.len() - 1
            }
            None => return,
        };
        let entry = &mut scan[index];
        entry.rssi = rssi;
        if let Some(name) = name.and_then(|n| core::str::from_utf8(n).ok()) {
            entry.name.clear();
            for c in name.chars() {
                if entry.name.push(c).is_err() {
                    break;
                }
            }
        }
    });
}

/// Looking for a device takes the radio away from the links that are up,
/// enough to make a connected mouse stutter. So the search for paired
/// devices only runs while no keyboard or mouse is sending input (see
/// `manager`), and then it listens half of the time.
fn connect_scan<'a>(targets: &'a [Address]) -> ScanConfig<'a> {
    ScanConfig {
        filter_accept_list: targets,
        interval: Duration::from_millis(40),
        window: Duration::from_millis(20),
        ..Default::default()
    }
}

pub fn connect_params() -> RequestedConnParams {
    RequestedConnParams {
        // As fast as Bluetooth LE goes; devices that want something slower
        // ask for it once connected, and we agree.
        min_connection_interval: Duration::from_micros(7_500),
        max_connection_interval: Duration::from_micros(11_250),
        max_latency: 0,
        supervision_timeout: Duration::from_secs(4),
        ..Default::default()
    }
}

pub async fn run<'a>(ctx: &'a Ctx<'a>, mut central: Central<'a, Ctrl, Pool>) -> ! {
    let queues: [ConnQueue<'a>; MAX_DEVICES] = [const { Channel::new() }; MAX_DEVICES];
    let queues = &queues;
    let central = &mut central;
    let mut all = core::mem::MaybeUninit::uninit();
    let all = super::emplace(&mut all, || {
        let mut slot = 0;
        let slots = queues.each_ref().map(|queue| {
            slot += 1;
            device_slot(ctx, slot - 1, queue)
        });
        join(manager(ctx, central, queues), join_array(slots))
    });
    all.await.0
}

/// Owns the central: reconnects paired devices, and runs scans and new
/// pairings when the console asks for them.
async fn manager<'a>(ctx: &'a Ctx<'a>, central: &mut Central<'a, Ctrl, Pool>, queues: &[ConnQueue<'a>; MAX_DEVICES]) -> ! {
    radio::set_slots(ctx).await;
    loop {
        // Paired devices that are not connected right now.
        let mut wanted: Vec<Address, MAX_DEVICES> = Vec::new();
        {
            let peers = ctx.peers.borrow();
            for (slot, record) in peers.devices.iter().enumerate() {
                if let (Some(record), false) = (record, ctx.device_busy[slot].get()) {
                    let _ = wanted.push(record.addr);
                }
            }
        }
        let config = ConnectConfig {
            connect_params: connect_params(),
            scan_config: connect_scan(&wanted),
        };
        // Smooth input comes before finding absent devices: look for them
        // only while input is quiet, and stop the moment it resumes.
        shared::INPUT_SEEN.reset();
        let quiet = shared::input_quiet();
        let reconnect = async {
            if wanted.is_empty() || !quiet {
                core::future::pending().await
            } else {
                central.connect_ext(&config).await
            }
        };
        let input_changed = async {
            if quiet {
                shared::INPUT_SEEN.wait().await;
            } else {
                while !shared::input_quiet() {
                    Timer::after_millis(200).await;
                }
            }
        };
        let next = match select3(reconnect, ctx.central_cmd.receive(), input_changed).await {
            Either3::First(conn) => Either::First(conn),
            Either3::Second(cmd) => Either::Second(cmd),
            Either3::Third(()) => continue,
        };
        match next {
            Either::First(Ok(conn)) => {
                let slot = {
                    let peers = ctx.peers.borrow();
                    let identity = conn.peer_identity();
                    let address = conn.peer_address();
                    peers.devices.iter().position(|r| {
                        r.as_ref()
                            .is_some_and(|r| r.addr == address || r.bond.identity.match_identity(&identity))
                    })
                };
                match slot {
                    Some(slot) if !ctx.device_busy[slot].get() => {
                        ctx.device_busy[slot].set(true);
                        queues[slot].send(NewConn { conn, pairing: None }).await;
                    }
                    _ => conn.disconnect(),
                }
            }
            Either::First(Err(e)) => {
                defmt::warn!("connect failed: {}", defmt::Debug2Format(&e));
                shared::trace(format_args!("device connect failed: {:?}", e));
                Timer::after_secs(1).await;
            }
            Either::Second(Cmd::Refresh) => {}
            Either::Second(Cmd::Scan { seconds }) => scan(central, seconds).await,
            Either::Second(Cmd::Pair { entry }) => pair(ctx, central, queues, entry).await,
        }
    }
}

async fn scan(central: &mut Central<'_, Ctrl, Pool>, seconds: u8) {
    SCAN.lock(|s| s.borrow_mut().clear());
    let config = ScanConfig {
        active: true,
        phys: PhySet::M1,
        // Leave half of the air time to the connections that are already up.
        interval: Duration::from_millis(60),
        window: Duration::from_millis(30),
        ..Default::default()
    };
    let mut scanner = Scanner::new(central);
    // The search for paired devices was just interrupted for this, and the
    // controller refuses to scan until it has wound that down.
    let mut started = scanner.scan_ext(&config).await;
    for _ in 0..20 {
        if started.is_ok() {
            break;
        }
        Timer::after_millis(50).await;
        started = scanner.scan_ext(&config).await;
    }
    match started {
        Ok(session) => {
            // Bluetooth Classic devices are searched for at the same time.
            classic::scan(seconds);
            Timer::after_secs(seconds as u64).await;
            drop(session);
            classic::scan_done().await;
        }
        Err(e) => {
            shared::announce(format_args!("scan failed: {:?}", e));
            return;
        }
    }
    let mut out = Console::All;
    let found = SCAN.lock(|s| s.borrow().clone());
    let classic: Vec<classic::Found, 8> = (0..8).map_while(classic::found).collect();
    if found.is_empty() && classic.is_empty() {
        let _ = out.write_str("\r\nno keyboards or mice found - is the device in pairing mode?\r\n");
        shared::event(format_args!("{{\"type\":\"scan_end\",\"count\":0}}"));
        shared::prompt();
        return;
    }
    let _ = out.write_str("\r\nfound:\r\n");
    for (i, e) in found.iter().enumerate() {
        shared::event(format_args!(
            "{{\"type\":\"found\",\"n\":{},\"addr\":\"{}\",\"rssi\":{},\"name\":{}}}",
            i + 1,
            shared::Addr(&e.addr.addr.into_inner()),
            e.rssi,
            shared::Json(&e.name)
        ));
        let _ = write!(out, "  {}  ", i + 1);
        shared::write_addr(&mut out, &e.addr.addr.into_inner());
        let _ = write!(out, "  {:>4} dBm  {}\r\n", e.rssi, e.name.as_str());
    }
    // Numbered on from the Bluetooth LE ones.
    for (i, e) in classic.iter().enumerate() {
        let n = found.len() + i + 1;
        shared::event(format_args!(
            "{{\"type\":\"found\",\"n\":{},\"addr\":\"{}\",\"rssi\":{},\"name\":{},\"classic\":true}}",
            n,
            shared::Addr(&e.addr),
            e.rssi,
            shared::Json(&e.name)
        ));
        let _ = write!(out, "  {}  ", n);
        shared::write_addr(&mut out, &e.addr);
        let _ = write!(out, "  {:>4} dBm  {}  (Bluetooth Classic)\r\n", e.rssi, e.name.as_str());
    }
    let _ = out.write_str("pair with 'device pair <n>'\r\n");
    shared::event(format_args!("{{\"type\":\"scan_end\",\"count\":{}}}", found.len() + classic.len()));
    shared::prompt();
}

async fn pair<'a>(ctx: &'a Ctx<'a>, central: &mut Central<'a, Ctrl, Pool>, queues: &[ConnQueue<'a>; MAX_DEVICES], entry: u8) {
    let index = (entry as usize).wrapping_sub(1);
    let (found, others) = SCAN.lock(|s| (s.borrow().get(index).cloned(), s.borrow().len()));
    // The Bluetooth Classic devices come after the Bluetooth LE ones.
    let classic = index.checked_sub(others).filter(|_| found.is_none()).and_then(|i| Some((i, classic::found(i)?)));
    if found.is_none() && classic.is_none() {
        shared::announce(format_args!("no such entry - run 'device scan' first"));
        return;
    }
    let free = {
        let peers = ctx.peers.borrow();
        (0..MAX_DEVICES).find(|slot| peers.devices[*slot].is_none() && !ctx.device_busy[*slot].get())
    };
    let Some(slot) = free else {
        shared::announce(format_args!("all {} device slots are in use - 'device forget <slot>' first", MAX_DEVICES));
        return;
    };
    if let Some((index, device)) = classic {
        // The Classic host takes it from here, and says how it went.
        shared::announce(format_args!("connecting to {} ...", device.name.as_str()));
        ctx.device_busy[slot].set(true);
        if !classic::pair(index, slot) {
            ctx.device_busy[slot].set(false);
            shared::announce(format_args!("could not start pairing - try again"));
        }
        return;
    }
    let Some(found) = found else { return };
    shared::announce(format_args!("connecting to {} ...", found.name.as_str()));
    let targets = [found.addr];
    let config = ConnectConfig {
        connect_params: connect_params(),
        scan_config: connect_scan(&targets),
    };
    match with_timeout(Duration::from_secs(15), central.connect_ext(&config)).await {
        Ok(Ok(conn)) => {
            shared::announce(format_args!("connected, pairing ..."));
            ctx.device_busy[slot].set(true);
            let name = if found.name.is_empty() {
                let mut name = String::new();
                let _ = name.push_str("(unnamed)");
                name
            } else {
                found.name.clone()
            };
            queues[slot].send(NewConn { conn, pairing: Some(name) }).await;
        }
        Ok(Err(e)) => shared::announce(format_args!("could not connect: {:?}", e)),
        Err(_) => shared::announce(format_args!("could not connect: no answer (is it still in pairing mode?)")),
    }
}

/// One input slot: runs a session for every connection it is given.
async fn device_slot<'a>(ctx: &'a Ctx<'a>, slot: usize, queue: &ConnQueue<'a>) -> ! {
    loop {
        let new = queue.receive().await;
        ctx.device_kick[slot].reset();
        let pairing = new.pairing.is_some();
        let result = match select(session(ctx, slot, &new), ctx.device_kick[slot].wait()).await {
            Either::First(result) => result,
            Either::Second(()) => Ok(()),
        };
        new.conn.disconnect();
        shared::device_gone(slot);
        shared::with_status(|s| {
            let d = &mut s.devices[slot];
            d.connected = false;
            (d.interval_us, d.latency) = (0, 0);
            // A pairing that never completed leaves the slot empty.
            if ctx.peers.borrow().devices[slot].is_none() {
                *d = Default::default();
            }
        });
        match result {
            Ok(()) => shared::log(format_args!("device {} disconnected", slot + 1)),
            Err(reason) if pairing => shared::announce(format_args!("pairing failed: {}", reason)),
            Err(reason) => shared::log(format_args!("device {} dropped: {}", slot + 1, reason)),
        }
        // Give the link a moment to close before trying to reconnect.
        Timer::after_millis(300).await;
        ctx.device_busy[slot].set(false);
        ctx.central_cmd.send(Cmd::Refresh).await;
    }
}

fn ble_err<E: core::fmt::Debug>(what: &'static str) -> impl FnOnce(E) -> &'static str {
    move |e| {
        defmt::warn!("{=str}: {}", what, defmt::Debug2Format(&e));
        what
    }
}

async fn session<'a>(ctx: &'a Ctx<'a>, slot: usize, new: &NewConn<'a>) -> Result<(), &'static str> {
    let conn = &new.conn;
    if let Some(name) = &new.pairing {
        // With a display (the console) and no keyboard of our own, a
        // keyboard pairs by typing a passkey; a mouse just pairs.
        ctx.stack.set_io_capabilities(IoCapabilities::DisplayOnly);
        let bond = pair_device(ctx, conn).await;
        ctx.stack.set_io_capabilities(IoCapabilities::NoInputNoOutput);
        let record = PeerRecord {
            bond: bond?,
            addr: conn.peer_address(),
            name: name.clone(),
            cccd: Vec::new(),
        };
        ctx.store.lock().await.save_peer(Key::Device(slot), &record).await;
        shared::with_status(|s| {
            let d = &mut s.devices[slot];
            d.paired = true;
            d.name = record.name.clone();
            d.addr = record.addr.addr.into_inner();
        });
        shared::announce(format_args!("paired {} as device {}", record.name.as_str(), slot + 1));
        ctx.peers.borrow_mut().devices[slot] = Some(record);
    }

    let client = GattClient::<Ctrl, Pool, 10>::new(ctx.stack, conn)
        .await
        .map_err(ble_err("could not start GATT"))?;
    shared::with_status(|s| s.devices[slot].handle = conn.handle().raw());
    let wish = Wish::default();
    let links = select(events(ctx, slot, conn, &wish), radio::rhythm(ctx, slot, conn, &wish));
    match select3(client.task(), links, relay(slot, &client)).await {
        Either3::First(r) => r.map_err(ble_err("connection lost")),
        Either3::Second(Either::First(r)) => r,
        Either3::Second(Either::Second(never)) => never,
        Either3::Third(r) => r,
    }
}

async fn pair_device(ctx: &Ctx<'_>, conn: &Connection<'_, Pool>) -> Result<BondInformation, &'static str> {
    conn.set_bondable(true).map_err(ble_err("could not enable bonding"))?;
    conn.request_security().map_err(ble_err("could not start pairing"))?;
    let wait = async {
        loop {
            match conn.next().await {
                ConnectionEvent::PairingComplete { bond: Some(bond), .. } => return Ok(bond),
                ConnectionEvent::PairingComplete { bond: None, .. } => return Err("the device did not agree to bond"),
                ConnectionEvent::PairingFailed(e) => {
                    defmt::warn!("pairing failed: {}", e);
                    shared::announce(format_args!("pairing error: {:?}", e));
                    return Err("the device rejected the pairing");
                }
                ConnectionEvent::Disconnected { reason } => {
                    shared::announce(format_args!("link closed: {:?}", reason));
                    return Err("the device disconnected");
                }
                ConnectionEvent::Encrypted { .. } => shared::announce(format_args!("link encrypted")),
                ConnectionEvent::PassKeyDisplay(key) => {
                    shared::announce(format_args!("type {} on the keyboard, then press Enter", key));
                }
                ConnectionEvent::PassKeyConfirm(_) => {
                    let _ = conn.pass_key_confirm();
                }
                ConnectionEvent::RequestConnectionParams(request) => {
                    let _ = request.accept(None, ctx.stack).await;
                }
                _ => {}
            }
        }
    };
    with_timeout(Duration::from_secs(45), wait)
        .await
        .unwrap_or(Err("no pairing result within 45 s of connecting"))
}

/// Connection-level events for an established device link.
async fn events(ctx: &Ctx<'_>, slot: usize, conn: &Connection<'_, Pool>, wish: &Wish) -> Result<(), &'static str> {
    loop {
        match conn.next().await {
            ConnectionEvent::Disconnected { .. } => return Ok(()),
            ConnectionEvent::RequestConnectionParams(request) => {
                wish.note(request.params());
                let _ = request.accept(None, ctx.stack).await;
            }
            ConnectionEvent::BondLost => {
                shared::announce(format_args!(
                    "device {} no longer knows us (it was reset or re-paired): 'device forget {}' and pair again",
                    slot + 1,
                    slot + 1
                ));
                return Err("the device lost its pairing");
            }
            ConnectionEvent::ConnectionParamsUpdated { conn_interval, peripheral_latency, .. } => {
                shared::with_status(|s| {
                    s.devices[slot].interval_us = conn_interval.as_micros() as u32;
                    s.devices[slot].latency = peripheral_latency;
                });
                shared::log(format_args!(
                    "device {}: interval {} us, latency {}",
                    slot + 1,
                    conn_interval.as_micros(),
                    peripheral_latency
                ));
            }
            _ => {}
        }
    }
}

/// HID-over-GATT host: discover the reports, subscribe, and relay.
async fn relay(slot: usize, client: &GattClient<'_, Ctrl, Pool, 10>) -> Result<(), &'static str> {
    let services = client
        .services_by_uuid(&Uuid::new_short(HID_SERVICE))
        .await
        .map_err(ble_err("service discovery failed"))?;
    let service = services.first().ok_or("not a HID device")?.clone();
    let characteristics = client
        .characteristics::<24>(&service)
        .await
        .map_err(ble_err("characteristic discovery failed"))?;

    let map_handle = characteristics
        .iter()
        .find(|c| c.uuid == Uuid::new_short(REPORT_MAP))
        .ok_or("the device has no report map")?
        .handle;
    let mut map = [0u8; REPORT_MAP_MAX];
    let len = client
        .read_handle(map_handle, &mut map)
        .await
        .map_err(ble_err("could not read the report map"))?;
    let layout = descriptor::parse(&map[..len]);
    if layout.truncated {
        defmt::warn!("device {}: report map has more fields than we keep", slot + 1);
    }

    // Every report is its own characteristic; a descriptor says which
    // report ID and direction it carries.
    let mut inputs: Vec<(u16, u8), 16> = Vec::new();
    let mut led_handle = None;
    let mut hidpp_handle = None;
    for c in characteristics.iter().filter(|c| c.uuid == Uuid::new_short(REPORT)) {
        let Ok(reference) = client
            .descriptor_by_uuid::<[u8], [u8]>(c, &Uuid::new_short(REPORT_REFERENCE))
            .await
        else {
            continue;
        };
        let mut id_and_type = [0u8; 2];
        if client.read_descriptor(&reference, &mut id_and_type).await.is_err() {
            continue;
        }
        let [id, kind] = id_and_type;
        match kind {
            1 => {
                if let Some(cccd) = c.cccd_handle {
                    client
                        .write_handle(cccd, &[1, 0])
                        .await
                        .map_err(ble_err("could not subscribe to a report"))?;
                    let _ = inputs.push((c.handle, id));
                }
            }
            2 => {
                if layout.led_report == Some(id) {
                    led_handle = Some(c.handle);
                }
                if id == RID_HIDPP_LONG && layout.hidpp_long {
                    hidpp_handle = Some(c.handle);
                }
            }
            _ => {}
        }
    }
    if inputs.is_empty() {
        return Err("the device has no input reports");
    }

    let hidpp = hidpp_handle.is_some();
    shared::device_hidpp(slot, hidpp);
    shared::with_status(|s| {
        let d = &mut s.devices[slot];
        d.connected = true;
        (d.reports, d.gaps, d.longest_gap_ms) = (0, 0, 0);
        d.keyboard = layout.has_keyboard;
        d.mouse = layout.has_mouse;
        d.hidpp = hidpp;
    });
    shared::log(format_args!(
        "device {} ready: {} input reports{}{}{}",
        slot + 1,
        inputs.len(),
        if layout.has_keyboard { ", keyboard" } else { "" },
        if layout.has_mouse { ", mouse" } else { "" },
        if hidpp { ", hid++" } else { "" },
    ));
    defmt::info!("device {} ready, {} input reports", slot + 1, inputs.len());
    if hidpp {
        // The device has forgotten its button remaps if it was switched off.
        let _ = BLE_CMD.try_send(BleCmd::Button { slot: slot as u8, op: ButtonOp::Apply });
    }

    while HIDPP_TO_DEVICE[slot].try_receive().is_ok() {}
    let mut notifications = client.listen_all().map_err(ble_err("could not listen for reports"))?;
    loop {
        match select3(notifications.next(), HIDPP_TO_DEVICE[slot].receive(), DEVICE_LEDS[slot].wait()).await {
            Either3::First(n) => {
                let Some((_, id)) = inputs.iter().find(|(handle, _)| *handle == n.handle()) else {
                    continue;
                };
                let data = n.as_ref();
                if *id == RID_HIDPP_LONG && hidpp {
                    let mut msg: Message = [0; HIDPP_LONG_LEN];
                    let len = data.len().min(HIDPP_LONG_LEN);
                    msg[..len].copy_from_slice(&data[..len]);
                    shared::hidpp_from_device(slot, msg);
                } else {
                    shared::input_report(slot, &layout, *id, data);
                }
            }
            Either3::Second(msg) => {
                if let Some(handle) = hidpp_handle {
                    let _ = client.write_handle_without_response(handle, &msg).await;
                }
            }
            Either3::Third(leds) => {
                if let Some(handle) = led_handle {
                    let _ = client.write_handle_without_response(handle, &[leds]).await;
                }
            }
        }
    }
}
