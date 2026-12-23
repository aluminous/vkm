//! The dongle's button and LEDs. What follows is the nRF52840 Dongle; other
//! boards show the same with the LEDs they have (see their `platform`).
//!
//! * Button, short press: send input to the host used before this one. A
//!   second quick press goes on to the one before that.
//! * Button, held for two seconds: let a new Bluetooth host pair. (A
//!   diverted trackball button with the hotkey "recent" does both too.)
//! * Green LED (LD1): input goes to the USB host.
//! * RGB LED (LD2): Bluetooth host 1 = blue, 2 = red, 3 = green, 4 = purple.
//!   Blinking means that host is not connected. A fast blue blink means a
//!   new Bluetooth host may pair.

use core::sync::atomic::Ordering;

use embassy_time::{Duration, Ticker};
use vkm_core::console::SwitchTo;

use crate::awake;
use crate::platform::{self, Button, Leds};
use crate::shared::{self, BleCmd, BLE_CMD};

const TICK_MS: u32 = 10;
const LONG_PRESS_TICKS: u32 = 2000 / TICK_MS;
/// How long the LED of a host lights when input starts going to it.
const PULSE_TICKS: u32 = 1000 / TICK_MS;
/// One keep-awake flash, half of it dark.
const FLASH_TICKS: u32 = 400 / TICK_MS;

#[embassy_executor::task]
pub async fn task(button: Button, mut leds: Leds) -> ! {
    let mut ticker = Ticker::every(Duration::from_millis(TICK_MS as u64));
    let mut held = 0u32;
    let mut tick = 0u32;
    let mut from_start = button.pressed();
    // Ticks left of the pulse that shows where input goes.
    let mut pulse = 0u32;
    let mut shown = (u8::MAX, false);
    let mut flash = 0u32;
    loop {
        ticker.next().await;
        tick = tick.wrapping_add(1);
        platform::ui_tick(tick);

        shared::tick();

        // A press that began before start-up asked for the serial console
        // (see `main`); it is not also a switch or a pairing request.
        if from_start {
            from_start = button.pressed();
            continue;
        }
        // The 10 ms sampling period doubles as debouncing.
        if button.pressed() {
            held += 1;
            if held == LONG_PRESS_TICKS {
                let _ = BLE_CMD.try_send(BleCmd::HostPairing);
                shared::announce(format_args!("button: open for a new Bluetooth host for 2 minutes"));
            }
        } else {
            if (2..LONG_PRESS_TICKS).contains(&held) {
                if let Err(e) = shared::switch(SwitchTo::Recent) {
                    shared::log(format_args!("button: {}", e));
                }
            }
            held = 0;
        }

        // The LEDs are dark most of the time. One pulse in the host's colour
        // says that input now reaches it: after a switch, or when the host
        // being used connects. Green LED = USB; colour LED = Bluetooth host
        // 1 blue, 2 red, 3 green, 4 purple.
        let active = shared::active_target();
        let (ready, pairing) = (shared::target_ready(active), shared::read_status(|s| s.host_pairing));
        if (active, ready) != shown && (ready || active != shown.0) {
            pulse = PULSE_TICKS;
        }
        shown = (active, ready);
        pulse = pulse.saturating_sub(1);
        // A Bluetooth host that was chosen but is not connected keeps
        // blinking slowly: input is going nowhere. USB without a computer
        // (a charger) stays dark.
        let lost = active != 0 && !ready && (tick / 50) % 2 == 0;
        let lit = pulse > 0 || lost;
        let fast = (tick / 10) % 2 == 0;
        let usb = active == 0 && lit;
        let mut green = active == 3 && lit;
        let mut red = (active == 2 || active == 4) && lit;
        let mut blue = if pairing { fast } else { (active == 1 || active == 4) && lit };

        // Keep-awake was switched with its hotkey: two white flashes for
        // on, one for off.
        if flash == 0 && awake::FLASHES.load(Ordering::Relaxed) > 0 {
            awake::FLASHES.fetch_sub(1, Ordering::Relaxed);
            flash = FLASH_TICKS;
        }
        if flash > 0 {
            flash -= 1;
            let on = flash >= FLASH_TICKS / 2;
            (red, green, blue) = (on, on, on);
        }
        leds.show(usb, red, green, blue).await;
    }
}
