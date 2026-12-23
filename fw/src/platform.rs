//! What the rest of the firmware needs from the chip and the board: here
//! the nRF52840 Dongle (PCA10059). The ESP32 firmware in `fw-esp` has a
//! module of the same name and shape, and shares every other module but
//! `main` with this one.

use core::fmt::Write;
use core::ops::Range;

use embassy_nrf::gpio::{Input, Output};
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;

use crate::shared;

/// The Bluetooth controller.
pub type Controller = nrf_sdc::SoftdeviceController<'static>;
pub type ControllerError = nrf_sdc::Error;
/// Where pairings and settings are kept.
pub type Flash = nrf_mpsl::Flash<'static>;
pub type UsbDriver = embassy_nrf::usb::Driver<'static, &'static SoftwareVbusDetect>;
/// The largest packet of the USB serial console.
pub const SERIAL_PACKET: usize = 64;

/// The part of flash that holds pairings and settings.
pub fn storage_range() -> Range<u32> {
    extern "C" {
        static __storage_start: u8;
        static __storage_end: u8;
    }
    (core::ptr::addr_of!(__storage_start) as u32)..(core::ptr::addr_of!(__storage_end) as u32)
}

/// SW1, which connects its pin to ground.
pub struct Button(pub Input<'static>);

impl Button {
    pub fn pressed(&self) -> bool {
        self.0.is_low()
    }
}

/// LD1 (green) and the three colours of LD2.
pub struct Leds {
    pub usb: Output<'static>,
    pub red: Output<'static>,
    pub green: Output<'static>,
    pub blue: Output<'static>,
}

impl Leds {
    /// `usb` is the single green LED; the others are the colour LED.
    pub async fn show(&mut self, usb: bool, red: bool, green: bool, blue: bool) {
        for (led, on) in
            [(&mut self.usb, usb), (&mut self.red, red), (&mut self.green, green), (&mut self.blue, blue)]
        {
            // LEDs on this board light when the pin is low.
            if on {
                led.set_low()
            } else {
                led.set_high()
            }
        }
    }
}

/// Called every 10 ms by the button and LED task, with the number of calls
/// so far.
pub fn ui_tick(tick: u32) {
    // Bring-up builds only feed it while USB works, so that a build
    // that cannot be reached over USB goes back to the bootloader.
    if !cfg!(feature = "bringup") || shared::read_status(|s| s.usb_ready) {
        watchdog::feed();
    }
    if cfg!(feature = "bringup") && tick == 15_000 / 10 && !shared::read_status(|s| s.usb_ready) {
        reboot_to_bootloader();
    }
}

/// Says why the chip last restarted (its RESETREAS register), for `status`.
pub fn reset_cause(out: &mut impl Write) {
    let reasons = shared::RESET_REASONS.load(core::sync::atomic::Ordering::Relaxed);
    if reasons == 0 {
        let _ = out.write_str(" power on");
    }
    for (bit, name) in [(0, "reset button"), (1, "watchdog"), (2, "restart by firmware"), (3, "processor lockup")] {
        if reasons & (1 << bit) != 0 {
            let _ = write!(out, " {}", name);
        }
    }
    let _ = write!(out, " (0x{:x})", reasons);
}

/// Restart the firmware.
pub fn reset() -> ! {
    cortex_m::peripheral::SCB::sys_reset()
}

/// Restart into Nordic's USB bootloader, if the dongle has one.
///
/// The dongle's stock bootloader enters DFU mode only after a *pin* reset,
/// so the board wires P0.19 to the RESET pin for firmware to pull. The
/// retained register is set as well for bootloaders built to check it.
/// Without a bootloader this is just a reboot.
pub fn reboot_to_bootloader() -> ! {
    const GPREGRET: *mut u32 = 0x4000_051C as *mut u32;
    const BOOTLOADER_DFU_START: u32 = 0xB1;
    const P0_OUTCLR: *mut u32 = 0x5000_050C as *mut u32;
    const P0_DIRSET: *mut u32 = 0x5000_0518 as *mut u32;
    const SELF_RESET_PIN: u32 = 1 << 19;
    // SAFETY: GPREGRET is a plain retained register, and P0.19 has no other
    // use on this board; nothing else runs after this point.
    unsafe {
        GPREGRET.write_volatile(BOOTLOADER_DFU_START);
        P0_OUTCLR.write_volatile(SELF_RESET_PIN);
        P0_DIRSET.write_volatile(SELF_RESET_PIN);
    }
    // If pin reset is not enabled the line above does nothing: reboot anyway.
    cortex_m::asm::delay(6_400_000);
    cortex_m::peripheral::SCB::sys_reset()
}

/// Bring-up builds run the hardware watchdog, so that a hang (which no
/// panic handler sees) also ends in a crash report. It is fed only while
/// the USB host is talking to us.
pub mod watchdog {
    const WDT: usize = 0x4001_0000;
    const RESETREAS: *mut u32 = 0x4000_0400 as *mut u32;
    const DOG: u32 = 1 << 1;

    /// True if the last reset was the watchdog's. Clears the flag.
    pub fn fired() -> bool {
        // SAFETY: RESETREAS is read, and cleared by writing ones.
        unsafe {
            let fired = RESETREAS.read_volatile() & DOG != 0;
            RESETREAS.write_volatile(DOG);
            fired
        }
    }

    pub fn start(seconds: u32) {
        // SAFETY: nothing else in the firmware touches the watchdog.
        unsafe {
            ((WDT + 0x504) as *mut u32).write_volatile(seconds * 32768); // CRV
            ((WDT + 0x508) as *mut u32).write_volatile(1); // RREN: channel 0
            ((WDT + 0x50C) as *mut u32).write_volatile(1); // CONFIG: run in sleep, pause in debug
            (WDT as *mut u32).write_volatile(1); // TASKS_START
        }
    }

    pub fn feed() {
        // SAFETY: the reload request register only accepts this value.
        unsafe { ((WDT + 0x600) as *mut u32).write_volatile(0x6E52_4635) };
    }
}

extern "C" {
    static mut __sheap: u32;
}
const STACK_PAINT: u32 = 0xA5A5_5A5A;

/// Fill the unused stack with a pattern, so that `stack_free` can tell
/// how far the stack has ever reached.
pub fn paint_stack() {
    let here = cortex_m::register::msp::read() as usize - 256;
    // SAFETY: the memory between the end of static data and the stack
    // pointer (less a margin) is unused.
    unsafe {
        let mut at = core::ptr::addr_of_mut!(__sheap);
        while (at as usize) < here {
            at.write_volatile(STACK_PAINT);
            at = at.add(1);
        }
    }
}

/// Bytes of stack never used since start-up.
pub fn stack_free() -> usize {
    // SAFETY: reads only.
    unsafe {
        // The very first word is written by something at start-up.
        let start = core::ptr::addr_of_mut!(__sheap).add(1);
        let mut at = start;
        while (at as usize) < 0x2003_FFC0 && at.read_volatile() == STACK_PAINT {
            at = at.add(1);
        }
        at as usize - start as usize
    }
}

/// Set while running the USB-only crash report (bring-up builds).
pub static REPORT_ONLY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// What to do after a fatal error: restart. During probe-less bring-up a
/// crash while already reporting a crash goes back to the bootloader, so
/// that a fixed build can be sent.
pub fn restart() -> ! {
    if REPORT_ONLY.load(core::sync::atomic::Ordering::Relaxed) {
        reboot_to_bootloader()
    } else {
        cortex_m::peripheral::SCB::sys_reset()
    }
}

/// The parts of the radio controller that are Nordic's own.
pub mod radio {
    use nrf_sdc::vendor::{
        NordicCentralAclEventSpacingSet, NordicConnEventExtend, NordicEventLengthSet, NordicPeripheralLatencyModeSet,
        NordicPeripheralLatencyModeSetParams, NordicQosConnEventReportEnable,
    };
    use trouble_host::prelude::*;

    use super::Controller;
    use crate::shared;

    type Stack<'a> = trouble_host::Stack<'a, Controller, DefaultPacketPool>;

    /// Whether `radio slot` and `radio measure` do anything on this chip.
    pub const TUNABLE: bool = true;

    /// Sets the time the controller sets aside for every turn of every link.
    pub async fn set_slots(stack: &Stack<'_>, us: u32) {
        if stack.command(NordicEventLengthSet::new(us)).await.is_err() {
            shared::trace(format_args!("radio: turn length refused"));
        }
        if stack.command(NordicCentralAclEventSpacingSet::new(us)).await.is_err() {
            shared::trace(format_args!("radio: turn spacing refused"));
        }
        // A link with more to say may go on while nobody else needs the radio.
        if stack.command(NordicConnEventExtend::new(true)).await.is_err() {
            shared::trace(format_args!("radio: longer turns refused"));
        }
    }

    /// Has the controller report every turn of every link, or stops that.
    /// False if it cannot.
    pub async fn report_turns(stack: &Stack<'_>, on: bool) -> bool {
        stack.command(NordicQosConnEventReportEnable::new(on)).await.is_ok()
    }

    /// One turn of one link, as the controller reports it.
    pub struct Turn {
        pub handle: u16,
        /// The number of the turn, counting all turns of the link.
        pub counter: u16,
        /// Nothing was heard from the other side.
        pub silent: bool,
        pub damaged: bool,
    }

    /// Reads the controller's report about a turn from a vendor event:
    /// `sdc_hci_subevent_vs_qos_conn_event_report_t` after its subevent code.
    pub fn turn(params: &[u8]) -> Option<Turn> {
        let [0x80, h0, h1, c0, c1, _channel, ok0, ok1, bad0, bad1, _, _, flags, ..] = *params else {
            return None;
        };
        let word = |a, b| u16::from_le_bytes([a, b]);
        Some(Turn {
            handle: word(h0, h1),
            counter: word(c0, c1),
            silent: flags & 1 != 0 && word(ok0, ok1) == 0,
            damaged: word(bad0, bad1) != 0,
        })
    }

    /// Whether we, as the peripheral of this link, skip the turns that its
    /// latency lets us skip. False if the controller refused.
    pub async fn skip_turns(stack: &Stack<'_>, handle: bt_hci::param::ConnHandle, skip: bool) -> bool {
        // The controller's peripheral latency modes.
        const LATENCY_ENABLE: u8 = 0;
        const LATENCY_DISABLE: u8 = 1;
        let mode = if skip { LATENCY_ENABLE } else { LATENCY_DISABLE };
        let cmd = NordicPeripheralLatencyModeSet::new(NordicPeripheralLatencyModeSetParams { handle, mode });
        stack.command(cmd).await.is_ok()
    }
}
