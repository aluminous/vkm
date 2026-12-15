//! How the links share the one radio: the time set aside for each turn,
//! rhythms that fit together, and a way to count what the links really get.

use core::cell::{Cell, RefCell};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};
use heapless::Vec;
use nrf_sdc::vendor::{
    NordicCentralAclEventSpacingSet, NordicConnEventExtend, NordicEventLengthSet, NordicQosConnEventReportEnable,
};
use trouble_host::prelude::*;

use super::{Ctx, Pool, CONNS};
use crate::shared::{self, Console};

/// The controller sets this much time aside for every turn of every link.
/// Its own default is 7.5 ms, so that two devices at 11.25 ms already ask
/// for more than there is, and turns that overlap are dropped. A keyboard
/// or mouse report takes well under a millisecond, and a link with more to
/// say goes on while nobody else needs the radio.
///
/// Measured with a trackball at 11.25 ms, and a keyboard and the host in use
/// at 15 ms: at 2.5 ms the trackball missed 25 to 50 % of its turns and the
/// host 33 to 67 %; at 1.25 ms the trackball 25 % and the host none.
pub const SLOT_US_DEFAULT: u16 = 1250;
pub static SLOT_US: AtomicU16 = AtomicU16::new(SLOT_US_DEFAULT);

/// Ask devices for rhythms that are multiples of each other.
pub static RHYTHM: AtomicBool = AtomicBool::new(false);

/// Returns once the controller knows about it. Must be awaited before the
/// first connection and before advertising; only the first call does it, and
/// another one at the same time waits for that.
pub async fn set_slots(ctx: &Ctx<'_>) {
    static DONE: Mutex<CriticalSectionRawMutex, bool> = Mutex::new(false);
    let mut done = DONE.lock().await;
    if core::mem::replace(&mut *done, true) {
        return;
    }
    let us = SLOT_US.load(Ordering::Relaxed) as u32;
    if ctx.stack.command(NordicEventLengthSet::new(us)).await.is_err() {
        shared::trace(format_args!("radio: turn length refused"));
    }
    if ctx.stack.command(NordicCentralAclEventSpacingSet::new(us)).await.is_err() {
        shared::trace(format_args!("radio: turn spacing refused"));
    }
    // A link with more to say may go on while nobody else needs the radio.
    if ctx.stack.command(NordicConnEventExtend::new(true)).await.is_err() {
        shared::trace(format_args!("radio: longer turns refused"));
    }
}

/// What a device asked for itself, and whether it did so after we had
/// asked for something else.
#[derive(Default)]
pub struct Wish {
    params: RefCell<Option<RequestedConnParams>>,
    asked: Cell<bool>,
    insists: Cell<bool>,
}

impl Wish {
    pub fn note(&self, params: &RequestedConnParams) {
        *self.params.borrow_mut() = Some(params.clone());
        if self.asked.get() {
            self.insists.set(true);
        }
    }
}

const MOUSE_US: u32 = 7_500;
const KEYBOARD_US: u32 = 15_000;

/// The rhythm to ask this device for, if its present one does not fit.
fn fitting(slot: usize) -> Option<RequestedConnParams> {
    let (mouse, now_us, latency) =
        shared::read_status(|s| (s.devices[slot].mouse, s.devices[slot].interval_us, s.devices[slot].latency));
    // Not reported yet: it is what we asked for when connecting.
    let now_us = if now_us == 0 { 11_250 } else { now_us };
    let want = if mouse { MOUSE_US } else { KEYBOARD_US };
    // The controller may be a few microseconds off the nominal value.
    let fits = (now_us + 100) % MOUSE_US < 200 && now_us + 100 >= want;
    if fits && (now_us < want + 100 || !mouse) {
        return None;
    }
    // The device may stay asleep for as long as before: same time, other
    // number of turns.
    let latency = (latency as u32 * now_us / want).min(499);
    let timeout = (3 * (latency + 1) * want).clamp(4_000_000, 32_000_000);
    let interval = Duration::from_micros(want as u64);
    let params = RequestedConnParams {
        min_connection_interval: interval,
        max_connection_interval: interval,
        max_latency: latency as u16,
        supervision_timeout: Duration::from_micros(timeout as u64),
        ..Default::default()
    };
    params.is_valid().then_some(params)
}

