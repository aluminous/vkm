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

use embassy_futures::join::join5;
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::Timer;
use static_cell::StaticCell;
use trouble_host::prelude::*;
use vkm_core::router::Trigger;

use crate::shared::{self, BleCmd, BLE_CMD, MAX_BLE_HOSTS, MAX_DEVICES};
use crate::store::{ButtonMaps, Key, PeerRecord, RecentOrder, Settings, Store};

mod buttons;
mod central;
mod peripheral;

pub type Ctrl = nrf_sdc::SoftdeviceController<'static>;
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
        shared::set_trigger(Trigger::from_bytes(store.settings().await.trigger));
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
        join5(
            host,
            central::run(ctx, stack.central()),
            peripheral::run(ctx, stack.peripheral()),
            control(ctx),
            save_recent(ctx),
        )
    });
    all.await.0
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

/// Remove a paired Bluetooth host and drop its connection.
pub async fn forget_host(ctx: &Ctx<'_>, slot: usize) -> bool {
    let record = ctx.peers.borrow_mut().hosts[slot].take();
    let Some(record) = record else {
        return false;
    };
    let _ = ctx.stack.remove_bond_information(record.bond.identity);
    ctx.store.lock().await.remove(Key::Host(slot)).await;
    shared::with_status(|s| {
        s.hosts[slot].paired = false;
        s.hosts[slot].addr = [0; 6];
    });
    ctx.host_kick[slot].signal(());
    true
}

/// Handles requests from the console and the button.
async fn control(ctx: &Ctx<'_>) -> ! {
    loop {
        match BLE_CMD.receive().await {
            BleCmd::Scan { seconds } => ctx.central_cmd.send(central::Cmd::Scan { seconds }).await,
            BleCmd::PairDevice { entry } => ctx.central_cmd.send(central::Cmd::Pair { entry }).await,
            BleCmd::ForgetDevice { slot } => {
                let slot = slot as usize;
                let record = ctx.peers.borrow_mut().devices[slot].take();
                match record {
                    Some(record) => {
                        let _ = ctx.stack.remove_bond_information(record.bond.identity);
                        ctx.store.lock().await.remove(Key::Device(slot)).await;
                        ctx.store.lock().await.remove(Key::Buttons(slot)).await;
                        ctx.buttons.borrow_mut()[slot] = ButtonMaps::default();
                        shared::with_status(|s| s.devices[slot] = Default::default());
                        ctx.device_kick[slot].signal(());
                        ctx.central_cmd.send(central::Cmd::Refresh).await;
                        shared::announce(format_args!("device {} forgotten", slot + 1));
                    }
                    None => shared::announce(format_args!("device slot {} is empty", slot + 1)),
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
            BleCmd::HostPairing => ctx.host_pairing.signal(()),
            BleCmd::Button { slot, op } => buttons::run(ctx, slot as usize, op).await,
            BleCmd::UsbConsole(on) => {
                ctx.store.lock().await.save_usb_console(on).await;
                // Time for the answer to reach whoever asked.
                Timer::after_millis(500).await;
                cortex_m::peripheral::SCB::sys_reset();
            }
            BleCmd::SaveSettings => {
                let settings = Settings {
                    trigger: shared::trigger().map(|t| t.to_bytes()).unwrap_or_default(),
                };
                ctx.store.lock().await.save_settings(&settings).await;
            }
        }
    }
}
