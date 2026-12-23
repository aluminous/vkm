//! Peripheral role: vkm as a Bluetooth LE keyboard/mouse for computers.
//!
//! Each Bluetooth host gets its own long-lived connection. The GATT
//! database mirrors the USB side: keyboard, mouse, consumer control and
//! HID++ reports, plus a serial-style service that carries the console.

use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_futures::join::{join, join_array};
use embassy_futures::select::{select, select4, Either, Either4};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};
use heapless::{String, Vec};
use trouble_host::prelude::*;
use vkm_core::console::SwitchTo;
use vkm_core::hidpp::{Message, Origin};
use vkm_core::report::{Out, BLE_REPORT_MAP, BLE_REPORT_MAP_LEN, HIDPP_LONG_LEN};

use super::{Ctrl, Ctx, Pool};
use crate::console;
use crate::shared::{
    self, Console, BLE_OUT, CONSOLE_CFG, CONSOLE_CFG_OPEN, HIDPP_TO_BLE, MAX_BLE_HOSTS,
};
use crate::store::{Key, PeerRecord, CCCD_MAX};

/// Name computers see when pairing.
const NAME: &str = "VKM Input Device";
/// The name of the dongle's second identity, which only offers set-up.
const SETUP_NAME: &str = "VKM Configurator";
/// The configuration service's UUID as it goes into an advertisement.
const CONFIG_UUID_LE: [u8; 16] = 0x8a1f0001_3c5e_4b7a_9d2e_766b6d636667_u128.to_le_bytes();
/// The configuration stream belongs to the connection that last wrote to
/// it: that one gets the replies. 0 is nobody.
static CONFIG_OWNER: AtomicU32 = AtomicU32::new(0);
static NEXT_SESSION: AtomicU32 = AtomicU32::new(1);

/// How long `host pair` keeps the door open.
const PAIRING_WINDOW_SECS: u64 = 120;
/// Console bytes per notification; fits the smallest ATT MTU.
/// Largest piece of the configuration stream sent in one notification.
const CONFIG_CHUNK: usize = 180;

// The server keeps each connection's subscriptions; its default is room
// for a single connection, which turns every further one away.
#[gatt_server(connections_max = MAX_BLE_HOSTS + 1)]
struct Server {
    hid: HidService,
    // Hosts read these two; the firmware never touches them again.
    _battery: BatteryService,
    _device_info: DeviceInfoService,
    config: ConfigService,
}

#[gatt_service(uuid = service::HUMAN_INTERFACE_DEVICE)]
struct HidService {
    /// bcdHID 1.11, no country code, remote wake + normally connectable.
    #[characteristic(uuid = "2a4a", read, value = [0x11, 0x01, 0x00, 0x03])]
    info: [u8; 4],
    #[characteristic(uuid = "2a4b", read, value = BLE_REPORT_MAP, permissions(encrypted))]
    report_map: [u8; BLE_REPORT_MAP_LEN],
    #[characteristic(uuid = "2a4c", write_without_response)]
    control_point: u8,
    /// 1 = report protocol.
    #[characteristic(uuid = "2a4e", read, write_without_response, value = 1)]
    protocol_mode: u8,

    // Report reference descriptors are [report ID, 1 = input / 2 = output].
    #[descriptor(uuid = "2908", read, value = [1, 1])]
    #[characteristic(uuid = "2a4d", read, notify, permissions(encrypted))]
    keyboard: [u8; 8],
    #[descriptor(uuid = "2908", read, value = [1, 2])]
    #[characteristic(uuid = "2a4d", read, write, write_without_response, permissions(encrypted))]
    keyboard_leds: [u8; 1],
    #[descriptor(uuid = "2908", read, value = [2, 1])]
    #[characteristic(uuid = "2a4d", read, notify, permissions(encrypted))]
    mouse: [u8; 7],
    #[descriptor(uuid = "2908", read, value = [3, 1])]
    #[characteristic(uuid = "2a4d", read, notify, permissions(encrypted))]
    consumer: [u8; 4],
    #[descriptor(uuid = "2908", read, value = [0x11, 1])]
    #[characteristic(uuid = "2a4d", read, notify, permissions(encrypted))]
    hidpp_in: [u8; 19],
    #[descriptor(uuid = "2908", read, value = [0x11, 2])]
    #[characteristic(uuid = "2a4d", read, write, write_without_response, permissions(encrypted))]
    hidpp_out: [u8; 19],
}

