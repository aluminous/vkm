//! vkm: a KVM switch, minus the video, for Bluetooth keyboards and mice.
//!
//! Keyboards and mice connect to the dongle over Bluetooth LE. The dongle
//! shows up as a keyboard/mouse on the USB port it is plugged into and, at
//! the same time, as a Bluetooth keyboard/mouse to other computers. All of
//! those connections stay up; the button, a recorded key, or the console
//! picks which computer the input goes to.

#![no_std]
#![no_main]

use core::fmt::Write;

use embassy_executor::Spawner;
use embassy_nrf::gpio::{Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::interrupt::{self, InterruptExt, Priority};
use embassy_nrf::mode::Async;
use embassy_nrf::peripherals::{RNG, USBD};
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_nrf::{bind_interrupts, pac, rng, usb as nrf_usb};
use nrf_sdc::mpsl::{self, MultiprotocolServiceLayer};
use nrf_sdc::{self as sdc};
use static_cell::StaticCell;
use trouble_host::prelude::Address;
use {defmt_rtt as _, embassy_crypto_rustcrypto as _};

mod awake;
mod ble;
mod console;
mod crash;
mod csprng;
mod shared;
mod store;
mod ui;
mod usb;

bind_interrupts!(struct Irqs {
    USBD => nrf_usb::InterruptHandler<USBD>;
    // The clock/power interrupt is shared between the radio stack's clock
    // control and USB cable detection.
    CLOCK_POWER => mpsl::ClockInterruptHandler;
    RNG => rng::InterruptHandler<RNG>;
    EGU0_SWI0 => mpsl::LowPrioInterruptHandler;
    RADIO => mpsl::HighPrioInterruptHandler;
    TIMER0 => mpsl::HighPrioInterruptHandler;
    RTC0 => mpsl::HighPrioInterruptHandler;
});

/// Radio packet size. 251 is the largest a Bluetooth LE link carries.
const ACL_SIZE: u16 = 251;
/// Memory for the radio controller. It logs a warning with the exact
/// amount it needs if this is more than necessary, and fails if it is less.
const SDC_MEM: usize = 53248;

#[embassy_executor::task]
async fn mpsl_task(mpsl: &'static MultiprotocolServiceLayer<'static>) -> ! {
    mpsl.run().await
}

fn build_sdc<'d, const N: usize>(
    p: sdc::Peripherals<'d>,
    rng: &'d mut rng::Rng<'static, Async>,
    mpsl: &'d MultiprotocolServiceLayer,
    mem: &'d mut sdc::Mem<N>,
) -> Result<sdc::SoftdeviceController<'d>, sdc::Error> {
    sdc::Builder::new()?
        // The extended variants are there for the dongle's second
        // advertising identity (see `ble::peripheral`). The controller
        // refuses legacy commands once extended ones are in use, so
        // scanning and connecting use them too.
        .support_adv()
        .support_ext_adv()
        .support_peripheral()
        .support_scan()
        .support_ext_scan()
        .support_central()
        .support_ext_central()
        .support_dle_central()
        .support_dle_peripheral()
        .support_phy_update_central()
        .support_phy_update_peripheral()
        .support_le_2m_phy()
        .central_count(shared::MAX_DEVICES as u8)?
        .peripheral_count(shared::MAX_BLE_HOSTS as u8 + 1)?
        .adv_count(2)?
        .buffer_cfg(ACL_SIZE, ACL_SIZE, 3, 3)?
        .build(p, rng, mpsl, mem)
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let mut config = embassy_nrf::config::Config::default();
    // Priorities 0 and 1 belong to the radio.
    config.time_interrupt_priority = Priority::P2;
    // The dongle is powered from USB through the chip's first regulator
    // stage, which defaults to 1.8 V - too low for the blue LED. 3.0 V is
    // what Nordic's own dongle firmware selects. (Stored in UICR; a no-op
    // if it is already set.)
    config.dcdc.reg0_voltage = Some(embassy_nrf::config::Reg0Voltage::_3V0);
    // SAFETY: RESETREAS is only read here; the bits are cleared by writing them back.
    unsafe {
        let reasons = watchdog::RESETREAS.read_volatile();
        shared::RESET_REASONS.store(reasons, core::sync::atomic::Ordering::Relaxed);
        if !cfg!(feature = "bringup") {
            watchdog::RESETREAS.write_volatile(reasons);
        }
    }
    paint_stack();
    shared::trace(format_args!("--- started, reset reasons {:#x} ---", shared::RESET_REASONS.load(core::sync::atomic::Ordering::Relaxed)));
    if !cfg!(feature = "bringup") {
        // A hang ends in a restart instead of a dead dongle.
        watchdog::start(8);
    }
    // After a crash during bring-up, come up with USB only and say why.
    let mut report_only = crash::init() && cfg!(feature = "bringup");
    if cfg!(feature = "bringup") {
        if watchdog::fired() {
            if crash::stage() >= STAGE_REPORT {
                // Even the crash report hung: wait for a new build.
                reboot_to_bootloader();
            }
            crash::record(format_args!("stage {}: hung (watchdog)", crash::stage()));
            crash::init();
            report_only = true;
        }
        watchdog::start(20);
    }
    stage(if report_only { STAGE_REPORT } else { 0 });
    if report_only {
        REPORT_ONLY.store(true, core::sync::atomic::Ordering::Relaxed);
        config.hfclk_source = embassy_nrf::config::HfclkSource::ExternalXtal;
    }
    let p = embassy_nrf::init(config);
    if !report_only {
        stage(1);
    }
    interrupt::USBD.set_priority(Priority::P2);
    interrupt::RNG.set_priority(Priority::P3);
    defmt::info!("vkm {=str} starting", shared::VERSION);

    // The dongle is only ever powered from USB, so there is nothing to
    // detect, and this keeps USB off the interrupt the radio layer owns.
    static VBUS: StaticCell<SoftwareVbusDetect> = StaticCell::new();
    let vbus: &'static SoftwareVbusDetect = VBUS.init(SoftwareVbusDetect::new(true, true));

    if report_only {
        usb::start(spawner, nrf_usb::Driver::new(p.USBD, Irqs, vbus), "CRASH", true);
        spawner.spawn(defmt::unwrap!(ui::task(
            Input::new(p.P1_06, Pull::Up),
            ui::Leds {
                usb: Output::new(p.P0_06, Level::High, OutputDrive::Standard),
                red: Output::new(p.P0_08, Level::Low, OutputDrive::Standard),
                green: Output::new(p.P1_09, Level::High, OutputDrive::Standard),
                blue: Output::new(p.P0_12, Level::High, OutputDrive::Standard),
            },
        )));
        loop {
            embassy_time::Timer::after_secs(2).await;
            shared::announce(format_args!("crash report: {}", crash::text().unwrap_or("?")));
        }
    }

    // Radio timing layer. The low-frequency clock runs from the internal
    // RC oscillator so that boards without a 32 kHz crystal work too.
    let mpsl_p = mpsl::Peripherals::new(p.RTC0, p.TIMER0, p.TEMP, p.PPI_CH19, p.PPI_CH30, p.PPI_CH31);
    let lfclk = mpsl::raw::mpsl_clock_lfclk_cfg_t {
        source: mpsl::raw::MPSL_CLOCK_LF_SRC_RC as u8,
        rc_ctiv: mpsl::raw::MPSL_RECOMMENDED_RC_CTIV as u8,
        rc_temp_ctiv: mpsl::raw::MPSL_RECOMMENDED_RC_TEMP_CTIV as u8,
        accuracy_ppm: mpsl::raw::MPSL_DEFAULT_CLOCK_ACCURACY_PPM as u16,
        skip_wait_lfclk_started: mpsl::raw::MPSL_DEFAULT_SKIP_WAIT_LFCLK_STARTED != 0,
    };
    static MPSL: StaticCell<MultiprotocolServiceLayer> = StaticCell::new();
    static SESSION_MEM: StaticCell<mpsl::SessionMem<1>> = StaticCell::new();
    let mpsl = MPSL.init(defmt::unwrap!(MultiprotocolServiceLayer::with_timeslots(
        mpsl_p,
        Irqs,
        lfclk,
        SESSION_MEM.init(mpsl::SessionMem::new()),
    )));
    spawner.spawn(defmt::unwrap!(mpsl_task(&*mpsl)));
    stage(2);

    // USB needs the crystal oscillator running the whole time. The radio
    // layer owns the clocks, so ask it to keep the crystal on.
    let hfclk = defmt::unwrap!(mpsl.request_hfclk().await);
    defmt::unwrap!(mpsl::Hfclk::wait().await);
    core::mem::forget(hfclk);
    stage(3);

    // Identity: the factory-programmed device address and ID.
    let ficr = pac::FICR;
    let lo = ficr.deviceaddr(0).read();
    let hi = ficr.deviceaddr(1).read();
    let mut addr = [0u8; 6];
    addr[..4].copy_from_slice(&lo.to_le_bytes());
    addr[4..].copy_from_slice(&(hi as u16).to_le_bytes());
    addr[5] |= 0xC0; // static random address
    static SERIAL: StaticCell<heapless::String<16>> = StaticCell::new();
    let serial = SERIAL.init(heapless::String::new());
    let _ = write!(serial, "{:08X}{:08X}", ficr.deviceid(1).read(), ficr.deviceid(0).read());

    // The serial console is a debug interface: it is part of the USB
    // device only if the stored setting says so, or for this power cycle
    // if the button is held while the dongle is plugged in. (Bring-up
    // builds always have it: it is how they report.)
    let button = Input::new(p.P1_06, Pull::Up);
    embassy_time::Timer::after_millis(5).await;
    let held = button.is_low();
    let mut store = store::Store::new(mpsl::Flash::take(mpsl, p.NVMC));
    let stored = store.usb_console().await;
    shared::USB_CONSOLE_STORED.store(stored, core::sync::atomic::Ordering::Relaxed);
    let console = stored || held || cfg!(feature = "bringup");
    shared::USB_CONSOLE.store(console, core::sync::atomic::Ordering::Relaxed);

    usb::start(
        spawner,
        nrf_usb::Driver::new(p.USBD, Irqs, vbus),
        serial.as_str(),
        console,
    );
    stage(4);

    // nRF52840 Dongle: SW1 on P1.06; LD1 green on P0.06; LD2 red P0.08,
    // green P1.09, blue P0.12. All active low.
    spawner.spawn(defmt::unwrap!(ui::task(
        button,
        ui::Leds {
            usb: Output::new(p.P0_06, Level::High, OutputDrive::Standard),
            red: Output::new(p.P0_08, Level::High, OutputDrive::Standard),
            green: Output::new(p.P1_09, Level::High, OutputDrive::Standard),
            blue: Output::new(p.P0_12, Level::High, OutputDrive::Standard),
        },
    )));

    stage(5);
    if cfg!(feature = "usb-only") {
        core::future::pending::<()>().await;
    }

    // Bluetooth controller.
    let sdc_p = sdc::Peripherals::new(
        p.PPI_CH17, p.PPI_CH18, p.PPI_CH20, p.PPI_CH21, p.PPI_CH22, p.PPI_CH23, p.PPI_CH24, p.PPI_CH25, p.PPI_CH26,
        p.PPI_CH27, p.PPI_CH28, p.PPI_CH29,
    );
    static RNG_CELL: StaticCell<rng::Rng<'static, Async>> = StaticCell::new();
    let rng = RNG_CELL.init(rng::Rng::new(p.RNG, Irqs));
    let mut seed = [0u8; 32];
    rng.blocking_fill_bytes(&mut seed);
    csprng::seed(seed);
    spawner.spawn(defmt::unwrap!(awake::task()));
    static SDC_MEM_CELL: StaticCell<sdc::Mem<SDC_MEM>> = StaticCell::new();
    let controller = match build_sdc(sdc_p, rng, mpsl, SDC_MEM_CELL.init(sdc::Mem::new())) {
        Ok(controller) => controller,
        Err(e) => {
            // Without Bluetooth there is no way in except the bootloader.
            defmt::error!("controller: {}", defmt::Debug2Format(&e));
            shared::trace(format_args!("controller did not start: {:?}", e));
            reboot_to_bootloader()
        }
    };

    ble::run(controller, store, Address::random(addr)).await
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

