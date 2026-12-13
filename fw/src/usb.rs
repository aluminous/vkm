//! The USB side: a composite device with
//!
//! * interface 0 — boot keyboard,
//! * interface 1 — mouse + consumer control,
//! * interface 2 — HID++ long messages,
//! * interfaces 3/4 — CDC-ACM serial port carrying the console, only when
//!   the console is switched on (`console usb on`, or the button held
//!   while plugging in).
//!
//! The descriptors are fixed, so the host sees the same device no matter
//! which keyboards and mice are connected upstream, or where input is
//! currently being sent.

use core::sync::atomic::Ordering;

use embassy_executor::Spawner;
use embassy_futures::join::join;
use embassy_futures::select::{select3, Either, Either3};
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_nrf::usb::Driver;
use embassy_usb::class::cdc_acm::device::{CdcAcmClass, Config as CdcConfig, State as CdcState};
use embassy_usb::class::hid::device::{
    Config as HidConfig, HidReader, HidReaderWriter, HidWriter, RequestHandler, State as HidState,
};
use embassy_usb::class::hid::{HidBootProtocol, HidSubclass, ReportId};
use embassy_usb::control::OutResponse;
use embassy_usb::{Builder, Config, Handler, UsbDevice};
use static_cell::StaticCell;
use vkm_core::console::LineEditor;
use vkm_core::hidpp::{Message, Origin};
use vkm_core::report::{
    Out, HIDPP_LONG_LEN, RID_CONSUMER, RID_HIDPP_LONG, RID_MOUSE, USB_HIDPP_DESC, USB_KEYBOARD_DESC, USB_POINTER_DESC,
};

use crate::console;
use crate::shared::{self, Console, CONSOLE_USB, CONSOLE_USB_OPEN, HIDPP_TO_USB, USB_OUT};

pub type UsbDriver = Driver<'static, &'static SoftwareVbusDetect>;

/// pid.codes test VID/PID, for devices that are not distributed. Change
/// these if you have your own.
const VID: u16 = 0x1209;
const PID: u16 = 0x0001;
/// The same device without the serial console. A different ID, so that a
/// host does not apply what it remembers of one layout to the other.
const PID_HID_ONLY: u16 = 0x0002;

struct DeviceHandler;

impl Handler for DeviceHandler {
    fn configured(&mut self, configured: bool) {
        set_ready(configured);
    }

    fn suspended(&mut self, suspended: bool) {
        set_ready(!suspended);
    }

    fn reset(&mut self) {
        set_ready(false);
    }
}

fn set_ready(ready: bool) {
    let changed = shared::with_status(|s| core::mem::replace(&mut s.usb_ready, ready) != ready);
    if !changed {
        return;
    }
    if ready {
        while USB_OUT.try_receive().is_ok() {}
        // Coming back to a host that was the last one standing.
        if !shared::target_ready(shared::active_target()) {
            let _ = shared::switch(vkm_core::console::SwitchTo::Usb);
        }
    } else {
        shared::target_lost(0);
    }
    shared::log(format_args!("usb host {}", if ready { "ready" } else { "gone" }));
}

/// Receives the keyboard LED report (caps lock and friends).
struct KeyboardHandler;

impl RequestHandler for KeyboardHandler {
    fn set_report(&mut self, id: ReportId, data: &[u8]) -> OutResponse {
        if let (ReportId::Out(_), Some(leds)) = (id, data.first()) {
            shared::host_leds(0, *leds);
        }
        OutResponse::Accepted
    }
}

/// Receives HID++ messages sent with a control transfer instead of the
/// interrupt OUT endpoint.
struct HidppHandler;

impl RequestHandler for HidppHandler {
    fn set_report(&mut self, _id: ReportId, data: &[u8]) -> OutResponse {
        hidpp_from_usb(data);
        OutResponse::Accepted
    }
}

fn hidpp_from_usb(data: &[u8]) {
    // With or without the leading report ID.
    let payload = match data {
        [RID_HIDPP_LONG, rest @ ..] if rest.len() == HIDPP_LONG_LEN => rest,
        _ if data.len() == HIDPP_LONG_LEN => data,
        _ => return,
    };
    let mut msg: Message = [0; HIDPP_LONG_LEN];
    msg.copy_from_slice(payload);
    shared::hidpp_from_host(Origin::Host(0), msg);
}