#[gatt_service(uuid = service::BATTERY)]
struct BatteryService {
    #[characteristic(uuid = characteristic::BATTERY_LEVEL, read, notify, value = 100)]
    level: u8,
}

#[gatt_service(uuid = service::DEVICE_INFORMATION)]
struct DeviceInfoService {
    /// PnP ID: vendor ID source 2 (USB-IF), VID 0x1209, PID 0x0001, version 0.1.0.
    #[characteristic(uuid = "2a50", read, value = [0x02, 0x09, 0x12, 0x01, 0x00, 0x10, 0x00])]
    pnp_id: [u8; 7],
}

/// The configuration stream (see "Configuration protocol" in the README):
/// bytes written to `rx` are command lines, `tx` notifies the answers.
/// Unlike the console it needs no pairing, so that a phone or browser can
/// configure the dongle without becoming one of its hosts. What it needs
/// instead is described at `session`.
#[gatt_service(uuid = "8a1f0001-3c5e-4b7a-9d2e-766b6d636667")]
struct ConfigService {
    #[characteristic(uuid = "8a1f0002-3c5e-4b7a-9d2e-766b6d636667", write, write_without_response)]
    rx: Vec<u8, CONFIG_CHUNK>,
    #[characteristic(uuid = "8a1f0003-3c5e-4b7a-9d2e-766b6d636667", notify)]
    tx: Vec<u8, CONFIG_CHUNK>,
}

type Advertising<'a> = Mutex<NoopRawMutex, Peripheral<'a, Ctrl, Pool>>;

pub async fn run<'a>(ctx: &'a Ctx<'a>, peripheral: Peripheral<'a, Ctrl, Pool>) -> ! {
    let server = match Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: NAME,
        appearance: &appearance::human_interface_device::GENERIC_HUMAN_INTERFACE_DEVICE,
    })) {
        Ok(server) => server,
        Err(e) => defmt::panic!("GATT server: {}", e),
    };
    super::radio::set_slots(ctx).await;
    let advertising: Advertising<'a> = Mutex::new(peripheral);
    // One worker per host slot, so that many hosts can be connected at
    // once, and one more for a configuration tool that is not a host.
    let mut all = core::mem::MaybeUninit::uninit();
    let all = super::emplace(&mut all, || {
        let workers = [(); MAX_BLE_HOSTS + 1].map(|()| worker(ctx, &server, &advertising));
        join(join_array(workers), pairing_window(ctx))
    });
    all.await.1
}

/// `host pair` opens the door to new hosts for a while.
async fn pairing_window(ctx: &Ctx<'_>) -> ! {
    loop {
        ctx.host_pairing.wait().await;
        shared::with_status(|s| s.host_pairing = true);
        loop {
            match select(Timer::after_secs(PAIRING_WINDOW_SECS), ctx.host_pairing.wait()).await {
                Either::First(()) => break,
                Either::Second(()) => continue, // asked again: start over
            }
        }
        shared::with_status(|s| s.host_pairing = false);
        shared::log(format_args!("host pairing closed"));
    }
}

