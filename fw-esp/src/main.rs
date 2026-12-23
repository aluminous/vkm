//! vkm for the ESP32-S3 and the ESP32-S31.
//!
//! The same switch as on the nRF52840 Dongle (see `../fw`): keyboards and
//! mice connect over Bluetooth LE, and the board shows up as a keyboard and
//! mouse on its USB port and, at the same time, as a Bluetooth keyboard and
//! mouse to other computers.
//!
//! Only this file, `platform.rs`, `board.rs` and `classic/` are written for
//! these chips. Everything else is the nRF firmware's own source.
//!
//! On the ESP32-S31, keyboards and mice can also connect over Bluetooth
//! Classic (`classic/`, with the `classic` feature).

#![no_std]
#![no_main]

use core::fmt::Write;
use core::sync::atomic::Ordering;

use embassy_executor::Spawner;
use esp_alloc as _;
use esp_bootloader_esp_idf::partitions;
use esp_hal::clock::{ClockConfig, CpuClock};
use esp_hal::gpio::{Input, InputConfig, Pull};
use esp_hal::rmt::{Rmt, RmtConfig, TxConfig};
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::usb::otg::{embassy_usb_device, Usb};
use esp_radio::ble::controller::BleConnector;
use static_cell::StaticCell;
use trouble_host::prelude::Address;
use {embassy_crypto_rustcrypto as _, esp_log as _};

#[path = "../../fw/src/awake.rs"]
mod awake;
#[path = "../../fw/src/ble/mod.rs"]
mod ble;
mod board;
#[cfg(feature = "classic")]
mod classic;
#[cfg(not(feature = "classic"))]
#[path = "../../fw/src/classic.rs"]
mod classic;
#[path = "../../fw/src/console.rs"]
mod console;
#[path = "../../fw/src/crash.rs"]
mod crash;
#[path = "../../fw/src/csprng.rs"]
mod csprng;
mod platform;
#[path = "../../fw/src/shared.rs"]
mod shared;
#[path = "../../fw/src/store.rs"]
mod store;
#[path = "../../fw/src/ui.rs"]
mod ui;
#[path = "../../fw/src/usb.rs"]
mod usb;

#[cfg(not(any(feature = "esp32s3", feature = "esp32s31")))]
compile_error!("choose a chip: --features esp32s3 or --features esp32s31");
#[cfg(all(feature = "classic", not(feature = "esp32s31")))]
compile_error!("only the ESP32-S31 has a Bluetooth Classic radio: leave out the `classic` feature");

#[cfg(feature = "classic")]
extern crate alloc;

esp_bootloader_esp_idf::esp_app_desc!();

/// Memory for the radio controller and its tasks, which allocate, on top
/// of what the bootloader left behind. A controller that also does
/// Bluetooth Classic takes its connection memory, its buffers and a larger
/// task stack from here, and the Classic host its own state.
const HEAP_BYTES: usize = if cfg!(feature = "classic") { 128 * 1024 } else { 64 * 1024 };