/// Asks a device once for a rhythm that fits. Whatever it asks for after
/// that it gets, and it is left alone for as long as it stays connected.
pub async fn rhythm(ctx: &Ctx<'_>, slot: usize, conn: &Connection<'_, Pool>, wish: &Wish) -> ! {
    /// Devices ask for what they want in the first seconds.
    const SETTLE_SECS: u32 = 10;
    let mut connected = 0;
    loop {
        Timer::after_secs(1).await;
        if !shared::read_status(|s| s.devices[slot].connected) {
            continue;
        }
        connected += 1;
        let on = RHYTHM.load(Ordering::Relaxed);
        let params = match (on, wish.asked.get()) {
            (true, false) if connected >= SETTLE_SECS => {
                wish.asked.set(true);
                match fitting(slot) {
                    Some(params) => params,
                    None => continue,
                }
            }
            (false, true) => {
                // Switched off again: back to what the device wanted.
                wish.asked.set(false);
                if wish.insists.replace(false) {
                    continue;
                }
                wish.params.borrow().clone().unwrap_or_else(super::central::connect_params)
            }
            _ => continue,
        };
        match conn.update_connection_params(ctx.stack, &params).await {
            Ok(()) => shared::log(format_args!(
                "device {}: asked for {} us, latency {}",
                slot + 1,
                params.min_connection_interval.as_micros(),
                params.max_latency
            )),
            Err(_) => shared::log(format_args!("device {}: could not change its rhythm", slot + 1)),
        }
    }
}

/// Turns of one link while counting.
#[derive(Clone, Copy)]
struct Turns {
    handle: u16,
    last: u16,
    /// Turns that went by, whether or not the radio was there.
    passed: u32,
    /// Turns the radio was there for.
    held: u32,
    /// Of those, nothing was heard from the other side.
    silent: u32,
    damaged: u32,
}

static COUNTS: BlockingMutex<CriticalSectionRawMutex, RefCell<Vec<Turns, CONNS>>> =
    BlockingMutex::new(RefCell::new(Vec::new()));
pub static MEASURE: Signal<CriticalSectionRawMutex, u8> = Signal::new();

/// The controller's report about one turn of one link:
/// `sdc_hci_subevent_vs_qos_conn_event_report_t` after its subevent code.
pub fn on_vendor(params: &[u8]) {
    let [0x80, h0, h1, c0, c1, _channel, ok0, ok1, bad0, bad1, _, _, flags, ..] = *params else {
        return;
    };
    let word = |a, b| u16::from_le_bytes([a, b]);
    let (handle, counter) = (word(h0, h1), word(c0, c1));
    COUNTS.lock(|counts| {
        let mut counts = counts.borrow_mut();
        let turns = match counts.iter().position(|t| t.handle == handle) {
            Some(i) => &mut counts[i],
            None => {
                let new = Turns { handle, last: counter.wrapping_sub(1), passed: 0, held: 0, silent: 0, damaged: 0 };
                if counts.push(new).is_err() {
                    return;
                }
                let last = counts.len() - 1;
                &mut counts[last]
            }
        };
        turns.passed += counter.wrapping_sub(turns.last) as u32;
        turns.last = counter;
        turns.held += 1;
        turns.silent += (flags & 1 != 0 && word(ok0, ok1) == 0) as u32;
        turns.damaged += (word(bad0, bad1) != 0) as u32;
    });
}

/// `radio measure`: counts for a while and says what each link got. Off
/// otherwise, because the controller then reports hundreds of turns a second.
pub async fn measure(ctx: &Ctx<'_>) -> ! {
    loop {
        let seconds = MEASURE.wait().await;
        COUNTS.lock(|c| c.borrow_mut().clear());
        if ctx.stack.command(NordicQosConnEventReportEnable::new(true)).await.is_err() {
            shared::announce(format_args!("the radio does not report its turns"));
            continue;
        }
        Timer::after_secs(seconds as u64).await;
        let _ = ctx.stack.command(NordicQosConnEventReportEnable::new(false)).await;
        let counts = COUNTS.lock(|c| c.borrow().clone());
        let mut out = Console::All;
        let _ = write!(out, "\r\nturns in {seconds} s, {} us set aside for each:\r\n", SLOT_US.load(Ordering::Relaxed));
        for t in &counts {
            let (device, host) = shared::read_status(|s| {
                (
                    s.devices.iter().position(|d| d.connected && d.handle == t.handle),
                    s.hosts.iter().position(|h| h.connected && h.handle == t.handle),
                )
            });
            let _ = match (device, host) {
                (Some(n), _) => write!(out, "  device {}", n + 1),
                (_, Some(n)) => write!(out, "  host ble{}", n + 1),
                _ => write!(out, "  other link"),
            };
            let waiting = host.is_some_and(|n| n as u8 + 1 != shared::active_target());
            let _ = write!(
                out,
                ": {} passed, {} {}, {} silent, {} damaged\r\n",
                t.passed,
                t.passed.saturating_sub(t.held),
                if waiting { "skipped or missed" } else { "missed" },
                t.silent,
                t.damaged
            );
        }
        if counts.is_empty() {
            let _ = out.write_str("  no link reported anything\r\n");
        }
        let _ = out.write_str("missed = the radio was busy elsewhere; silent = no answer, normal for a device at rest\r\n");
        shared::prompt();
    }
}
