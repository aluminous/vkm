//! Pairings and settings in the last three pages of application flash.

use core::ops::Range;

use heapless::{String, Vec};
use nrf_mpsl::Flash;
use sequential_storage::cache::NoCache;
use sequential_storage::map::{MapConfig, MapStorage, PostcardValue};
use serde::{Deserialize, Serialize};
use trouble_host::prelude::*;

/// Largest serialized client attribute table kept for a host.
pub const CCCD_MAX: usize = 64;

/// A paired keyboard, mouse or host.
#[derive(Clone, Serialize, Deserialize)]
pub struct PeerRecord {
    pub bond: BondInformation,
    /// Address the peer had when it was paired.
    pub addr: Address,
    pub name: String<24>,
    /// For hosts: which notifications the host has switched on. A bonded
    /// host expects these to survive a reconnect, and a power cycle.
    pub cccd: Vec<u8, CCCD_MAX>,
}

impl PostcardValue<'_> for PeerRecord {}

/// What a dongle that has never been told otherwise does about the USB
/// serial console.
pub const USB_CONSOLE_DEFAULT: bool = false;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Settings {
    /// `vkm_core::router::Trigger::to_bytes`, all zero for none.
    pub trigger: [u8; 3],
}

impl PostcardValue<'_> for Settings {}

/// A single yes/no setting.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Flag(pub bool);

impl PostcardValue<'_> for Flag {}

/// Button remaps of a Logitech device: (control, acts as).
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ButtonMaps {
    pub maps: Vec<(u16, u16), 4>,
}

impl PostcardValue<'_> for ButtonMaps {}

/// Hosts in order of use, most recent first (`shared::recent_order`).
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct RecentOrder {
    pub order: [u8; crate::shared::TARGETS],
}

impl PostcardValue<'_> for RecentOrder {}

#[derive(Clone, Copy)]
pub enum Key {
    Settings,
    Recent,
    /// Whether the USB device includes the serial console.
    UsbConsole,
    Device(usize),
    Host(usize),
    /// Button remaps of the device in this slot.
    Buttons(usize),
}

impl Key {
    fn raw(self) -> u8 {
        match self {
            Key::Settings => 0x01,
            Key::Recent => 0x02,
            Key::UsbConsole => 0x03,
            Key::Device(n) => 0x10 + n as u8,
            Key::Host(n) => 0x20 + n as u8,
            Key::Buttons(n) => 0x30 + n as u8,
        }
    }
}

pub struct Store {
    map: MapStorage<u8, Flash<'static>, NoCache>,
    buf: [u8; 384],
}

impl Store {
    pub fn new(flash: Flash<'static>) -> Self {
        extern "C" {
            static __storage_start: u8;
            static __storage_end: u8;
        }
        let range: Range<u32> =
            (core::ptr::addr_of!(__storage_start) as u32)..(core::ptr::addr_of!(__storage_end) as u32);
        Self {
            map: MapStorage::new(flash, MapConfig::new(range), NoCache::new()),
            buf: [0; 384],
        }
    }

    pub async fn peer(&mut self, key: Key) -> Option<PeerRecord> {
        match self.map.fetch_item::<PeerRecord>(&mut self.buf, &key.raw()).await {
            Ok(record) => record,
            Err(_) => {
                defmt::warn!("store: could not read record {=u8:x}", key.raw());
                None
            }
        }
    }

    pub async fn save_peer(&mut self, key: Key, record: &PeerRecord) {
        if self.map.store_item(&mut self.buf, &key.raw(), record).await.is_err() {
            defmt::error!("store: could not write record {=u8:x}", key.raw());
        }
    }

    pub async fn remove(&mut self, key: Key) {
        if self.map.remove_item(&mut self.buf, &key.raw()).await.is_err() {
            defmt::error!("store: could not remove record {=u8:x}", key.raw());
        }
    }

    pub async fn buttons(&mut self, key: Key) -> ButtonMaps {
        match self.map.fetch_item::<ButtonMaps>(&mut self.buf, &key.raw()).await {
            Ok(Some(maps)) => maps,
            _ => ButtonMaps::default(),
        }
    }

    pub async fn save_buttons(&mut self, key: Key, maps: &ButtonMaps) {
        if self.map.store_item(&mut self.buf, &key.raw(), maps).await.is_err() {
            defmt::error!("store: could not write record {=u8:x}", key.raw());
        }
    }

    pub async fn recent(&mut self) -> Option<RecentOrder> {
        self.map.fetch_item::<RecentOrder>(&mut self.buf, &Key::Recent.raw()).await.ok().flatten()
    }

    pub async fn save_recent(&mut self, recent: &RecentOrder) {
        if self.map.store_item(&mut self.buf, &Key::Recent.raw(), recent).await.is_err() {
            defmt::error!("store: could not write the host order");
        }
    }

    pub async fn usb_console(&mut self) -> bool {
        match self.map.fetch_item::<Flag>(&mut self.buf, &Key::UsbConsole.raw()).await {
            Ok(Some(flag)) => flag.0,
            _ => USB_CONSOLE_DEFAULT,
        }
    }

    pub async fn save_usb_console(&mut self, on: bool) {
        if self.map.store_item(&mut self.buf, &Key::UsbConsole.raw(), &Flag(on)).await.is_err() {
            defmt::error!("store: could not write the usb console setting");
        }
    }

    pub async fn settings(&mut self) -> Settings {
        match self.map.fetch_item::<Settings>(&mut self.buf, &Key::Settings.raw()).await {
            Ok(Some(settings)) => settings,
            _ => Settings::default(),
        }
    }

    pub async fn save_settings(&mut self, settings: &Settings) {
        if self.map.store_item(&mut self.buf, &Key::Settings.raw(), settings).await.is_err() {
            defmt::error!("store: could not write settings");
        }
    }
}
