//! Bluetooth Classic keyboards and mice: not on this chip.
//!
//! The nRF52840 and the ESP32-S3 have a Bluetooth LE radio only. The
//! ESP32-S31 firmware has `fw-esp/src/classic` in the place of this file.

use heapless::String;

use crate::store::ClassicRecord;

/// Whether Bluetooth Classic devices can be used at all.
pub const AVAILABLE: bool = false;

/// A device that answered a search.
pub struct Found {
    pub addr: [u8; 6],
    pub name: String<24>,
    pub rssi: i8,
}

/// Makes the stored pairing of `slot` known (at start).
pub fn restore(_slot: usize, _record: &ClassicRecord) {}

/// What is to be stored about the device in `slot`.
pub fn record(_slot: usize) -> Option<ClassicRecord> {
    None
}

/// Starts a search of about `seconds`.
pub fn scan(_seconds: u8) {}

/// Returns when the search is over.
pub async fn scan_done() {}

/// The devices the last search found, numbered from 0.
pub fn found(_index: usize) -> Option<Found> {
    None
}

/// Starts pairing with a found device, for `slot`. False if that cannot be tried now.
pub fn pair(_index: usize, _slot: usize) -> bool {
    false
}

/// Forgets the device in `slot`. False if there was none.
pub fn forget(_slot: usize) -> bool {
    false
}