/// A switch that locks up is worse than one that blips: log and restart.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    defmt::error!("panic: {}", defmt::Display2Format(info));
    crash::record(format_args!("stage {}: {}", crash::stage(), info));
    cortex_m::asm::delay(8_000_000);
    restart()
}

fn stage(n: u32) {
    crash::set_stage(n);
}

/// Stage value while showing a crash report.
const STAGE_REPORT: u32 = 100;

/// The hardware watchdog, fed from the UI task: a hang, which no panic
/// handler sees, ends in a restart. Bring-up builds feed it only while the
/// USB host is talking to us, and turn its reset into a crash report.
mod watchdog {
    const WDT: usize = 0x4001_0000;
    /// Why the chip last restarted; a bit is cleared by writing it.
    pub const RESETREAS: *mut u32 = 0x4000_0400 as *mut u32;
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
fn paint_stack() {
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

pub fn feed_watchdog() {
    watchdog::feed();
}

#[cortex_m_rt::exception]
unsafe fn HardFault(frame: &cortex_m_rt::ExceptionFrame) -> ! {
    // The return addresses still on the stack say who was calling whom.
    let mut callers: heapless::String<180> = heapless::String::new();
    let stack = (frame as *const cortex_m_rt::ExceptionFrame as *const u32).add(8);
    let mut i = 0;
    while i < 200 && (stack.add(i) as usize) < 0x2004_0000 {
        let word = stack.add(i).read_volatile();
        if word & 1 == 1 && (0x1000..0x000D_D000).contains(&word) {
            use core::fmt::Write;
            if write!(callers, " {:x}", word).is_err() {
                break;
            }
        }
        i += 1;
    }
    crash::record(format_args!(
        "stage {}: hard fault sp {:#x} cfsr {:#x} bfar {:#x} at pc {:#010x}, lr {:#010x}, r0 {:#x} r1 {:#x}, stack:{}",
        crash::stage(),
        frame as *const cortex_m_rt::ExceptionFrame as usize,
        (0xE000_ED28 as *const u32).read_volatile(),
        (0xE000_ED38 as *const u32).read_volatile(),
        frame.pc(),
        frame.lr(),
        frame.r0(),
        frame.r1(),
        callers
    ));
    restart()
}

/// Set while running the USB-only crash report (bring-up builds).
static REPORT_ONLY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// What to do after a fatal error: restart. During probe-less bring-up a
/// crash while already reporting a crash goes back to the bootloader, so
/// that a fixed build can be sent.
fn restart() -> ! {
    if REPORT_ONLY.load(core::sync::atomic::Ordering::Relaxed) {
        reboot_to_bootloader()
    } else {
        cortex_m::peripheral::SCB::sys_reset()
    }
}
