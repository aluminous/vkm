//! Keep-awake: moves the pointer of a host a little when it has received
//! nothing for a while, so that the computer does not go to sleep.

use core::sync::atomic::{AtomicU16, AtomicU8, Ordering};

use embassy_time::{Instant, Timer};
use heapless::Vec;
use vkm_core::console::AwakeMode;

use crate::csprng::random;
use crate::shared::{self, TARGETS};

static MODE: AtomicU8 = AtomicU8::new(AwakeMode::Off as u8);
/// What the hotkey turns on: the mode last used.
static LAST_MODE: AtomicU8 = AtomicU8::new(AwakeMode::Active as u8);
static SECONDS: AtomicU16 = AtomicU16::new(60);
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
            let chosen = match mode {
                AwakeMode::Off => false,
                AwakeMode::Active => target == shared::active_target(),
                AwakeMode::Inactive => target != shared::active_target(),
                AwakeMode::All => true,
            };
            if !chosen || !shared::target_ready(target) {
                continue;
            }
            let now = Instant::now().as_millis() as u32;
            let quiet = now.wrapping_sub(shared::last_sent(target)).min(now.wrapping_sub(moved[i]));
            if quiet >= seconds() as u32 * 10 * percent[i] {
                nudge(target).await;
                moved[i] = Instant::now().as_millis() as u32;
                percent[i] = vary();
            }
        }
    }
}