async fn worker<'a>(ctx: &'a Ctx<'a>, server: &Server<'_>, advertising: &Advertising<'a>) -> ! {
    loop {
        // Holding the lock while advertising means one worker advertises
        // and the others wait their turn.
        let conn = {
            let mut peripheral = advertising.lock().await;
            // A host can connect just as an advertisement is stopped, to
            // start another or because input began. Nobody has taken that
            // connection: the host would be left with a dongle that says
            // nothing, and the dongle would go on looking for it.
            if let Some(stranded) = peripheral.try_accept() {
                Ok(stranded)
            } else {
                // Advertising takes radio time away from the keyboards and
                // mice, so only do it while it can be useful (see
                // `advertising_wanted`).
                let Some(pace) = advertising_wanted() else {
                    drop(peripheral);
                    Timer::after_millis(250).await;
                    continue;
                };
                // While pairing is open the dongle shows itself twice: as the
                // keyboard and mouse that hosts pair with, and under a second
                // address as "VKM Configurator". A phone that is already a
                // host then reaches the configuration service over a link of
                // its own. (Chrome on Android cannot use the service on the
                // link that Android's own keyboard handling is using.)
                let pairing = shared::read_status(|s| s.host_pairing);
                // Start over when there is no more need, when input starts or
                // stops, which changes how often, or when the pairing window
                // opens or closes, which changes what is shown.
                let changed = async {
                    while advertising_wanted() == Some(pace) && shared::read_status(|s| s.host_pairing) == pairing {
                        Timer::after_millis(100).await;
                    }
                };
                match select(advertise(&mut peripheral, ctx.stack, pairing, ctx.setup_addr, pace), changed).await {
                    Either::First(conn) => conn,
                    Either::Second(()) => continue,
                }
            }
        };
        match conn {
            Ok(conn) => serve(ctx, server, conn).await,
            Err(e) => {
                defmt::warn!("advertising failed: {}", defmt::Debug2Format(&e));
                shared::trace(format_args!("advertising failed: {:?}", e));
                Timer::after_secs(1).await;
            }
        }
    }
}

/// Looks after a connection until it ends.
async fn serve<'a>(ctx: &'a Ctx<'a>, server: &Server<'_>, conn: Connection<'a, Pool>) {
    match conn.with_attribute_server(server) {
        Ok(conn) => {
            // Only the set-up identity has an address of its own.
            let setup = conn.raw().local_address().is_some();
            session(ctx, server, &conn, setup).await
        }
        Err(e) => {
            defmt::warn!("gatt attach failed: {}", e);
            shared::trace(format_args!("connection dropped: no room in the GATT server"));
        }
    }
}

/// How often the dongle shows itself to hosts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pace {
    /// Nothing is disturbed by it.
    Quick,
    /// A keyboard or mouse is sending input to a host: each advertisement
    /// can cost it a turn on the radio, so leave most of the time to it.
    Slow,
}

impl Pace {
    fn interval(self) -> Duration {
        match self {
            Pace::Quick => Duration::from_millis(160),
            // One of the intervals Apple recommends to accessories. Hosts
            // look for known devices in short windows, so finding the dongle
            // at this pace can take them several seconds.
            Pace::Slow => Duration::from_micros(417_500),
        }
    }
}

/// Whether to advertise, and how often. The dongle advertises while pairing
/// is open or a paired host is away. It does so slowly while a keyboard or
/// mouse is sending input that has somewhere to go: smooth input comes
/// before reconnecting hosts. It does not stop then, or a host that comes
/// back while another one is in constant use would stay away for as long.
fn advertising_wanted() -> Option<Pace> {
    let (pairing, away) = shared::read_status(|s| (s.host_pairing, s.hosts.iter().any(|h| h.paired && !h.connected && !h.disabled)));
    if pairing || (away && (shared::input_quiet() || !shared::target_ready(shared::active_target()))) {
        Some(Pace::Quick)
    } else {
        away.then_some(Pace::Slow)
    }
}

