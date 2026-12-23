//! Which pins the button and the LED are on. Change this file for a board
//! other than Espressif's own development kits.
//!
//! USB is not here because it has no choice of pins: GPIO19/20 on the
//! ESP32-S3 (the port marked "USB" on the kit), and the high-speed port's
//! own pins on the ESP32-S31.

/// Takes the pins out of the peripherals: `(button, Option<led>)`.
///
/// * The button connects its pin to ground; the pin's pull-up is switched
///   on. On the kits it is the one marked BOOT.
/// * The LED is one addressable colour LED (WS2812 or SK6812). `None` for
///   a board without one.
#[cfg(feature = "esp32s3")]
macro_rules! pins {
    ($p:ident) => {{
        // ESP32-S3-DevKitC-1: BOOT is GPIO0. The colour LED is on GPIO48,
        // or on GPIO38 from board version 1.1 on.
        #[cfg(not(feature = "devkitc-v1-1"))]
        let led = $p.GPIO48;
        #[cfg(feature = "devkitc-v1-1")]
        let led = $p.GPIO38;
        ($p.GPIO0, Some(led))
    }};
}

#[cfg(feature = "esp32s31")]
macro_rules! pins {
    ($p:ident) => {{
        // BOOT is GPIO61, the pin the chip itself reads at reset. Which pin
        // a kit's colour LED is on was not known when this was written, so
        // there is none: put `Some($p.GPIOnn)` here once you know it.
        ($p.GPIO61, None::<esp_hal::peripherals::GPIO0<'static>>)
    }};
}

pub(crate) use pins;

/// What the consoles call the board.
#[cfg(feature = "esp32s3")]
pub const NAME: &str = "ESP32-S3";
#[cfg(feature = "esp32s31")]
pub const NAME: &str = "ESP32-S31";
