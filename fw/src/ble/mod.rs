//! Bluetooth LE: one stack playing both roles at once.
//!
//! * **Central** (`central.rs`): connects to the paired keyboards and mice,
//!   reads their HID report maps and relays their input reports.
//! * **Peripheral** (`peripheral.rs`): appears to computers as a HID
//!   keyboard/mouse, so input can be sent to them.
//!
//! Every connection, on both sides, stays up all the time. Switching hosts
//! only changes where reports are routed, which is why it is instant.

use core::cell::{Cell, RefCell};
use core::sync::atomic::Ordering;

use embassy_futures::join::{join, join5};
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::Timer;
use static_cell::StaticCell;
use trouble_host::prelude::*;
use vkm_core::awake::{AwakeMode, AwakeWith};
use vkm_core::console::CONTROL_SWITCH;
use vkm_core::hotkey::{Does, Hotkey, Trigger, MAX_HOTKEYS};

use crate::awake;
use crate::classic;
use crate::platform;
use crate::shared::{self, BleCmd, BLE_CMD, MAX_BLE_HOSTS, MAX_DEVICES};
use crate::store::{Awake, ButtonMaps, Hotkeys, Key, PeerRecord, Radio, RecentOrder, Store};

mod buttons;
mod central;
mod peripheral;
pub mod radio;

pub type Ctrl = platform::Controller;
pub type Pool = DefaultPacketPool;

/// Simultaneous connections: every input device plus every Bluetooth host.
/// One more link is kept for a configuration tool that is not a host.
pub const CONNS: usize = MAX_DEVICES + MAX_BLE_HOSTS + 1;
const L2CAP_CHANNELS: usize = CONNS * 3;
const BONDS: usize = CONNS + 1;

#[derive(Default)]
pub struct Peers {
    pub devices: [Option<PeerRecord>; MAX_DEVICES],
    pub hosts: [Option<PeerRecord>; MAX_BLE_HOSTS],
}

pub struct Ctx<'a> {
    pub stack: &'a Stack<'static, Ctrl, Pool>,
    pub store: Mutex<NoopRawMutex, Store>,
    pub peers: RefCell<Peers>,
    /// Button remaps to send to each device when it connects.
    pub buttons: RefCell<[ButtonMaps; MAX_DEVICES]>,
    /// Input slots that currently have a connection (or a pairing attempt).
    pub device_busy: [Cell<bool>; MAX_DEVICES],
    /// Ask a session to drop its connection (the pairing was removed).
    pub device_kick: [Signal<NoopRawMutex, ()>; MAX_DEVICES],
    pub host_kick: [Signal<NoopRawMutex, ()>; MAX_BLE_HOSTS],
    pub central_cmd: Channel<NoopRawMutex, central::Cmd, 4>,
    pub host_pairing: Signal<NoopRawMutex, ()>,
    /// The address of the set-up identity.
    pub setup_addr: BdAddr,
}

