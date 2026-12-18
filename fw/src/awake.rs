//! Keep-awake: moves the pointer of a host a little, or taps a key there,
//! when it has received nothing for a while, so that the computer does not go
//! to sleep.

use core::sync::atomic::{AtomicU16, AtomicU8, Ordering};

use embassy_time::{Instant, Timer};
use heapless::Vec;
use vkm_core::awake::{AwakeMode, AwakeWith};

use crate::csprng::random;
use crate::shared::{self, TARGETS};

static MODE: AtomicU8 = AtomicU8::new(AwakeMode::Dynamic as u8);
/// What the hotkey turns on: the mode last used.
static LAST_MODE: AtomicU8 = AtomicU8::new(AwakeMode::Dynamic as u8);
/// An `AwakeWith` as stored; 0 is the mouse.
static WITH: AtomicU8 = AtomicU8::new(0);
static SECONDS: AtomicU16 = AtomicU16::new(30);
/// Flashes of the colour LED still to show after the hotkey was used.
pub static FLASHES: AtomicU8 = AtomicU8::new(0);

pub fn mode() -> AwakeMode {
    AwakeMode::from_index(MODE.load(Ordering::Relaxed))
}

pub fn last_mode() -> AwakeMode {
    AwakeMode::from_index(LAST_MODE.load(Ordering::Relaxed))
}

pub fn seconds() -> u16 {
    SECONDS.load(Ordering::Relaxed)
}

pub fn with() -> AwakeWith {
    AwakeWith::from_byte(WITH.load(Ordering::Relaxed))
}

pub fn set_with(with: AwakeWith) {
    WITH.store(with.to_byte(), Ordering::Relaxed);
}

pub fn set_mode(mode: AwakeMode) {
    MODE.store(mode as u8, Ordering::Relaxed);
    if mode != AwakeMode::Off {
        LAST_MODE.store(mode as u8, Ordering::Relaxed);
    }
}

pub fn set_seconds(seconds: u16) {
    SECONDS.store(seconds.clamp(10, 600), Ordering::Relaxed);
}

/// The hotkey: off, or on as it last was. Two flashes say on, one off.
pub fn toggle() -> AwakeMode {
    let mode = if mode() == AwakeMode::Off { last_mode() } else { AwakeMode::Off };
    set_mode(mode);
    FLASHES.store(if mode == AwakeMode::Off { 1 } else { 2 }, Ordering::Relaxed);
    mode
}

/// Away from where the pointer is in a few small random steps.
const STEPS_MAX: usize = 3;

fn step() -> (i16, i16) {
    loop {
        let r = random();
        let (x, y) = ((r % 7) as i16 - 3, (r / 7 % 7) as i16 - 3);
        if (x, y) != (0, 0) {
            return (x, y);
        }
    }
}

async fn pause() {
    Timer::after_millis(15 + (random() % 30) as u64).await;
}

/// Moves the pointer of `target` somewhere near and back the same way.
async fn nudge(target: u8) {
    let mut path: Vec<(i16, i16), STEPS_MAX> = Vec::new();
    for _ in 0..1 + random() as usize % STEPS_MAX {
        let (x, y) = step();
        shared::nudge(target, x, y);
        let _ = path.push((x, y));
        pause().await;
    }
    while let Some((x, y)) = path.pop() {
        shared::nudge(target, -x, -y);
        pause().await;
    }
}

/// Taps `key` on `target`.
async fn tap(target: u8, key: u8) {
    if shared::awake_press(target, key) {
        Timer::after_millis(30 + (random() % 40) as u64).await;
        shared::awake_release(target, key);
    }
}

/// The wait differs a little every time, in percent of the setting.
fn vary() -> u32 {
    75 + random() % 51
}

#[embassy_executor::task]
pub async fn task() -> ! {
    let mut moved = [0u32; TARGETS];
    let mut percent = [0u32; TARGETS];
    percent.iter_mut().for_each(|p| *p = vary());
    loop {
        Timer::after_secs(1).await;
        let mode = mode();
        for target in 0..TARGETS as u8 {
            let i = target as usize;
            if !shared::target_ready(target) {
                continue;
            }
            let now = Instant::now().as_millis() as u32;
            let ago = |target: u8| now.wrapping_sub(shared::last_sent(target));
            let quiet = ago(target).min(now.wrapping_sub(moved[i]));
            let input = (0..TARGETS as u8).map(ago).min().unwrap_or(u32::MAX);
            let wait = seconds() as u32 * 10 * percent[i];
            if mode.due(target == shared::active_target(), quiet, input, wait) {
                match with() {
                    AwakeWith::Mouse => nudge(target).await,
                    AwakeWith::Key(key) => tap(target, key).await,
                }
                shared::log(format_args!("keep awake: {}", shared::target_name(target)));
                moved[i] = Instant::now().as_millis() as u32;
                percent[i] = vary();
            }
        }
    }
}
