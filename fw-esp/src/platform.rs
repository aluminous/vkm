//! What the rest of the firmware needs from the chip and the board: here
//! the ESP32-S3 and the ESP32-S31. The nRF52840 firmware in `fw` has a
//! module of the same name and shape; every module but this one, `board`
//! and `main` is the nRF firmware's own source, shared.

use core::fmt::Write;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use esp_bootloader_esp_idf::partitions::{self, FlashRegion};
use esp_hal::gpio::{Input, Level};
use esp_hal::rmt::{PulseCode, TxChannel};
use esp_hal::rtc_cntl::Rtc;
use esp_hal::Async;


/// The Bluetooth controller: Espressif's own, behind its HCI.
pub type Controller = bt_hci::controller::ExternalController<Transport, HCI_SLOTS>;
/// What the Bluetooth LE host talks to: the controller itself, or, where
/// there is a Bluetooth Classic host too, its share of it.
#[cfg(not(feature = "classic"))]
pub type Transport = esp_radio::ble::controller::BleConnector<'static>;
#[cfg(feature = "classic")]
pub type Transport = crate::classic::mux::LePort<esp_radio::ble::controller::BleConnector<'static>>;
pub type ControllerError = esp_radio::ble::controller::BleConnectorError;
/// Commands to the controller that may be waiting for their answer at once.
pub const HCI_SLOTS: usize = 20;
pub type UsbDriver = esp_hal::usb::otg::embassy_usb_device::Driver<'static>;
/// What the controller is told to make room for: its limit. On the ESP32-S3
/// advertising and scanning count as well as connections, and the firmware
/// keeps up to `ble::CONNS` (8) connections.
pub const CONTROLLER_LINKS: u8 = 10;

/// The largest packet of the USB serial console. A high-speed port carries
/// 512 bytes at once.
#[cfg(feature = "esp32s31")]
pub const SERIAL_PACKET: usize = 512;
#[cfg(not(feature = "esp32s31"))]
pub const SERIAL_PACKET: usize = 64;

/// Where pairings and settings are kept: the partition of type `data`,
/// subtype `nvs`. Addresses count from the start of the partition.
pub struct Flash(pub FlashRegion<'static, 'static>);

impl embedded_storage_async::nor_flash::ErrorType for Flash {
    type Error = partitions::Error;
}

// The chip's flash driver does not return before the work is done. Erasing
// a page takes some tens of milliseconds, and code that runs from flash
// (which is most of it) waits that long.
impl embedded_storage_async::nor_flash::ReadNorFlash for Flash {
    const READ_SIZE: usize = <FlashRegion<'static, 'static> as embedded_storage::nor_flash::ReadNorFlash>::READ_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

impl embedded_storage_async::nor_flash::NorFlash for Flash {
    const WRITE_SIZE: usize = <FlashRegion<'static, 'static> as embedded_storage::nor_flash::NorFlash>::WRITE_SIZE;
    const ERASE_SIZE: usize = <FlashRegion<'static, 'static> as embedded_storage::nor_flash::NorFlash>::ERASE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.0.erase(from, to)
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        self.0.write(offset, bytes)
    }
}

impl embedded_storage_async::nor_flash::MultiwriteNorFlash for Flash {}