pub async fn run(controller: Ctrl, store: Store, address: Address) -> ! {
    static RESOURCES: StaticCell<HostResources<Pool, CONNS, L2CAP_CHANNELS, 2, BONDS>> = StaticCell::new();
    let mut stack = core::mem::MaybeUninit::uninit();
    let stack = emplace(&mut stack, || {
        trouble_host::new(controller, RESOURCES.init(HostResources::new()))
            .set_random_address(address)
            .set_io_capabilities(IoCapabilities::NoInputNoOutput)
            .build()
    });
    let stack = &*stack;

    // The dongle's second identity (see `peripheral`) is a relative of
    // the main address.
    let setup_addr = {
        let mut setup = address.addr.into_inner();
        setup[0] ^= 0x01;
        BdAddr::new(setup)
    };

    let mut ctx = core::mem::MaybeUninit::uninit();
    let ctx = emplace(&mut ctx, || Ctx {
        stack,
        store: Mutex::new(store),
        peers: RefCell::new(Peers::default()),
        buttons: RefCell::new(Default::default()),
        device_busy: [const { Cell::new(false) }; MAX_DEVICES],
        device_kick: [const { Signal::new() }; MAX_DEVICES],
        host_kick: [const { Signal::new() }; MAX_BLE_HOSTS],
        central_cmd: Channel::new(),
        host_pairing: Signal::new(),
        setup_addr,
    });
    let ctx = &*ctx;

    // Restore pairings and settings.
    {
        let mut store = ctx.store.lock().await;
        for slot in 0..MAX_DEVICES {
            let maps = store.buttons(Key::Buttons(slot)).await;
            ctx.buttons.borrow_mut()[slot] = maps;
            if let Some(record) = store.peer(Key::Device(slot)).await {
                if stack.add_bond_information(record.bond.clone()).is_err() {
                    defmt::warn!("could not restore the pairing of device {}", slot + 1);
                }
                shared::with_status(|s| {
                    let d = &mut s.devices[slot];
                    d.paired = true;
                    d.name = record.name.clone();
                    d.addr = record.addr.addr.into_inner();
                });
                ctx.peers.borrow_mut().devices[slot] = Some(record);
            } else if let (true, Some(record)) = (classic::AVAILABLE, store.classic(Key::Classic(slot)).await) {
                // The slot is the Classic host's: the central leaves it alone.
                classic::restore(slot, &record);
                ctx.device_busy[slot].set(true);
                shared::with_status(|s| {
                    let d = &mut s.devices[slot];
                    d.paired = true;
                    d.classic = true;
                    d.name = record.name.clone();
                    d.addr = record.addr;
                });
            }
        }
        for slot in 0..MAX_BLE_HOSTS {
            if let Some(record) = store.peer(Key::Host(slot)).await {
                if stack.add_bond_information(record.bond.clone()).is_err() {
                    defmt::warn!("could not restore the pairing of host {}", slot + 1);
                }
                shared::with_status(|s| {
                    s.hosts[slot].paired = true;
                    s.hosts[slot].addr = record.bond.identity.addr.addr.into_inner();
                });
                ctx.peers.borrow_mut().hosts[slot] = Some(record);
            }
        }
        if let Some(awake) = store.awake().await {
            awake::set_mode(AwakeMode::from_index(awake.last_mode));
            awake::set_mode(AwakeMode::from_index(awake.mode));
            awake::set_seconds(awake.seconds);
        }
        if let Some(input) = store.byte(Key::AwakeInput).await {
            awake::set_with(AwakeWith::from_byte(input));
        }
        if let Some(hosts) = store.byte(Key::AwakeHosts).await {
            awake::set_hosts(hosts);
        }
        if let Some(off) = store.byte(Key::HostsOff).await {
            shared::with_status(|s| {
                for (slot, host) in s.hosts.iter_mut().enumerate() {
                    host.disabled = host.paired && off & (1 << slot) != 0;
                }
            });
        }
        if let Some(radio) = store.radio().await {
            radio::SLOT_US.store(radio.slot_us.clamp(1250, 7500), Ordering::Relaxed);
            radio::RHYTHM.store(radio.rhythm, Ordering::Relaxed);
        }
        restore_hotkeys(ctx, &mut store).await;
        if let Some(recent) = store.recent().await {
            shared::set_recent_order(recent.order);
        }
    }

    let mut runner = stack.runner();
    let handler = central::ScanHandler;
    let host = async {
        loop {
            if let Err(e) = runner.run_with_handler(&handler).await {
                defmt::error!("ble host stopped: {}", defmt::Debug2Format(&e));
                Timer::after_millis(100).await;
            }
        }
    };

    let mut all = core::mem::MaybeUninit::uninit();
    let all = emplace(&mut all, || {
        let tasks = join5(
            host,
            central::run(ctx, stack.central()),
            peripheral::run(ctx, stack.peripheral()),
            control(ctx),
            save_recent(ctx),
        );
        join(tasks, radio::measure(ctx))
    });
    all.await.1
}

/// Builds a large future where it will stay.
///
/// Written out in the async function that awaits it, a future of tens of
/// kilobytes is first assembled on the stack, and the room for that is
/// taken from the stack on every later poll of that function too. Two such
/// functions nested used up nearly all of it. Here the room is only needed
/// during this one call.
///
/// The slot must be a local of the calling async function, so that it does
/// not move afterwards. The future is never dropped; the callers run for
/// as long as the firmware does.
#[inline(never)]
pub(crate) fn emplace<F>(slot: &mut core::mem::MaybeUninit<F>, make: impl FnOnce() -> F) -> core::pin::Pin<&mut F> {
    // SAFETY: see above - the slot stays where it is.
    unsafe { core::pin::Pin::new_unchecked(slot.write(make())) }
}