#[esp_hal::main]
async fn main(spawner: Spawner) {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock({
        let mut clocks = ClockConfig::from(CpuClock::max());
        // The radio keeps time between its turns with the main crystal.
        clocks.ble_lp_clk = Some(esp_hal::clock::ll::BleLpClkConfig::Xtal);
        clocks
    }));
    // The debug log goes out on the serial port (UART0), which the kits
    // bring out on their second USB socket.
    esp_log::init_uart!(p);

    shared::RESET_REASONS.store(platform::read_reset_cause(), Ordering::Relaxed);
    platform::paint_stack();
    shared::trace(format_args!("--- started, reset reason {:#x} ---", shared::RESET_REASONS.load(Ordering::Relaxed)));
    crash::init();
    crash::set_stage(0);

    // The memory that the bootloader used is otherwise unused after boot.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: HEAP_BYTES);
    let timers = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timers.timer0);
    platform::start_watchdog(esp_hal::rtc_cntl::Rtc::new(p.RTC_TIMER), 8);
    crash::set_stage(1);
    defmt::info!("vkm {=str} starting on {=str}", shared::VERSION, board::NAME);

    // Identity: the factory-programmed Bluetooth address.
    let mac = esp_hal::efuse::interface_mac_address(esp_hal::efuse::InterfaceMacAddress::Bluetooth);
    let mut addr = [0u8; 6];
    addr.copy_from_slice(mac.as_bytes());
    // The address is kept most significant byte first; Bluetooth wants it
    // the other way round.
    addr.reverse();
    addr[5] |= 0xC0; // static random address
    static SERIAL: StaticCell<heapless::String<16>> = StaticCell::new();
    let serial = SERIAL.init(heapless::String::new());
    for byte in mac.as_bytes() {
        let _ = write!(serial, "{:02X}", byte);
    }

    let (button_pin, led_pin) = board::pins!(p);

    // The serial console is a debug interface: it is part of the USB
    // device only if the stored setting says so, or for this power cycle
    // if the button is held while the board starts. (Hold it only after
    // power is on: held while plugging in, BOOT means "wait for firmware".)
    let button = Input::new(button_pin, InputConfig::default().with_pull(Pull::Up));
    embassy_time::Timer::after_millis(5).await;
    let held = button.is_low();

    // Pairings and settings live in the `nvs` partition of the standard
    // partition table.
    static FLASH: StaticCell<partitions::FlashStorage<'static>> = StaticCell::new();
    let flash = FLASH.init(defmt::unwrap!(esp_hal::flash::Flash::new(p.FLASH, esp_hal::flash::Config::default())));
    let region = {
        let mut table = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
        let table = defmt::unwrap!(partitions::read_partition_table(flash, &mut table));
        let Ok(Some(nvs)) =
            table.find_partition(partitions::PartitionType::Data(partitions::DataPartitionSubType::Nvs))
        else {
            defmt::panic!("the partition table has no nvs partition")
        };
        defmt::unwrap!(nvs.as_flash_region(flash))
    };
    let size = region.capacity() as u32;
    let mut store = store::Store::new(platform::Flash(region), 0..size);
    let stored = store.usb_console().await;
    shared::USB_CONSOLE_STORED.store(stored, Ordering::Relaxed);
    let console = stored || held;
    shared::USB_CONSOLE.store(console, Ordering::Relaxed);
    crash::set_stage(2);

    #[cfg(feature = "esp32s3")]
    let port = Usb::new_fs(p.USB_FS, p.GPIO20, p.GPIO19);
    #[cfg(feature = "esp32s31")]
    let port = Usb::new_hs(p.USB_HS);
    static USB_BUFFER: StaticCell<[u8; 1024]> = StaticCell::new();
    let driver =
        embassy_usb_device::Driver::new(port, USB_BUFFER.init([0; 1024]), embassy_usb_device::Config::default());
    usb::start(spawner, driver, serial.as_str(), console);
    crash::set_stage(3);

    let led = led_pin.map(|pin| {
        static RMT: StaticCell<Rmt<'static, esp_hal::Async>> = StaticCell::new();
        let rmt = RMT.init(defmt::unwrap!(Rmt::new(p.RMT, RmtConfig::default())).into_async());
        let config = TxConfig::default().with_tick_rate(Rate::from_mhz(platform::LED_TICK_MHZ));
        defmt::unwrap!(rmt.async_tx_channel(p.RMT_CH0, config)).with_pin(pin)
    });
    spawner.spawn(defmt::unwrap!(ui::task(platform::Button(button), platform::Leds::new(led))));
    crash::set_stage(4);

    if cfg!(feature = "usb-only") {
        core::future::pending::<()>().await;
    }

    // Bluetooth controller. Starting the radio also starts the chip's
    // source of true random numbers.
    let config = esp_radio::ble::Config::default().with_max_connections(platform::CONTROLLER_LINKS);
    // Any Bluetooth Classic connections make the controller dual-mode.
    #[cfg(feature = "classic")]
    let config = config.with_bredr_max_connections(classic::LINKS);
    let connector = match BleConnector::new(p.BT, config) {
        Ok(connector) => connector,
        Err(e) => defmt::panic!("controller: {}", e),
    };
    let mut seed = [0u8; 32];
    esp_hal::rng::Rng::new().read(&mut seed);
    csprng::seed(seed);
    spawner.spawn(defmt::unwrap!(awake::task()));
    crash::set_stage(5);

    // With Bluetooth Classic, two hosts share the controller.
    #[cfg(feature = "classic")]
    let connector = {
        let (le, classic) = classic::mux::split(connector);
        spawner.spawn(defmt::unwrap!(classic::task(classic)));
        le
    };
    let controller = platform::Controller::new(connector);
    ble::run(controller, store, Address::random(addr)).await
}

/// A switch that locks up is worse than one that blips: log and restart.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    defmt::error!("panic: {}", defmt::Display2Format(info));
    crash::record(format_args!("stage {}: {}", crash::stage(), info));
    platform::restart()
}