/// The BOOT button, which connects its pin to ground.
pub struct Button(pub Input<'static>);

impl Button {
    pub fn pressed(&self) -> bool {
        self.0.is_low()
    }
}

/// One addressable colour LED, or none.
pub struct Leds {
    channel: Option<TxChannel<'static, Async>>,
    shown: Option<(u8, u8, u8)>,
}

/// How bright the LED is, of 255. These LEDs are very bright.
const BRIGHT: u8 = 24;

impl Leds {
    pub fn new(channel: Option<TxChannel<'static, Async>>) -> Self {
        Self { channel, shown: None }
    }

    /// The nRF52840 Dongle has a green LED for USB next to its colour LED.
    /// With one LED for everything, USB is shown as cyan instead.
    pub async fn show(&mut self, usb: bool, red: bool, green: bool, blue: bool) {
        let level = |on: bool| if on { BRIGHT } else { 0 };
        let colour = (level(red), level(green || usb), level(blue || usb));
        if self.shown == Some(colour) {
            return;
        }
        let Some(channel) = self.channel.as_mut() else {
            return;
        };
        // One bit after the other, most significant first, in the order
        // green, red, blue. In units of 100 ns (see `LED_TICK_MHZ`): a one
        // is high for 800 ns of 1250, a zero for 400 ns.
        let mut pulses = [PulseCode::end_marker(); 25];
        let bits = (colour.1 as u32) << 16 | (colour.0 as u32) << 8 | colour.2 as u32;
        for (i, pulse) in pulses[..24].iter_mut().enumerate() {
            *pulse = if bits & (1 << (23 - i)) != 0 {
                PulseCode::new(Level::High, 8, Level::Low, 5)
            } else {
                PulseCode::new(Level::High, 4, Level::Low, 9)
            };
        }
        if channel.transmit_async(&pulses).await.is_ok() {
            self.shown = Some(colour);
        }
    }
}

/// The clock of the LED's pulses, see [`Leds::show`].
pub const LED_TICK_MHZ: u32 = 10;

static WATCHDOG: BlockingMutex<CriticalSectionRawMutex, RefCell<Option<Rtc<'static>>>> =
    BlockingMutex::new(RefCell::new(None));

/// A hang ends in a restart instead of a dead dongle.
pub fn start_watchdog(mut rtc: Rtc<'static>, seconds: u64) {
    use esp_hal::rtc_cntl::{RwdtStage, RwdtStageAction};
    rtc.rwdt.set_timeout(RwdtStage::Stage0, esp_hal::time::Duration::from_secs(seconds));
    rtc.rwdt.set_stage_action(RwdtStage::Stage0, RwdtStageAction::ResetSystem);
    rtc.rwdt.enable();
    WATCHDOG.lock(|w| w.replace(Some(rtc)));
}

/// Called every 10 ms by the button and LED task, with the number of calls
/// so far.
pub fn ui_tick(_tick: u32) {
    WATCHDOG.lock(|w| {
        if let Some(rtc) = w.borrow_mut().as_mut() {
            rtc.rwdt.feed();
        }
    });
}

/// Why the chip last restarted, as the chip's own number; 0 if unknown.
pub fn read_reset_cause() -> u32 {
    esp_hal::system::reset_reason().map_or(0, |reason| reason as u32)
}

/// Says why the chip last restarted, for `status`.
pub fn reset_cause(out: &mut impl Write) {
    match esp_hal::system::reset_reason() {
        Some(reason) => {
            let _ = write!(out, " {:?} (0x{:x})", reason, reason as u32);
        }
        None => {
            let _ = out.write_str(" an unknown reset");
        }
    }
}

/// Restart the firmware.
pub fn reset() -> ! {
    esp_hal::system::software_reset()
}

/// What to do after a fatal error.
pub fn restart() -> ! {
    reset()
}

/// Restart into the chip's own bootloader in ROM, which takes new firmware
/// from `espflash` over the same USB port (or over the serial port).
pub fn reboot_to_bootloader() -> ! {
    // The ROM reads this bit after a reset by software, in place of the
    // BOOT pin.
    #[cfg(feature = "esp32s3")]
    esp_hal::peripherals::LPWR::regs().option1().modify(|_, w| w.force_download_boot().set_bit());
    #[cfg(feature = "esp32s31")]
    esp_hal::peripherals::LP_SYS::regs().sys_ctrl().modify(|_, w| w.force_download_boot().set_bit());
    esp_hal::system::software_reset()
}

extern "C" {
    static mut _stack_start: u32;
    /// A word near the far end of the stack that the chip watches: writing
    /// it means the stack is about to overflow.
    static mut __stack_chk_guard: u32;
}
const STACK_PAINT: u32 = 0xA5A5_5A5A;
static STACK_PAINTED: AtomicU32 = AtomicU32::new(0);

/// Fill the unused stack with a pattern, so that `stack_free` can tell
/// how far the stack has ever reached. Call from the main task.
pub fn paint_stack() {
    let marker = 0u32;
    let here = core::ptr::addr_of!(marker) as usize - 1024;
    // SAFETY: the memory between the watched word and the stack pointer
    // (less a margin) is unused.
    unsafe {
        let mut at = core::ptr::addr_of_mut!(__stack_chk_guard).add(1);
        while (at as usize) < here {
            at.write_volatile(STACK_PAINT);
            at = at.add(1);
        }
    }
    STACK_PAINTED.store(1, Ordering::Relaxed);
}

/// Bytes of the main stack never used since start-up. The few kilobytes
/// beyond the watched word are not counted.
pub fn stack_free() -> usize {
    if STACK_PAINTED.load(Ordering::Relaxed) == 0 {
        return 0;
    }
    // SAFETY: reads only.
    unsafe {
        let start = core::ptr::addr_of_mut!(__stack_chk_guard).add(1);
        let end = core::ptr::addr_of_mut!(_stack_start);
        let mut at = start;
        while at < end && at.read_volatile() == STACK_PAINT {
            at = at.add(1);
        }
        at as usize - start as usize
    }
}

/// The nRF firmware tunes Nordic's radio controller with commands of
/// Nordic's own. Espressif's controller has no counterparts that an HCI
/// host can reach, so it shares the radio between the links as it sees fit.
pub mod radio {
    use trouble_host::prelude::*;

    use super::Controller;

    type Stack<'a> = trouble_host::Stack<'a, Controller, DefaultPacketPool>;

    /// Whether `radio slot` and `radio measure` do anything on this chip.
    pub const TUNABLE: bool = false;

    pub async fn set_slots(_stack: &Stack<'_>, _us: u32) {}

    pub async fn report_turns(_stack: &Stack<'_>, _on: bool) -> bool {
        false
    }

    pub struct Turn {
        pub handle: u16,
        pub counter: u16,
        pub silent: bool,
        pub damaged: bool,
    }

    pub fn turn(_params: &[u8]) -> Option<Turn> {
        None
    }

    /// The controller decides by itself when to make use of a link's
    /// latency: it answers at every turn that has something for us or from
    /// us. There is nothing to refuse.
    pub async fn skip_turns(_stack: &Stack<'_>, _handle: bt_hci::param::ConnHandle, _skip: bool) -> bool {
        true
    }
}
