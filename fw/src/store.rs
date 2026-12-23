//! Pairings and settings in the last three pages of application flash.

use core::ops::Range;

use heapless::{String, Vec};
use nrf_mpsl::Flash;
use sequential_storage::cache::NoCache;
use sequential_storage::map::{MapConfig, MapStorage, PostcardValue, Value};
use serde::{Deserialize, Serialize};
use trouble_host::prelude::*;
use vkm_core::hotkey::{Trigger, MAX_HOTKEYS};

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
    /// The one switch key of earlier firmware, all zero for none. Only read,
    /// to turn it into a hotkey.
    pub trigger: [u8; 3],
}

impl PostcardValue<'_> for Settings {}

/// A single yes/no setting.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Flag(pub bool);

impl PostcardValue<'_> for Flag {}

/// Remapped or diverted buttons per device.
pub const REMAPS: usize = 6;

/// Button remaps of a Logitech device: (control, acts as), where "acts as"
/// is another control or one of `vkm_core::hotkey::divert`.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ButtonMaps {
    pub maps: Vec<(u16, u16), REMAPS>,
}

impl PostcardValue<'_> for ButtonMaps {}

/// Hotkeys as (slot, trigger, what it does).
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Hotkeys {
    pub keys: Vec<(u8, [u8; Trigger::BYTES], u8), MAX_HOTKEYS>,
}

impl PostcardValue<'_> for Hotkeys {}

/// Keep-awake; the modes are `AwakeMode` as numbers.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Awake {
    pub mode: u8,
    pub last_mode: u8,
    pub seconds: u16,
}

impl PostcardValue<'_> for Awake {}

/// A setting of one byte. Each has a key of its own: a field added to a
/// record that earlier firmware wrote would make that record unreadable.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Byte(pub u8);

impl PostcardValue<'_> for Byte {}

/// See `ble::radio`.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Radio {
    pub slot_us: u16,
    pub rhythm: bool,
}

impl PostcardValue<'_> for Radio {}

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
    Hotkeys,
    Awake,
    /// What hosts are kept awake with (`AwakeWith` as a byte).
    AwakeInput,
    /// The Bluetooth hosts that are disabled, bit n for slot n.
    HostsOff,
    /// The hosts that are kept awake (`vkm_core::awake::ALL_HOSTS`).
    AwakeHosts,
    Radio,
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
            Key::Hotkeys => 0x04,
            Key::Awake => 0x05,
            Key::Radio => 0x06,
            Key::AwakeInput => 0x07,
            Key::HostsOff => 0x08,
            Key::AwakeHosts => 0x09,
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

    /// `None` if it was never stored, or cannot be read.
    async fn load<T: for<'d> Value<'d>>(&mut self, key: Key) -> Option<T> {
        match self.map.fetch_item::<T>(&mut self.buf, &key.raw()).await {
            Ok(value) => value,
            Err(_) => {
                defmt::warn!("store: could not read record {=u8:x}", key.raw());
                None
            }
        }
    }

    async fn save<T: for<'d> Value<'d>>(&mut self, key: Key, value: &T) {
        if self.map.store_item(&mut self.buf, &key.raw(), value).await.is_err() {
            defmt::error!("store: could not write record {=u8:x}", key.raw());
        }
    }

    pub async fn remove(&mut self, key: Key) {
        if self.map.remove_item(&mut self.buf, &key.raw()).await.is_err() {
            defmt::error!("store: could not remove record {=u8:x}", key.raw());
        }
    }

    pub async fn peer(&mut self, key: Key) -> Option<PeerRecord> {
        self.load(key).await
    }

    pub async fn save_peer(&mut self, key: Key, record: &PeerRecord) {
        self.save(key, record).await
    }

    pub async fn buttons(&mut self, key: Key) -> ButtonMaps {
        self.load(key).await.unwrap_or_default()
    }

    pub async fn save_buttons(&mut self, key: Key, maps: &ButtonMaps) {
        self.save(key, maps).await
    }

    pub async fn recent(&mut self) -> Option<RecentOrder> {
        self.load(Key::Recent).await
    }

    pub async fn save_recent(&mut self, recent: &RecentOrder) {
        self.save(Key::Recent, recent).await
    }

    pub async fn usb_console(&mut self) -> bool {
        self.load(Key::UsbConsole).await.map_or(USB_CONSOLE_DEFAULT, |Flag(on)| on)
    }

    pub async fn save_usb_console(&mut self, on: bool) {
        self.save(Key::UsbConsole, &Flag(on)).await
    }

    pub async fn settings(&mut self) -> Settings {
        self.load(Key::Settings).await.unwrap_or_default()
    }

    /// `None` if it was never stored.
    pub async fn hotkeys(&mut self) -> Option<Hotkeys> {
        self.load(Key::Hotkeys).await
    }

    pub async fn save_hotkeys(&mut self, hotkeys: &Hotkeys) {
        self.save(Key::Hotkeys, hotkeys).await
    }

    pub async fn awake(&mut self) -> Option<Awake> {
        self.load(Key::Awake).await
    }

    pub async fn save_awake(&mut self, awake: &Awake) {
        self.save(Key::Awake, awake).await
    }

    pub async fn byte(&mut self, key: Key) -> Option<u8> {
        self.load(key).await.map(|Byte(value)| value)
    }

    pub async fn save_byte(&mut self, key: Key, value: u8) {
        self.save(key, &Byte(value)).await
    }

    pub async fn radio(&mut self) -> Option<Radio> {
        self.load(Key::Radio).await
    }

    pub async fn save_radio(&mut self, radio: &Radio) {
        self.save(Key::Radio, radio).await
    }
}
