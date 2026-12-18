//! Hardware-independent logic for vkm: HID report descriptor parsing, input
//! translation, routing/switching, HID++ relay bookkeeping and the console.
//!
//! Everything here is `no_std` and unit-tested on the host (`cargo test`).
#![cfg_attr(not(test), no_std)]

pub mod awake;
pub mod console;
pub mod descriptor;
pub mod hidpp;
pub mod hotkey;
pub mod report;
pub mod router;