pub fn start(spawner: Spawner, driver: UsbDriver, serial: &'static str, console: bool) {
    let mut config = Config::new(VID, if console { PID } else { PID_HID_ONLY });
    if !console {
        // Three plain HID interfaces: no interface associations needed,
        // and the class is given per interface.
        config.device_class = 0;
        config.device_sub_class = 0;
        config.device_protocol = 0;
        config.composite_with_iads = false;
    }
    config.manufacturer = Some("vkm");
    config.product = Some("vkm keyboard/mouse switch");
    config.serial_number = Some(serial);
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 64]> = StaticCell::new();
    static MSOS_DESC: StaticCell<[u8; 64]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 128]> = StaticCell::new();
    static DEVICE_HANDLER: StaticCell<DeviceHandler> = StaticCell::new();
    static KEYBOARD_HANDLER: StaticCell<KeyboardHandler> = StaticCell::new();
    static HIDPP_HANDLER: StaticCell<HidppHandler> = StaticCell::new();
    static KEYBOARD_STATE: StaticCell<HidState> = StaticCell::new();
    static POINTER_STATE: StaticCell<HidState> = StaticCell::new();
    static HIDPP_STATE: StaticCell<HidState> = StaticCell::new();
    static SERIAL_STATE: StaticCell<CdcState> = StaticCell::new();

    let mut builder = Builder::new(
        driver,
        config,
        CONFIG_DESC.init([0; 256]),
        BOS_DESC.init([0; 64]),
        MSOS_DESC.init([0; 64]),
        CONTROL_BUF.init([0; 128]),
    );
    builder.handler(DEVICE_HANDLER.init(DeviceHandler));

    let keyboard = HidReaderWriter::<_, 1, 8>::new(
        &mut builder,
        KEYBOARD_STATE.init(HidState::new()),
        HidConfig {
            report_descriptor: &USB_KEYBOARD_DESC,
            request_handler: Some(KEYBOARD_HANDLER.init(KeyboardHandler)),
            poll_ms: 1,
            max_packet_size: 8,
            hid_subclass: HidSubclass::Boot,
            hid_boot_protocol: HidBootProtocol::Keyboard,
            interface_name: None,
        },
    );
    let pointer = HidWriter::<_, 8>::new(
        &mut builder,
        POINTER_STATE.init(HidState::new()),
        HidConfig {
            report_descriptor: &USB_POINTER_DESC,
            request_handler: None,
            poll_ms: 1,
            max_packet_size: 8,
            hid_subclass: HidSubclass::No,
            hid_boot_protocol: HidBootProtocol::None,
            interface_name: None,
        },
    );
    let hidpp = HidReaderWriter::<_, 20, 20>::new(
        &mut builder,
        HIDPP_STATE.init(HidState::new()),
        HidConfig {
            report_descriptor: &USB_HIDPP_DESC,
            request_handler: Some(HIDPP_HANDLER.init(HidppHandler)),
            poll_ms: 2,
            max_packet_size: 32,
            hid_subclass: HidSubclass::No,
            hid_boot_protocol: HidBootProtocol::None,
            interface_name: None,
        },
    );
    let serial = console.then(|| CdcAcmClass::new(&mut builder, SERIAL_STATE.init(CdcState::new()), CdcConfig::new()));

    let (keyboard_reader, keyboard_writer) = keyboard.split();
    spawner.spawn(defmt::unwrap!(device_task(builder.build())));
    spawner.spawn(defmt::unwrap!(report_task(keyboard_writer, pointer)));
    spawner.spawn(defmt::unwrap!(keyboard_led_task(keyboard_reader)));
    spawner.spawn(defmt::unwrap!(hidpp_task(hidpp)));
    if let Some(serial) = serial {
        spawner.spawn(defmt::unwrap!(serial_task(serial)));
    }
}

#[embassy_executor::task]
async fn device_task(mut device: UsbDevice<'static, UsbDriver>) -> ! {
    device.run().await
}