/// Loads the hotkeys. Earlier firmware had one switch key, and buttons that
/// switched hosts by themselves: both become hotkeys.
async fn restore_hotkeys(ctx: &Ctx<'_>, store: &mut Store) {
    let mut changed = false;
    match store.hotkeys().await {
        Some(stored) => {
            for (slot, trigger, does) in &stored.keys {
                if let (Some(trigger), Some(does), true) =
                    (Trigger::from_bytes(trigger), Does::from_byte(*does), (*slot as usize) < MAX_HOTKEYS)
                {
                    shared::set_hotkey(*slot as usize, Some(Hotkey { trigger, does }));
                }
            }
        }
        None => {
            if let Some(trigger) = Trigger::from_old_bytes(store.settings().await.trigger) {
                changed |= shared::add_switch_hotkey(trigger);
            }
        }
    }
    for slot in 0..MAX_DEVICES {
        let mut maps = ctx.buttons.borrow()[slot].clone();
        let mut converted = false;
        while let Some(i) = maps.maps.iter().position(|(_, target)| *target == CONTROL_SWITCH) {
            maps.maps[i].1 = buttons::free_output(ctx, slot, &maps);
            changed |= shared::add_switch_hotkey(Trigger::control(slot as u8, maps.maps[i].0));
            converted = true;
        }
        if converted {
            // The hotkeys first: if power fails in between, this is done again.
            store.save_hotkeys(&hotkeys_record()).await;
            changed = false;
            store.save_buttons(Key::Buttons(slot), &maps).await;
            ctx.buttons.borrow_mut()[slot] = maps;
        }
    }
    if changed {
        store.save_hotkeys(&hotkeys_record()).await;
    }
}

fn hotkeys_record() -> Hotkeys {
    Hotkeys {
        keys: shared::hotkeys().iter().map(|(n, h)| (*n as u8, h.trigger.to_bytes(), h.does.to_byte())).collect(),
    }
}

pub async fn save_hotkeys(ctx: &Ctx<'_>) {
    ctx.store.lock().await.save_hotkeys(&hotkeys_record()).await;
}

async fn save_radio(ctx: &Ctx<'_>) {
    let radio = Radio {
        slot_us: radio::SLOT_US.load(Ordering::Relaxed),
        rhythm: radio::RHYTHM.load(Ordering::Relaxed),
    };
    ctx.store.lock().await.save_radio(&radio).await;
}

/// Writes the settings that changed to flash.
async fn save_changed(ctx: &Ctx<'_>) {
    if shared::HOTKEYS_CHANGED.swap(false, Ordering::Relaxed) {
        save_hotkeys(ctx).await;
    }
    if shared::AWAKE_CHANGED.swap(false, Ordering::Relaxed) {
        let awake = Awake {
            mode: awake::mode() as u8,
            last_mode: awake::last_mode() as u8,
            seconds: awake::seconds(),
        };
        let mut store = ctx.store.lock().await;
        store.save_awake(&awake).await;
        store.save_byte(Key::AwakeInput, awake::with().to_byte()).await;
        store.save_byte(Key::AwakeHosts, awake::hosts()).await;
    }
    if shared::RADIO_CHANGED.swap(false, Ordering::Relaxed) {
        save_radio(ctx).await;
    }
}

/// Remembers the order in which hosts were used, so that "least recently
/// used" still means something after a restart. Saved a few seconds after
/// the last switch: a flash write takes radio time, and switches come in runs.
async fn save_recent(ctx: &Ctx<'_>) -> ! {
    let mut saved = shared::recent_order();
    loop {
        shared::RECENT_CHANGED.wait().await;
        while let Either::Second(()) = select(Timer::after_secs(5), shared::RECENT_CHANGED.wait()).await {}
        let order = shared::recent_order();
        if order != saved {
            ctx.store.lock().await.save_recent(&RecentOrder { order }).await;
            saved = order;
        }
    }
}

/// Turn a paired host away from now on (and drop its connection), or let it
/// back in. False if nothing changed.
pub async fn enable_host(ctx: &Ctx<'_>, slot: usize, on: bool) -> bool {
    let changed = shared::with_status(|s| {
        let host = &mut s.hosts[slot];
        host.paired && core::mem::replace(&mut host.disabled, !on) == on
    });
    if changed {
        save_hosts_off(ctx).await;
        if !on {
            ctx.host_kick[slot].signal(());
        }
    }
    changed
}

async fn save_hosts_off(ctx: &Ctx<'_>) {
    let off = shared::read_status(|s| {
        s.hosts.iter().enumerate().fold(0u8, |off, (slot, h)| off | ((h.disabled as u8) << slot))
    });
    ctx.store.lock().await.save_byte(Key::HostsOff, off).await;
}