/// Advertises until something connects: as the keyboard and mouse, and
/// with `with_setup` also as the set-up identity.
async fn advertise<'a>(
    peripheral: &mut Peripheral<'a, Ctrl, Pool>,
    stack: &Stack<'_, Ctrl, Pool>,
    with_setup: bool,
    setup_addr: BdAddr,
    pace: Pace,
) -> Result<Connection<'a, Pool>, BleHostError<nrf_sdc::Error>> {
    let mut hid = [0u8; 31];
    let hid_len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteServiceUuids16(&[service::HUMAN_INTERFACE_DEVICE.to_le_bytes()]),
            // Appearance: generic HID (0x03C0)
            AdStructure::Unknown { ty: 0x19, data: &[0xC0, 0x03] },
            AdStructure::CompleteLocalName(NAME.as_bytes()),
        ],
        &mut hid,
    )?;
    let mut setup = [0u8; 31];
    let setup_len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteServiceUuids128(&[CONFIG_UUID_LE]),
        ],
        &mut setup,
    )?;
    let mut setup_scan = [0u8; 31];
    let setup_scan_len =
        AdStructure::encode_slice(&[AdStructure::CompleteLocalName(SETUP_NAME.as_bytes())], &mut setup_scan)?;
    let params = AdvertisementParameters {
        interval_min: pace.interval(),
        interval_max: pace.interval(),
        ..Default::default()
    };
    // Both use the old packet format, which every host understands.
    let sets = [
        AdvertisementSet {
            params,
            data: Advertisement::ConnectableScannableUndirected {
                adv_data: &hid[..hid_len],
                scan_data: &[],
            },
            address: None,
        },
        AdvertisementSet {
            params,
            data: Advertisement::ConnectableScannableUndirected {
                adv_data: &setup[..setup_len],
                scan_data: &setup_scan[..setup_scan_len],
            },
            address: Some(setup_addr),
        },
    ];
    let count = if with_setup { 2 } else { 1 };
    // A connection stops only the identity it was made to. Stop the other
    // one too, or the controller refuses to set them up again.
    let _ = stack.command(bt_hci::cmd::le::LeSetExtAdvEnable::new(false, &[])).await;
    let mut handles = AdvertisementSet::handles(&sets);
    let advertiser = peripheral.advertise_ext(&sets[..count], &mut handles[..count]).await?;
    Ok(advertiser.accept().await?)
}

/// Which host slot a connection belongs to, by its bonded identity.
fn find_slot(ctx: &Ctx<'_>, conn: &Connection<'_, Pool>) -> Option<usize> {
    let identity = conn.peer_identity();
    let peers = ctx.peers.borrow();
    peers
        .hosts
        .iter()
        .position(|r| r.as_ref().is_some_and(|r| r.bond.identity.match_identity(&identity)))
}

async fn session(ctx: &Ctx<'_>, server: &Server<'_>, conn: &GattConnection<'_, '_, Pool>, setup: bool) {
    let raw = conn.raw();
    // On the set-up identity nobody is a host, whoever they are elsewhere.
    let known = if setup { None } else { find_slot(ctx, raw) };
    let pairing_open = shared::read_status(|s| s.host_pairing);
    shared::trace(format_args!(
        "connected {} known={:?} pairing_open={} setup={}",
        shared::Addr(&raw.peer_address().addr.into_inner()),
        known,
        pairing_open,
        setup
    ));
    if known.is_none() && !pairing_open && !setup {
        // A stranger, and nobody asked for pairing.
        defmt::info!("rejecting unknown host");
        raw.disconnect();
        while !matches!(conn.next().await, GattConnectionEvent::Disconnected { .. }) {}
        return;
    }
    if let Some(slot) = known.filter(|slot| shared::read_status(|s| s.hosts[*slot].disabled)) {
        if !pairing_open {
            defmt::info!("rejecting a disabled host");
            raw.disconnect();
            while !matches!(conn.next().await, GattConnectionEvent::Disconnected { .. }) {}
            return;
        }
        // Somebody opened pairing and this host came: whoever it was has
        // forgotten that it was only disabled, and wants it to work.
        super::enable_host(ctx, slot, true).await;
        shared::announce(format_args!("host ble{} connected while pairing was open: enabled again", slot + 1));
    }
    // A known host may pair afresh while pairing is open: it is how a host
    // that has forgotten the dongle gets back in.
    let _ = raw.set_bondable(!setup && (known.is_none() || pairing_open));
    if let Some(slot) = known {
        ctx.host_kick[slot].reset();
        // Restore the notifications this host had switched on.
        let saved = ctx.peers.borrow().hosts[slot].as_ref().map(|r| r.cccd.clone());
        if let Some(view) = saved.as_ref().and_then(|raw| ClientAttTableView::try_from_raw(raw).ok()) {
            server.set_client_att_table(raw, &view);
        }
        if !server.hid.keyboard.should_notify(conn) && !server.hid.mouse.should_notify(conn) {
            assume_subscribed(server, raw);
        }
    }

    // Set once the link is encrypted and the host has a slot.
    let slot: Cell<Option<usize>> = Cell::new(None);
    let ready: Signal<NoopRawMutex, usize> = Signal::new();
    // Set when this connection starts using the configuration stream.
    let config_id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    // When this host last asked for or wrote something, in ms since boot.
    let talked: Cell<Option<u32>> = Cell::new(None);

    let kicked = async {
        match known {
            Some(slot) => ctx.host_kick[slot].wait().await,
            None => core::future::pending().await,
        }
    };
    let ended = select(
        select4(
            events(ctx, server, conn, known, setup, &slot, &ready, config_id, &talked),
            outputs(server, conn, &ready),
            kicked,
            timing(ctx, server, conn, &slot, &talked),
        ),
        config_output(server, conn, config_id),
    )
    .await;
    if let Either::First(Either4::Third(())) = ended {
        raw.disconnect();
    }
    if CONFIG_OWNER.compare_exchange(config_id, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        CONSOLE_CFG_OPEN.store(false, Ordering::Relaxed);
    }

    if let Some(slot) = slot.get() {
        shared::with_status(|s| {
            s.hosts[slot].connected = false;
            (s.hosts[slot].interval_us, s.hosts[slot].latency) = (0, 0);
        });
        shared::target_lost(slot as u8 + 1);
        shared::log(format_args!("host ble{} disconnected", slot + 1));
    }
}

