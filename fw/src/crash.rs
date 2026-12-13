//! Remembers why the firmware last crashed.
//!
//! The message is written to a corner of RAM that start-up code leaves
//! alone, so it survives the restart that follows and can be shown on the
//! console afterwards. It is lost when the dongle is unplugged.

use core::fmt::{self, Write};
use core::mem::MaybeUninit;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicU8, Ordering};

#[repr(C)]
struct Record {
    magic: u32,
    len: u32,
    stage: u32,
    text: [u8; 240],
}

/// Written by the crash; not yet seen by a boot.
const FRESH: u32 = 0xC4A5_0001;
/// Carried over from an earlier boot.
const SEEN: u32 = 0xC4A5_0002;

#[link_section = ".uninit.vkm_crash"]
static mut RECORD: MaybeUninit<Record> = MaybeUninit::uninit();

const NONE: u8 = 0;
const NEW: u8 = 1;
const OLD: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(NONE);

/// Call once at boot. True if the previous run ended in a crash.
pub fn init() -> bool {
    let record = addr_of_mut!(RECORD).cast::<Record>();
    // SAFETY: plain integers at a valid address; any bit pattern is fine.
    let magic = unsafe { addr_of_mut!((*record).magic).read_volatile() };
    let state = match magic {
        FRESH => NEW,
        SEEN => OLD,
        _ => NONE,
    };
    if state == NEW {
        unsafe { addr_of_mut!((*record).magic).write_volatile(SEEN) };
    }
    STATE.store(state, Ordering::Relaxed);
    state == NEW
}

/// The last crash message, if one is on record.
pub fn text() -> Option<&'static str> {
    if STATE.load(Ordering::Relaxed) == NONE {
        return None;
    }
    // SAFETY: only written by `record`, which never returns to running code.
    let record = unsafe { &*addr_of_mut!(RECORD).cast::<Record>() };
    let len = (record.len as usize).min(record.text.len());
    Some(core::str::from_utf8(&record.text[..len]).unwrap_or("(unreadable)"))
}

struct Cursor {
    at: usize,
}

impl Write for Cursor {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let record = addr_of_mut!(RECORD).cast::<Record>();
        for byte in s.bytes() {
            if self.at == 240 {
                break;
            }
            // SAFETY: in bounds; nothing else runs during a crash.
            unsafe { addr_of_mut!((*record).text).cast::<u8>().add(self.at).write(byte) };
            self.at += 1;
        }
        Ok(())
    }
}

/// Store a crash message for the next boot. Only for code about to restart.
pub fn record(args: fmt::Arguments<'_>) {
    let mut cursor = Cursor { at: 0 };
    let _ = cursor.write_fmt(args);
    let record = addr_of_mut!(RECORD).cast::<Record>();
    // SAFETY: as above.
    unsafe {
        addr_of_mut!((*record).len).write_volatile(cursor.at as u32);
        addr_of_mut!((*record).magic).write_volatile(FRESH);
    }
}

/// Note how far start-up has got, for the crash message and for the
/// bring-up watchdog, which has nothing else to go on after its reset.
pub fn set_stage(stage: u32) {
    let record = addr_of_mut!(RECORD).cast::<Record>();
    // SAFETY: a plain integer at a valid address.
    unsafe { addr_of_mut!((*record).stage).write_volatile(stage) };
}

pub fn stage() -> u32 {
    let record = addr_of_mut!(RECORD).cast::<Record>();
    // SAFETY: as above; garbage after power-up is acceptable to callers.
    unsafe { addr_of_mut!((*record).stage).read_volatile() }
}
