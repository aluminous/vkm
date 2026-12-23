//! A Bluetooth Classic (BR/EDR) HID host: what vkm needs to use keyboards
//! and mice that do not speak Bluetooth LE.
//!
//! Nothing here does I/O or knows about a chip. [`Host`] is given the HCI
//! events and ACL data that arrive from a controller and hands back the HCI
//! commands and ACL data to send, so it runs the same on the ESP32-S31 and
//! against a virtual controller on a PC (`examples/sim.rs`).
//!
//! * [`host`]: connections, pairing, the HID channels and their reports.
//! * [`sdp`]: asking a device for its HID report descriptor.
//! * [`hci`]: the HCI commands and events used, as bytes.
//! * [`route`]: sharing one dual-mode controller with a Bluetooth LE host.

#![no_std]

pub mod hci;
pub mod host;
pub mod route;
pub mod sdp;

pub use host::{App, Bond, Found, Host, Notice};