/// The link every host is asked for: short turns, and leave to skip up to
/// 30 of them in a row. Inside what Apple and Windows accept from
/// accessories.
fn link_params() -> RequestedConnParams {
    RequestedConnParams {
        min_connection_interval: Duration::from_micros(11_250),
        max_connection_interval: Duration::from_micros(15_000),
        max_latency: 30,
        supervision_timeout: Duration::from_secs(5),
        ..Default::default()
    }
}

/// The controller's "peripheral latency mode": make use of the agreed
/// latency, or listen at every turn regardless.
const LATENCY_ENABLE: u8 = 0;
const LATENCY_DISABLE: u8 = 1;

/// Follows what a host link is being used for.
///
/// A host that is waiting should cost the keyboards and mice as little
/// radio time as possible, so the dongle skips most of its turns on that
/// link. Skipping is the dongle's own choice from turn to turn: the moment
/// the host starts receiving input, or asks us something, the dongle just
/// stops skipping. Nothing has to be agreed with the host at that point,
/// so a switch takes effect at once.
async fn timing(
    ctx: &Ctx<'_>,
    server: &Server<'_>,
    gatt: &GattConnection<'_, '_, Pool>,
    slot: &Cell<Option<usize>>,
    talked: &Cell<Option<u32>>,
) {
    let conn = gatt.raw();
    // A host that is reading our services or using the configuration
    // stream gets full attention until it has been quiet this long: with
    // skipped turns every question it asks would take up to half a second.
    const TALKING_MS: u32 = 8000;
    // A host that has just connected is still reading our services.
    const SETTLE_TICKS: u32 = 50;
    let mut skipping = None;
    let mut asked = false;
    let mut connected = 0;
    loop {
        Timer::after_millis(100).await;
        let Some(slot) = slot.get() else { continue };
        if connected == 0 {
            shared::with_status(|s| s.hosts[slot].handle = conn.handle().raw());
        }
        connected += 1;
        // Input for a host that has not asked for it goes nowhere.
        let listens = (server.hid.keyboard.should_notify(gatt), server.hid.mouse.should_notify(gatt));
        shared::with_status(|s| s.hosts[slot].listens = listens);
        let now = embassy_time::Instant::now().as_millis() as u32;
        let talking = talked.get().is_some_and(|at| now.wrapping_sub(at) < TALKING_MS);
        let skip = !(talking || connected < SETTLE_TICKS || shared::active_target() == slot as u8 + 1);
        if skipping != Some(skip) {
            let mode = if skip { LATENCY_ENABLE } else { LATENCY_DISABLE };
            let cmd = nrf_sdc::vendor::NordicPeripheralLatencyModeSet::new(
                nrf_sdc::vendor::NordicPeripheralLatencyModeSetParams { handle: conn.handle(), mode },
            );
            if ctx.stack.command(cmd).await.is_err() {
                shared::log(format_args!("host ble{}: could not change link attention", slot + 1));
            }
            skipping = Some(skip);
        }
        if !asked && connected >= SETTLE_TICKS {
            asked = true;
            if let Err(e) = conn.update_connection_params(ctx.stack, &link_params()).await {
                defmt::warn!("host timing request failed: {}", defmt::Debug2Format(&e));
                shared::log(format_args!("host ble{}: timing request failed", slot + 1));
            }
        }
    }
}

