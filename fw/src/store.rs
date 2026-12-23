//! Pairings and settings in a few pages of flash that are set aside for them.

use core::ops::Range;

use heapless::{String, Vec};
use sequential_storage::cache::NoCache;
use sequential_storage::map::{MapConfig, MapStorage, PostcardValue};
use serde::{Deserialize, Serialize};
use trouble_host::prelude::*;
use vkm_core::hotkey::{Trigger, MAX_HOTKEYS};

use crate::platform::Flash;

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

/// A paired Bluetooth Classic keyboard or mouse (ESP32-S31 only).
#[derive(Clone, Serialize, Deserialize)]
pub struct ClassicRecord {
    pub addr: [u8; 6],
    /// The link key, and what kind the controller said it is.
    pub key: [u8; 16],
    pub kind: u8,
    pub name: String<24>,
}

impl PostcardValue<'_> for ClassicRecord {}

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
    /// The device in this slot, if it is a Bluetooth Classic one.
    Classic(usize),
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
            Key::Classic(n) => 0x40 + n as u8,
        }
    }
}

pub struct Store {
    map: MapStorage<u8, Flash, NoCache>,
    buf: [u8; 384],
}

impl Store {
    /// `range` is the part of the flash that is ours, in whole pages.
    pub fn new(flash: Flash, range: Range<u32>) -> Self {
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

    pub async fn classic(&mut self, key: Key) -> Option<ClassicRecord> {
        self.map.fetch_item::<ClassicRecord>(&mut self.buf, &key.raw()).await.ok().flatten()
    }

    pub async fn save_classic(&mut self, key: Key, record: &ClassicRecord) {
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

    /// `None` if it was never stored.
    pub async fn hotkeys(&mut self) -> Option<Hotkeys> {
        self.map.fetch_item::<Hotkeys>(&mut self.buf, &Key::Hotkeys.raw()).await.ok().flatten()
    }

    pub async fn save_hotkeys(&mut self, hotkeys: &Hotkeys) {
        if self.map.store_item(&mut self.buf, &Key::Hotkeys.raw(), hotkeys).await.is_err() {
            defmt::error!("store: could not write the hotkeys");
        }
    }

    pub async fn awake(&mut self) -> Option<Awake> {
        self.map.fetch_item::<Awake>(&mut self.buf, &Key::Awake.raw()).await.ok().flatten()
    }

    pub async fn save_awake(&mut self, awake: &Awake) {
        if self.map.store_item(&mut self.buf, &Key::Awake.raw(), awake).await.is_err() {
            defmt::error!("store: could not write the keep-awake setting");
        }
    }

    pub async fn byte(&mut self, key: Key) -> Option<u8> {
        self.map.fetch_item::<Byte>(&mut self.buf, &key.raw()).await.ok().flatten().map(|b| b.0)
    }

    pub async fn save_byte(&mut self, key: Key, value: u8) {
        if self.map.store_item(&mut self.buf, &key.raw(), &Byte(value)).await.is_err() {
            defmt::error!("store: could not write setting {}", key.raw());
        }
    }

    pub async fn radio(&mut self) -> Option<Radio> {
        self.map.fetch_item::<Radio>(&mut self.buf, &Key::Radio.raw()).await.ok().flatten()
    }

    pub async fn save_radio(&mut self, radio: &Radio) {
        if self.map.store_item(&mut self.buf, &Key::Radio.raw(), radio).await.is_err() {
            defmt::error!("store: could not write the radio settings");
        }
    }
}