/// Sends keyboard, mouse and consumer reports to the USB host.
#[embassy_executor::task]
async fn report_task(mut keyboard: HidWriter<'static, UsbDriver, 8>, mut pointer: HidWriter<'static, UsbDriver, 8>) -> ! {
    loop {
        // A failed write means the host went away; the report is stale by
        // the time it is back, so it is simply dropped.
        match USB_OUT.receive().await {
            Out::Keyboard(k) => {
                let _ = keyboard.write(&k.to_bytes()).await;
            }
            Out::Mouse(m) => {
                let mut report = [RID_MOUSE; 8];
                report[1..].copy_from_slice(&m.to_bytes());
                let _ = pointer.write(&report).await;
            }
            Out::Consumer(c) => {
                let mut report = [RID_CONSUMER; 5];
                report[1..].copy_from_slice(&c.to_bytes());
                let _ = pointer.write(&report).await;
            }
        }
    }
}

#[embassy_executor::task]
async fn keyboard_led_task(reader: HidReader<'static, UsbDriver, 1>) -> ! {
    reader.run(false, &mut KeyboardHandler).await
}

#[embassy_executor::task]
async fn hidpp_task(hidpp: HidReaderWriter<'static, UsbDriver, 20, 20>) -> ! {
    let (mut reader, mut writer) = hidpp.split();
    let from_host = async {
        let mut buf = [0u8; 20];
        loop {
            match reader.read(&mut buf).await {
                Ok(n) => hidpp_from_usb(&buf[..n]),
                // Not configured yet, or an oversized report: wait and retry.
                Err(_) => embassy_time::Timer::after_millis(50).await,
            }
        }
    };
    let to_host = async {
        loop {
            let msg = HIDPP_TO_USB.receive().await;
            let mut report = [RID_HIDPP_LONG; 20];
            report[1..].copy_from_slice(&msg);
            let _ = writer.write(&report).await;
        }
    };
    join(from_host, to_host).await.0
}

/// The console on the CDC-ACM serial port.
#[embassy_executor::task]
async fn serial_task(serial: CdcAcmClass<'static, UsbDriver>) -> ! {
    let (mut tx, mut rx, control) = serial.split_with_control();

    let lines = async {
        let mut editor = LineEditor::new();
        let mut out = Console::Usb;
        let mut buf = [0u8; 64];
        loop {
            let read = match select3(rx.read_packet(&mut buf), control.control_changed(), shared::REDRAW_USB.wait()).await {
                Either3::First(read) => Either::First(read),
                Either3::Second(()) => Either::Second(()),
                Either3::Third(()) => {
                    if CONSOLE_USB_OPEN.load(Ordering::Relaxed) {
                        editor.redraw(&mut out);
                    }
                    continue;
                }
            };
            let was_open = CONSOLE_USB_OPEN.load(Ordering::Relaxed);
            // Some terminals never raise DTR: typing also opens the console.
            let open = control.dtr() || matches!(read, Either::First(Ok(n)) if n > 0);
            if open && !was_open {
                let mut stale = [0u8; 64];
                while CONSOLE_USB.try_read(&mut stale).is_ok() {}
                CONSOLE_USB_OPEN.store(true, Ordering::Relaxed);
                console::banner(&mut out);
                editor.redraw(&mut out);
            } else if !control.dtr() && matches!(read, Either::Second(())) {
                CONSOLE_USB_OPEN.store(false, Ordering::Relaxed);
            }
            match read {
                Either::First(Ok(n)) => {
                    for byte in &buf[..n] {
                        if let Some(line) = editor.feed(*byte, &mut out) {
                            console::execute(out, &line);
                            editor.redraw(&mut out);
                        }
                    }
                }
                // Endpoint disabled: the cable was pulled or the host reset us.
                Either::First(Err(_)) => {
                    CONSOLE_USB_OPEN.store(false, Ordering::Relaxed);
                    rx.wait_connection().await;
                }
                Either::Second(()) => {}
            }
        }
    };

    let output = async {
        // One byte short of a full packet, so every write ends the transfer.
        let mut buf = [0u8; 63];
        loop {
            let n = CONSOLE_USB.read(&mut buf).await;
            if tx.write_packet(&buf[..n]).await.is_err() {
                tx.wait_connection().await;
            }
        }
    };

    join(lines, output).await.0
}