/// The host is encrypted and identified: start sending it input.
fn host_ready(slot: usize, current: &Cell<Option<usize>>, ready: &Signal<NoopRawMutex, usize>) {
    if current.replace(Some(slot)).is_some() {
        return;
    }
    while BLE_OUT[slot].try_receive().is_ok() {}
    while HIDPP_TO_BLE[slot].try_receive().is_ok() {}
    shared::with_status(|s| s.hosts[slot].connected = true);
    ready.signal(slot);
    shared::log(format_args!("host ble{} connected", slot + 1));
    // If nothing else is listening, this host gets the input.
    if !shared::target_ready(shared::active_target()) {
        let _ = shared::switch(SwitchTo::Ble(slot as u8));
    }
}

async fn events(
    ctx: &Ctx<'_>,
    server: &Server<'_>,
    conn: &GattConnection<'_, '_, Pool>,
    known: Option<usize>,
    setup: bool,
    slot: &Cell<Option<usize>>,
    ready: &Signal<NoopRawMutex, usize>,
    config_id: u32,
    talked: &Cell<Option<u32>>,
) {
    let raw = conn.raw();
    // Whoever connects while pairing is open may use the configuration stream.
    let pairing_open = setup || shared::read_status(|s| s.host_pairing);
    let mut config_line: String<{ vkm_core::console::LINE_MAX }> = String::new();
    // The host wrote something, possibly its subscriptions, and they have
    // not been stored. It may do so before it is paired and has a slot.
    let mut unsaved = false;
    loop {
        let event = conn.next().await;
        match event {
            GattConnectionEvent::Disconnected { reason } => {
                shared::trace(format_args!("disconnected known={:?} reason={:?}", known, reason));
                return;
            }
            GattConnectionEvent::Encrypted { .. } => {
                shared::trace(format_args!("encrypted known={:?}", known));
                if let Some(known) = known {
                    host_ready(known, slot, ready);
                }
            }
            GattConnectionEvent::PairingComplete { bond, .. } => match ({
                shared::trace(format_args!("pairing complete, bonded={}", bond.is_some()));
                known
            }, bond) {
                (Some(known), Some(bond)) => {
                    // The host had forgotten us and paired again: keep its new keys.
                    let record = {
                        let mut peers = ctx.peers.borrow_mut();
                        peers.hosts[known].as_mut().map(|r| {
                            r.bond = bond;
                            r.cccd = Vec::new();
                            r.clone()
                        })
                    };
                    if let Some(record) = record {
                        ctx.store.lock().await.save_peer(Key::Host(known), &record).await;
                        shared::announce(format_args!("host ble{} paired again", known + 1));
                    }
                    host_ready(known, slot, ready);
                }
                (Some(known), None) => host_ready(known, slot, ready),
                (None, _) if setup => {
                    // The set-up identity is not a keyboard to pair with.
                    raw.disconnect();
                }
                (None, Some(bond)) => {
                    let free = ctx.peers.borrow().hosts.iter().position(|r| r.is_none());
                    let free = match free {
                        Some(free) => free,
                        None => {
                            // Full: the host that has gone unused the
                            // longest makes room.
                            let oldest = shared::least_recent_host();
                            super::forget_host(ctx, oldest).await;
                            shared::announce(format_args!(
                                "host slots full: forgot ble{}, the one unused the longest",
                                oldest + 1
                            ));
                            // Let its connection close before the slot is reused.
                            for _ in 0..100 {
                                if !shared::read_status(|s| s.hosts[oldest].connected) {
                                    break;
                                }
                                Timer::after_millis(20).await;
                            }
                            oldest
                        }
                    };
                    let record = PeerRecord {
                        addr: raw.peer_address(),
                        name: Default::default(),
                        cccd: Vec::new(),
                        bond,
                    };
                    ctx.store.lock().await.save_peer(Key::Host(free), &record).await;
                    shared::with_status(|s| {
                        s.hosts[free].paired = true;
                        s.hosts[free].addr = record.bond.identity.addr.addr.into_inner();
                    });
                    ctx.peers.borrow_mut().hosts[free] = Some(record);
                    ctx.host_kick[free].reset();
                    shared::announce(format_args!("paired a new host as ble{}", free + 1));
                    host_ready(free, slot, ready);
                }
                (None, None) => {
                    // Encrypted but not bonded: it would have to pair again
                    // on every connection, so it is not treated as a host.
                    shared::announce(format_args!("a host paired without bonding - ignored"));
                    raw.disconnect();
                }
            },
            GattConnectionEvent::PairingFailed(e) => {
                defmt::warn!("host pairing failed: {}", e);
                shared::trace(format_args!("pairing failed: {:?}", e));
                shared::log(format_args!("host pairing failed"));
            }
            GattConnectionEvent::BondLost => {
                if let Some(known) = known {
                    shared::announce(format_args!(
                        "host ble{} no longer has our pairing: 'host forget {}' and pair it again",
                        known + 1,
                        known + 1
                    ));
                }
            }
            GattConnectionEvent::PassKeyDisplay(key) => {
                shared::announce(format_args!("pairing passkey: {}", key));
            }
            GattConnectionEvent::PassKeyConfirm(_) => {
                let _ = conn.pass_key_confirm();
            }
            GattConnectionEvent::RequestConnectionParams(request) => {
                let _ = request.accept(None, ctx.stack).await;
            }
            GattConnectionEvent::ConnectionParamsUpdated { conn_interval, peripheral_latency, .. } => {
                if let Some(slot) = slot.get() {
                    shared::with_status(|s| {
                        s.hosts[slot].interval_us = conn_interval.as_micros() as u32;
                        s.hosts[slot].latency = peripheral_latency;
                    });
                    shared::log(format_args!(
                        "host ble{}: interval {} us, latency {}",
                        slot + 1,
                        conn_interval.as_micros(),
                        peripheral_latency
                    ));
                }
            }
            GattConnectionEvent::Gatt { event } => {
                talked.set(Some(embassy_time::Instant::now().as_millis() as u32));
                // A known host that is talking to us over an encrypted link
                // is ready, even if the encryption event was missed.
                if let (Some(known), None, Ok(level)) = (known, slot.get(), raw.security_level()) {
                    if level.encrypted() {
                        host_ready(known, slot, ready);
                    }
                }
                if let GattEvent::Write(write) = &event {
                    unsaved = true;
                    let handle = write.handle();
                    write.with_data(|_, data| {
                        if handle == server.hid.keyboard_leds.handle {
                            if let (Some(slot), Some(leds)) = (slot.get(), data.first()) {
                                shared::host_leds(slot as u8 + 1, *leds);
                            }
                        } else if handle == server.hid.hidpp_out.handle {
                            if let (Some(slot), true) = (slot.get(), data.len() <= HIDPP_LONG_LEN) {
                                let mut msg: Message = [0; HIDPP_LONG_LEN];
                                msg[..data.len()].copy_from_slice(data);
                                shared::hidpp_from_host(Origin::Host(slot as u8 + 1), msg);
                            }
                        } else if handle == server.config.rx.handle && (slot.get().is_some() || pairing_open) {
                            // From a host, or from a stranger who was let
                            // in because pairing is open (see `session`).
                            if CONFIG_OWNER.swap(config_id, Ordering::Relaxed) != config_id {
                                shared::trace(format_args!("configuration stream opened"));
                                let mut stale = [0u8; 64];
                                while CONSOLE_CFG.try_read(&mut stale).is_ok() {}
                                CONSOLE_CFG_OPEN.store(true, Ordering::Relaxed);
                            }
                            for byte in data {
                                match *byte {
                                    b'\r' | b'\n' => {
                                        if !config_line.is_empty() {
                                            console::execute(Console::Config, &config_line);
                                            config_line.clear();
                                        }
                                    }
                                    byte if byte.is_ascii() && !byte.is_ascii_control() => {
                                        let _ = config_line.push(byte as char);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    });
                }
                match event.accept() {
                    Ok(reply) => {
                        reply.send().await;
                    }
                    Err(e) => {
                        defmt::warn!("gatt reply failed: {}", e);
                    }
                }
            }
            _ => {}
        }
        // A write may have switched notifications on or off: remember that
        // for the next time this host connects.
        if let (true, Some(slot)) = (unsaved, slot.get()) {
            unsaved = false;
            save_subscriptions(ctx, server, raw, slot).await;
        }
    }
}

/// For a paired host without a subscription to any input on record. Hosts ask
/// for input once, when they pair, and rely on us to remember it. If power was
/// lost before that reached flash, the host would stay connected and silent
/// until it is paired again. Input is the only reason to pair with us, so take
/// it that the host wants it.
fn assume_subscribed(server: &Server<'_>, conn: &Connection<'_, Pool>) {
    let Some(mut table) = server.get_client_att_table(conn) else {
        return;
    };
    let hid = &server.hid;
    for cccd in [hid.keyboard.cccd_handle, hid.mouse.cccd_handle, hid.consumer.cccd_handle, hid.hidpp_in.cccd_handle] {
        if let Some(cccd) = cccd {
            let _ = table.write(cccd, 0, &[1, 0]);
        }
    }
    server.set_client_att_table(conn, &table.view());
    shared::trace(format_args!("no subscriptions on record: assuming input is wanted"));
}

async fn save_subscriptions(ctx: &Ctx<'_>, server: &Server<'_>, conn: &Connection<'_, Pool>, slot: usize) {
    let Some(table) = server.get_client_att_table(conn) else {
        return;
    };
    let Ok(now) = Vec::<u8, CCCD_MAX>::from_slice(table.raw()) else {
        return;
    };
    let changed = {
        let mut peers = ctx.peers.borrow_mut();
        match peers.hosts[slot].as_mut() {
            Some(record) if record.cccd != now => {
                record.cccd = now;
                Some(record.clone())
            }
            _ => None,
        }
    };
    if let Some(record) = changed {
        ctx.store.lock().await.save_peer(Key::Host(slot), &record).await;
    }
}

/// Sends input reports and HID++ messages to this host.
async fn outputs(server: &Server<'_>, conn: &GattConnection<'_, '_, Pool>, ready: &Signal<NoopRawMutex, usize>) {
    let slot = ready.wait().await;
    let hid = &server.hid;
    loop {
        // A failed notification means the link is going down; `events`
        // will see the disconnect.
        match select(BLE_OUT[slot].receive(), HIDPP_TO_BLE[slot].receive()).await {
            Either::First(Out::Keyboard(k)) => {
                let _ = hid.keyboard.notify(conn, &k.to_bytes(), true).await;
            }
            Either::First(Out::Mouse(m)) => {
                let _ = hid.mouse.notify(conn, &m.to_bytes(), true).await;
            }
            Either::First(Out::Consumer(c)) => {
                let _ = hid.consumer.notify(conn, &c.to_bytes(), true).await;
            }
            Either::Second(msg) => {
                let _ = hid.hidpp_in.notify(conn, &msg, true).await;
            }
        }
    }
}

/// Sends the configuration stream to the connection that is using it.
async fn config_output(server: &Server<'_>, conn: &GattConnection<'_, '_, Pool>, id: u32) {
    let mut buf = [0u8; CONFIG_CHUNK];
    loop {
        if CONFIG_OWNER.load(Ordering::Relaxed) != id {
            Timer::after_millis(100).await;
            continue;
        }
        // A notification carries three bytes less than the link's packet size.
        let room = (conn.raw().att_mtu() as usize).saturating_sub(3).clamp(20, CONFIG_CHUNK);
        // Never wait inside a read: another connection may take the stream
        // over meanwhile, and its replies would end up here.
        let Ok(n) = CONSOLE_CFG.try_read(&mut buf[..room]) else {
            Timer::after_millis(10).await;
            continue;
        };
        if let Ok(chunk) = Vec::<u8, CONFIG_CHUNK>::from_slice(&buf[..n]) {
            let _ = server.config.tx.notify(conn, &chunk, false).await;
        }
    }
}