/// Remove a paired Bluetooth host and drop its connection.
pub async fn forget_host(ctx: &Ctx<'_>, slot: usize) -> bool {
    let record = ctx.peers.borrow_mut().hosts[slot].take();
    let Some(record) = record else {
        return false;
    };
    let _ = ctx.stack.remove_bond_information(record.bond.identity);
    ctx.store.lock().await.remove(Key::Host(slot)).await;
    let was_disabled = shared::with_status(|s| {
        s.hosts[slot].paired = false;
        s.hosts[slot].addr = [0; 6];
        core::mem::replace(&mut s.hosts[slot].disabled, false)
    });
    if was_disabled {
        save_hosts_off(ctx).await;
    }
    ctx.host_kick[slot].signal(());
    true
}

/// Handles requests from the console and the button.
async fn control(ctx: &Ctx<'_>) -> ! {
    loop {
        let cmd = match select(shared::SAVE.wait(), BLE_CMD.receive()).await {
            Either::First(()) => {
                save_changed(ctx).await;
                continue;
            }
            Either::Second(cmd) => cmd,
        };
        match cmd {
            BleCmd::Scan { seconds } => ctx.central_cmd.send(central::Cmd::Scan { seconds }).await,
            BleCmd::PairDevice { entry } => ctx.central_cmd.send(central::Cmd::Pair { entry }).await,
            BleCmd::ForgetDevice { slot } => {
                let slot = slot as usize;
                let record = ctx.peers.borrow_mut().devices[slot].take();
                let classic = record.is_none() && classic::forget(slot);
                match (record, classic) {
                    (None, false) => shared::announce(format_args!("device slot {} is empty", slot + 1)),
                    (record, _) => {
                        match record {
                            Some(record) => {
                                let _ = ctx.stack.remove_bond_information(record.bond.identity);
                                ctx.store.lock().await.remove(Key::Device(slot)).await;
                            }
                            None => {
                                ctx.store.lock().await.remove(Key::Classic(slot)).await;
                                ctx.device_busy[slot].set(false);
                            }
                        }
                        ctx.store.lock().await.remove(Key::Buttons(slot)).await;
                        ctx.buttons.borrow_mut()[slot] = ButtonMaps::default();
                        shared::with_status(|s| s.devices[slot] = Default::default());
                        if shared::drop_control_hotkeys(slot, None) {
                            save_hotkeys(ctx).await;
                        }
                        ctx.device_kick[slot].signal(());
                        ctx.central_cmd.send(central::Cmd::Refresh).await;
                        shared::announce(format_args!("device {} forgotten", slot + 1));
                    }
                }
            }
            BleCmd::ForgetHost { slot } => {
                let slot = slot as usize;
                if forget_host(ctx, slot).await {
                    shared::announce(format_args!(
                        "host {} forgotten - also remove \"VKM Input Device\" from that computer's Bluetooth settings",
                        slot + 1
                    ));
                } else {
                    shared::announce(format_args!("host slot {} is empty", slot + 1));
                }
            }
            BleCmd::EnableHost { slot, on } => {
                let n = slot + 1;
                let paired = shared::read_status(|s| s.hosts[slot as usize].paired);
                match (paired, enable_host(ctx, slot as usize, on).await, on) {
                    (false, _, _) => shared::announce(format_args!("host slot {n} is empty")),
                    (_, false, true) => shared::announce(format_args!("host ble{n} is not disabled")),
                    (_, false, false) => shared::announce(format_args!("host ble{n} is disabled already")),
                    (_, true, true) => shared::announce(format_args!("host ble{n} may connect again")),
                    (_, true, false) => shared::announce(format_args!(
                        "host ble{n} disabled: its pairing is kept, 'host enable {n}' lets it back in"
                    )),
                }
            }
            BleCmd::HostPairing => ctx.host_pairing.signal(()),
            BleCmd::Button { slot, op } => buttons::run(ctx, slot as usize, op).await,
            BleCmd::ClassicSaved { slot } => {
                if let Some(record) = classic::record(slot as usize) {
                    ctx.store.lock().await.save_classic(Key::Classic(slot as usize), &record).await;
                }
            }
            BleCmd::ClassicFreed { slot } => ctx.device_busy[slot as usize].set(false),
            BleCmd::UsbConsole(on) => {
                ctx.store.lock().await.save_usb_console(on).await;
                // Time for the answer to reach whoever asked.
                Timer::after_millis(500).await;
                platform::reset();
            }
            BleCmd::RadioSlot(us) => {
                radio::SLOT_US.store(us, Ordering::Relaxed);
                save_radio(ctx).await;
                Timer::after_millis(500).await;
                platform::reset();
            }
        }
    }
}
