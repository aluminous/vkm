//! State and queues shared between the USB, Bluetooth, console and UI tasks.

use core::cell::RefCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::channel::Channel;
use embassy_sync::pipe::Pipe;
use embassy_sync::signal::Signal;
use heapless::{String, Vec};
use vkm_core::console::SwitchTo;
use vkm_core::descriptor::Layout;
use vkm_core::hidpp::{HidppRelay, Message, Origin};
use vkm_core::report::{MouseReport, Out};
use vkm_core::router::{Action, Router, Sink, Trigger};

/// Paired keyboards and mice.
pub const MAX_DEVICES: usize = 3;
/// Paired Bluetooth hosts. The USB host is always present in addition.
pub const MAX_BLE_HOSTS: usize = 4;
/// Hosts input can be sent to: 0 is USB, 1.. are Bluetooth hosts.
pub const TARGETS: usize = 1 + MAX_BLE_HOSTS;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

type M = CriticalSectionRawMutex;

/// Reports for the USB host.
pub static USB_OUT: Channel<M, Out, 32> = Channel::new();
/// Reports for each Bluetooth host.
pub static BLE_OUT: [Channel<M, Out, 32>; MAX_BLE_HOSTS] = [const { Channel::new() }; MAX_BLE_HOSTS];

/// HID++ messages on their way to an upstream device.
pub static HIDPP_TO_DEVICE: [Channel<M, Message, 4>; MAX_DEVICES] = [const { Channel::new() }; MAX_DEVICES];
/// HID++ messages on their way to the USB host.
pub static HIDPP_TO_USB: Channel<M, Message, 8> = Channel::new();
/// HID++ messages on their way to a Bluetooth host.
pub static HIDPP_TO_BLE: [Channel<M, Message, 8>; MAX_BLE_HOSTS] = [const { Channel::new() }; MAX_BLE_HOSTS];

/// Answers to HID++ requests the firmware itself is waiting for.
pub static HIDPP_REPLY: Channel<M, Message, 4> = Channel::new();
pub static HIDPP_WAITING: AtomicBool = AtomicBool::new(false);

/// Buttons of a Logitech device that switch hosts. The device reports
/// them in HID++ messages ("diverted") instead of as button presses.
#[derive(Clone, Copy)]
struct Diverted {
    /// Where the device keeps its button feature; 0 = nothing diverted.
    feature: u8,
    cids: [u16; 4],
    down: bool,
}

static DIVERTED: Mutex<M, RefCell<[Diverted; MAX_DEVICES]>> =
    Mutex::new(RefCell::new([Diverted { feature: 0, cids: [0; 4], down: false }; MAX_DEVICES]));

/// Set which controls of the device in `slot` switch hosts.
pub fn set_diverted(slot: usize, feature: u8, cids: [u16; 4]) {
    DIVERTED.lock(|d| {
        let d = &mut d.borrow_mut()[slot];
        d.feature = if cids == [0; 4] { 0 } else { feature };
        d.cids = cids;
        d.down = false;
    });
}

/// When a diverted switch button went down, in milliseconds since boot
/// (never 0); 0 while none is held.
static SWITCH_HELD_SINCE: AtomicU32 = AtomicU32::new(0);
/// Holding the switch button this long opens pairing for a new host.
const LONG_PRESS_MS: u32 = 2000;

/// Called regularly: turns a long hold of a diverted switch button into
/// "let a new Bluetooth host pair", as holding the dongle's own button does.
pub fn switch_button_tick() {
    let since = SWITCH_HELD_SINCE.load(Ordering::Relaxed);
    let now = embassy_time::Instant::now().as_millis() as u32;
    if since == 0 || now.wrapping_sub(since) < LONG_PRESS_MS {
        return;
    }
    SWITCH_HELD_SINCE.store(0, Ordering::Relaxed);
    // The press itself switched hosts straight away: take that back.
    let origin = RECENT.lock(|r| {
        let mut r = r.borrow_mut();
        r.presses = 0;
        r.order = r.start;
        r.start[0]
    });
    let _ = switch_to(origin);
    RECENT_CHANGED.signal(());
    let _ = BLE_CMD.try_send(BleCmd::HostPairing);
    announce(format_args!("switch button held: open for a new Bluetooth host for 2 minutes"));
}

/// If `msg` reports diverted buttons that are ours, returns whether one
/// of them has just been pressed, and whether one is held now.
fn diverted_press(slot: usize, msg: &Message) -> Option<(bool, bool)> {
    DIVERTED.lock(|d| {
        let d = &mut d.borrow_mut()[slot];
        // Event 0 of the button feature: the controls that are held, two bytes each.
        if d.feature == 0 || msg[1] != d.feature || msg[2] != 0x00 {
            return None;
        }
        let held = msg[3..11]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .any(|cid| cid != 0 && d.cids.contains(&cid));
        let was_held = core::mem::replace(&mut d.down, held);
        (held || was_held).then_some((held && !was_held, held))
    })
}

/// Keyboard LED state (caps lock etc.) to push to each upstream keyboard.
pub static DEVICE_LEDS: [Signal<M, u8>; MAX_DEVICES] = [const { Signal::new() }; MAX_DEVICES];

/// Something was printed on the console outside a command: the serial
/// console draws its prompt (and whatever is being typed) again.
pub static REDRAW_USB: Signal<M, ()> = Signal::new();
/// The same for the console over Bluetooth.
pub static REDRAW_BLE: Signal<M, ()> = Signal::new();

/// Draw the console prompt again after printing something unprompted.
pub fn prompt() {
    REDRAW_USB.signal(());
    if CONSOLE_BLE_OPEN.load(Ordering::Relaxed) {
        REDRAW_BLE.signal(());
    }
}

/// When a keyboard or mouse last sent input, in milliseconds since boot.
static LAST_INPUT_MS: AtomicU32 = AtomicU32::new(0);
/// A keyboard or mouse has just sent input.
pub static INPUT_SEEN: Signal<M, ()> = Signal::new();

/// No keyboard or mouse has sent anything for a second. Radio work that
/// would disturb input, such as looking for absent devices, waits for this.
pub fn input_quiet() -> bool {
    let now = embassy_time::Instant::now().as_millis() as u32;
    now.wrapping_sub(LAST_INPUT_MS.load(Ordering::Relaxed)) >= 1000
}

/// Something the status LEDs show has changed.
pub static UI_CHANGED: Signal<M, ()> = Signal::new();

/// Requests for the Bluetooth task.
pub static BLE_CMD: Channel<M, BleCmd, 4> = Channel::new();

/// Console output towards the USB serial port and towards Bluetooth.
pub static CONSOLE_USB: Pipe<M, 4096> = Pipe::new();
pub static CONSOLE_BLE: Pipe<M, 1024> = Pipe::new();
/// The configuration stream: the same console, for a program instead of a
/// person. See "Configuration protocol" in the README.
pub static CONSOLE_CFG: Pipe<M, 4096> = Pipe::new();
/// A terminal has the USB serial port open (DTR is set).
pub static CONSOLE_USB_OPEN: AtomicBool = AtomicBool::new(false);
/// A Bluetooth host has subscribed to the console.
pub static CONSOLE_BLE_OPEN: AtomicBool = AtomicBool::new(false);
/// A configuration tool is connected.
pub static CONSOLE_CFG_OPEN: AtomicBool = AtomicBool::new(false);
/// `log on`: print events as they happen.
pub static LOG_ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, defmt::Format)]
pub enum BleCmd {
    Scan { seconds: u8 },
    PairDevice { entry: u8 },
    ForgetDevice { slot: u8 },
    ForgetHost { slot: u8 },
    /// Accept a new Bluetooth host for the next two minutes.
    HostPairing,
    /// Write the settings (switch key) to flash.
    SaveSettings,
    /// Button remapping of the Logitech device in `slot`.
    Button { slot: u8, op: ButtonOp },
}

#[derive(Clone, Copy, Debug, defmt::Format)]
pub enum ButtonOp {
    List,
    Map { cid: u16, target: u16 },
    Clear { cid: u16 },
    /// Send the stored remaps again (the device has just connected).
    Apply,
}

#[derive(Clone, Default)]
pub struct DeviceStatus {
    pub paired: bool,
    pub connected: bool,
    pub name: String<24>,
    pub addr: [u8; 6],
    pub keyboard: bool,
    pub mouse: bool,
    pub hidpp: bool,
    /// Connection interval in microseconds and peripheral latency, once the
    /// link has reported them (0 = still the 7.5-11.25 ms we asked for).
    pub interval_us: u32,
    pub latency: u16,
    /// Input reports received since the device connected.
    pub reports: u32,
    /// Pauses of 40-400 ms between reports. A moving mouse reports every
    /// connection interval, so for a mouse these are radio losses.
    pub gaps: u32,
    pub longest_gap_ms: u16,
    last_report_ms: u64,
}

#[derive(Clone, Copy, Default)]
pub struct HostStatus {
    pub paired: bool,
    pub connected: bool,
    pub addr: [u8; 6],
    /// Connection interval in microseconds and peripheral latency, once
    /// the link has reported them.
    pub interval_us: u32,
    pub latency: u16,
}

pub struct Status {
    pub devices: [DeviceStatus; MAX_DEVICES],
    pub hosts: [HostStatus; MAX_BLE_HOSTS],
    /// The USB host has configured us and is not suspended.
    pub usb_ready: bool,
    /// New Bluetooth hosts may pair right now.
    pub host_pairing: bool,
    /// Keyboard LED state last set by each host.
    pub leds: [u8; TARGETS],
    /// Times a host's queue was full when a report arrived.
    pub overflows: [u32; TARGETS],
}

pub static STATUS: Mutex<M, RefCell<Status>> = Mutex::new(RefCell::new(Status {
    devices: [const {
        DeviceStatus {
            paired: false,
            connected: false,
            name: String::new(),
            addr: [0; 6],
            keyboard: false,
            mouse: false,
            hidpp: false,
            interval_us: 0,
            latency: 0,
            reports: 0,
            gaps: 0,
            longest_gap_ms: 0,
            last_report_ms: 0,
        }
    }; MAX_DEVICES],
    hosts: [HostStatus { paired: false, connected: false, addr: [0; 6], interval_us: 0, latency: 0 }; MAX_BLE_HOSTS],
    usb_ready: false,
    host_pairing: false,
    leds: [0; TARGETS],
    overflows: [0; TARGETS],
}));

/// Mouse motion that did not fit in a host's queue, added to the next report.
static CARRY: Mutex<M, RefCell<[MouseReport; TARGETS]>> = Mutex::new(RefCell::new(
    [MouseReport { buttons: 0, x: 0, y: 0, wheel: 0, pan: 0 }; TARGETS],
));

pub fn with_status<R>(f: impl FnOnce(&mut Status) -> R) -> R {
    let r = STATUS.lock(|s| f(&mut s.borrow_mut()));
    UI_CHANGED.signal(());
    r
}

pub fn read_status<R>(f: impl FnOnce(&Status) -> R) -> R {
    STATUS.lock(|s| f(&s.borrow()))
}

static ROUTER: Mutex<M, RefCell<Router<MAX_DEVICES>>> = Mutex::new(RefCell::new(Router::new()));
static HIDPP: Mutex<M, RefCell<HidppRelay<MAX_DEVICES>>> = Mutex::new(RefCell::new(HidppRelay::new()));

/// Whether a host can currently receive reports.
pub fn target_ready(target: u8) -> bool {
    read_status(|s| match target {
        0 => s.usb_ready,
        n => s.hosts.get(n as usize - 1).is_some_and(|h| h.connected),
    })
}

pub fn target_name(target: u8) -> &'static str {
    const NAMES: [&str; TARGETS] = ["usb", "ble1", "ble2", "ble3", "ble4"];
    NAMES.get(target as usize).copied().unwrap_or("?")
}

/// Delivers reports to the per-host queues.
struct Outputs;

impl Sink for Outputs {
    fn send(&mut self, target: u8, out: Out) {
        if !target_ready(target) {
            return;
        }
        let queue = match target {
            0 => &USB_OUT,
            n => &BLE_OUT[n as usize - 1],
        };
        // If the host is not keeping up, mouse motion is held back and
        // added to the next report, so the pointer still ends up where it
        // should. A lost key release would leave a key stuck: make room.
        let out = match out {
            Out::Mouse(mut m) => {
                CARRY.lock(|c| {
                    let c = core::mem::take(&mut c.borrow_mut()[target as usize]);
                    m.x = m.x.saturating_add(c.x);
                    m.y = m.y.saturating_add(c.y);
                    m.wheel = m.wheel.saturating_add(c.wheel);
                    m.pan = m.pan.saturating_add(c.pan);
                });
                Out::Mouse(m)
            }
            other => other,
        };
        if queue.try_send(out).is_ok() {
            return;
        }
        STATUS.lock(|s| s.borrow_mut().overflows[target as usize] += 1);
        match out {
            Out::Mouse(m) => CARRY.lock(|c| c.borrow_mut()[target as usize] = MouseReport { buttons: 0, ..m }),
            _ => {
                let _ = queue.try_receive();
                let _ = queue.try_send(out);
            }
        }
    }
}

pub fn active_target() -> u8 {
    ROUTER.lock(|r| r.borrow().active())
}

pub fn trigger() -> Option<Trigger> {
    ROUTER.lock(|r| r.borrow().trigger())
}

pub fn set_trigger(trigger: Option<Trigger>) {
    ROUTER.lock(|r| r.borrow_mut().set_trigger(trigger));
}

pub fn start_recording() {
    ROUTER.lock(|r| r.borrow_mut().start_recording(&mut Outputs));
}

/// Feed an input report from the device in `slot` through the router.
pub fn input_report(slot: usize, layout: &Layout, report_id: u8, data: &[u8]) {
    let now = embassy_time::Instant::now().as_millis();
    LAST_INPUT_MS.store(now as u32, Ordering::Relaxed);
    INPUT_SEEN.signal(());
    STATUS.lock(|s| {
        let d = &mut s.borrow_mut().devices[slot];
        let gap = now - d.last_report_ms;
        if d.reports != 0 && (40..400).contains(&gap) {
            d.gaps += 1;
            d.longest_gap_ms = d.longest_gap_ms.max(gap as u16);
        }
        d.reports = d.reports.wrapping_add(1);
        d.last_report_ms = now;
    });
    let action = ROUTER.lock(|r| r.borrow_mut().on_report(slot, layout, report_id, data, &mut Outputs));
    match action {
        Action::None => {}
        Action::Switch => {
            if let Err(e) = switch(SwitchTo::Recent) {
                log(format_args!("switch key: {}", e));
            }
        }
        Action::Recorded(trigger) => {
            let _ = BLE_CMD.try_send(BleCmd::SaveSettings);
            let mut out = Console::All;
            let _ = write!(out, "\r\nswitch key recorded: ");
            write_trigger(&mut out, trigger);
            let _ = out.write_str("\r\n");
            prompt();
        }
    }
}

/// The device in `slot` went away: release whatever it was holding.
pub fn device_gone(slot: usize) {
    ROUTER.lock(|r| r.borrow_mut().clear_device(slot, &mut Outputs));
    HIDPP.lock(|h| h.borrow_mut().set_capable(slot, false));
    set_diverted(slot, 0, [0; 4]);
    SWITCH_HELD_SINCE.store(0, Ordering::Relaxed);
}

pub fn device_hidpp(slot: usize, capable: bool) {
    HIDPP.lock(|h| h.borrow_mut().set_capable(slot, capable));
}

/// Hosts in order of use, and the state of a run of quick switch presses.
struct Recent {
    /// Most recently used first; the first entry is the active host.
    order: [u8; TARGETS],
    /// `order` as it was when the current run of presses began.
    start: [u8; TARGETS],
    presses: u8,
    last_press_ms: u64,
}

/// Every host, in slot order.
const fn slot_order() -> [u8; TARGETS] {
    let mut order = [0; TARGETS];
    let mut i = 0;
    while i < TARGETS {
        order[i] = i as u8;
        i += 1;
    }
    order
}

static RECENT: Mutex<M, RefCell<Recent>> = Mutex::new(RefCell::new(Recent {
    order: slot_order(),
    start: slot_order(),
    presses: 0,
    last_press_ms: 0,
}));

/// The order of use has changed (it is saved a little later).
pub static RECENT_CHANGED: Signal<M, ()> = Signal::new();

/// Hosts in order of use, most recent first.
pub fn recent_order() -> [u8; TARGETS] {
    RECENT.lock(|r| r.borrow().order)
}

/// Restore the order of use saved before a restart.
pub fn set_recent_order(mut order: [u8; TARGETS]) {
    let mut sorted = order;
    sorted.sort_unstable();
    if sorted != slot_order() {
        return;
    }
    // Input starts on whichever host is active now.
    used(&mut order, active_target());
    RECENT.lock(|r| {
        let mut r = r.borrow_mut();
        r.order = order;
        r.start = order;
    });
}

/// The Bluetooth host slot that has gone unused the longest.
pub fn least_recent_host() -> usize {
    let order = recent_order();
    order.iter().rev().find(|t| **t != 0).map_or(0, |t| *t as usize - 1)
}

/// Presses closer together than this count as one run.
const QUICK_PRESS_MS: u64 = 400;

fn used(order: &mut [u8; TARGETS], target: u8) {
    if let Some(i) = order.iter().position(|t| *t == target) {
        order[..=i].rotate_right(1);
    }
}

/// The switch button or key was pressed. One press goes to the host used
/// before this one; a second quick press goes on to the one before that,
/// and so on round the connected hosts. The first press already switches,
/// so nothing waits for a possible second one.
fn switch_press() -> Result<u8, &'static str> {
    let now = embassy_time::Instant::now().as_millis();
    let (start, presses) = RECENT.lock(|r| {
        let mut r = r.borrow_mut();
        if r.presses > 0 && now - r.last_press_ms < QUICK_PRESS_MS {
            r.presses += 1;
        } else {
            r.presses = 1;
            r.start = r.order;
        }
        r.last_press_ms = now;
        (r.start, r.presses)
    });
    // Where the run began, then every other host that can take input.
    let mut choices: Vec<u8, TARGETS> = Vec::new();
    for (i, target) in start.iter().enumerate() {
        if i == 0 || target_ready(*target) {
            let _ = choices.push(*target);
        }
    }
    if choices.len() < 2 {
        return Err("no other host is connected");
    }
    let target = choices[presses as usize % choices.len()];
    switch_to(target)?;
    // Hosts that were only passed through do not count as used.
    RECENT.lock(|r| {
        let mut r = r.borrow_mut();
        r.order = start;
        used(&mut r.order, target);
    });
    RECENT_CHANGED.signal(());
    Ok(target)
}

/// Change which host receives input. Returns the new target.
pub fn switch(to: SwitchTo) -> Result<u8, &'static str> {
    let current = active_target();
    let target = match to {
        SwitchTo::Recent => return switch_press(),
        SwitchTo::Usb => 0,
        SwitchTo::Ble(n) if (n as usize) < MAX_BLE_HOSTS => n + 1,
        SwitchTo::Ble(_) => return Err("no such host"),
        SwitchTo::Next => (1..TARGETS as u8)
            .map(|step| (current + step) % TARGETS as u8)
            .find(|t| target_ready(*t))
            .ok_or("no other host is connected")?,
    };
    switch_to(target)?;
    RECENT.lock(|r| {
        let mut r = r.borrow_mut();
        used(&mut r.order, target);
        r.presses = 0;
    });
    RECENT_CHANGED.signal(());
    Ok(target)
}

fn switch_to(target: u8) -> Result<u8, &'static str> {
    if target != active_target() && !target_ready(target) {
        return Err("that host is not connected");
    }
    ROUTER.lock(|r| r.borrow_mut().switch_to(target, &mut Outputs));
    // Keyboards show the lock LEDs of the host they are now typing into.
    let leds = read_status(|s| s.leds[target as usize]);
    for signal in &DEVICE_LEDS {
        signal.signal(leds);
    }
    UI_CHANGED.signal(());
    log(format_args!("input -> {}", target_name(target)));
    Ok(target)
}

/// A host disconnected. If it was the active one, fall back to another.
pub fn target_lost(target: u8) {
    if active_target() == target {
        let _ = switch(SwitchTo::Next);
    }
}

/// A host set its keyboard LEDs.
pub fn host_leds(target: u8, leds: u8) {
    with_status(|s| s.leds[target as usize] = leds);
    if active_target() == target {
        for signal in &DEVICE_LEDS {
            signal.signal(leds);
        }
    }
}

/// A HID++ message arrived from a host (or was typed on the console).
pub fn hidpp_from_host(origin: Origin, msg: Message) -> bool {
    let Some((slot, msg)) = HIDPP.lock(|h| h.borrow_mut().to_device(origin, msg)) else {
        return false;
    };
    HIDPP_TO_DEVICE[slot].try_send(msg).is_ok()
}

/// A HID++ message arrived from the device in `slot`.
pub fn hidpp_from_device(slot: usize, msg: Message) {
    if let Some((pressed, held)) = diverted_press(slot, &msg) {
        if pressed {
            let now = embassy_time::Instant::now().as_millis() as u32;
            SWITCH_HELD_SINCE.store(now.max(1), Ordering::Relaxed);
            if let Err(e) = switch(SwitchTo::Recent) {
                log(format_args!("switch button: {}", e));
            }
        } else if !held {
            SWITCH_HELD_SINCE.store(0, Ordering::Relaxed);
        }
        return;
    }
    let (origin, msg) = HIDPP.lock(|h| h.borrow().to_host(slot, active_target(), msg));
    match origin {
        Origin::Host(0) => {
            let _ = HIDPP_TO_USB.try_send(msg);
        }
        Origin::Host(n) => {
            if let Some(queue) = HIDPP_TO_BLE.get(n as usize - 1) {
                let _ = queue.try_send(msg);
            }
        }
        Origin::Console if HIDPP_WAITING.load(Ordering::Relaxed) => {
            let _ = HIDPP_REPLY.try_send(msg);
        }
        Origin::Console => {
            let mut out = Console::All;
            let _ = write!(out, "\r\nhid++ slot {}:", slot + 1);
            for b in &msg[1..] {
                let _ = write!(out, " {:02x}", b);
            }
            if msg[1] == 0x00 && msg[2] >> 4 == 1 {
                let _ = write!(out, "  (protocol {}.{})", msg[3], msg[4]);
            }
            let _ = out.write_str("\r\n");
            prompt();
        }
    }
}

/// Where console output goes.
#[derive(Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum Console {
    Usb,
    Ble,
    /// The configuration stream.
    Config,
    All,
}

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Output is dropped rather than queued when nobody is listening or
        // the reader is too slow: the console must never stall the firmware.
        let all = *self == Console::All;
        if (all || *self == Console::Usb) && CONSOLE_USB_OPEN.load(Ordering::Relaxed) {
            let _ = CONSOLE_USB.try_write(s.as_bytes());
        }
        if (all || *self == Console::Ble) && CONSOLE_BLE_OPEN.load(Ordering::Relaxed) {
            let _ = CONSOLE_BLE.try_write(s.as_bytes());
        }
        if (all || *self == Console::Config) && CONSOLE_CFG_OPEN.load(Ordering::Relaxed) {
            let _ = CONSOLE_CFG.try_write(s.as_bytes());
        }
        Ok(())
    }
}

/// A string inside a JSON document.
pub struct Json<'a>(pub &'a str);

impl fmt::Display for Json<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('"')?;
        for c in self.0.chars() {
            match c {
                '"' | '\\' => {
                    f.write_char('\\')?;
                    f.write_char(c)?;
                }
                c if (c as u32) < 0x20 => write!(f, "\\u{:04x}", c as u32)?,
                c => f.write_char(c)?,
            }
        }
        f.write_char('"')
    }
}

/// A Bluetooth address as text.
pub struct Addr<'a>(pub &'a [u8; 6]);

impl fmt::Display for Addr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = self.0;
        write!(f, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", a[5], a[4], a[3], a[2], a[1], a[0])
    }
}

/// Send a line of JSON to a connected configuration tool. People reading
/// a console get the same news as text, from the caller.
pub fn event(args: fmt::Arguments<'_>) {
    let mut out = Console::Config;
    let _ = out.write_fmt(args);
    let _ = out.write_str("\r\n");
}

/// Print an event on every console that asked for the live log.
/// Why the chip last restarted (its RESETREAS register); 0 is power-on.
pub static RESET_REASONS: AtomicU32 = AtomicU32::new(0);

/// The last few things that happened on host-side connections, kept so
/// that `status` can show why a connection did not last.
#[repr(C)]
struct Trace {
    magic: u32,
    len: u32,
    text: [u8; 900],
}
const TRACE_MAGIC: u32 = 0x7EAC_E001;
// Left alone by start-up code, so it is still there after a restart.
#[link_section = ".uninit.vkm_trace"]
static mut TRACE: core::mem::MaybeUninit<Trace> = core::mem::MaybeUninit::uninit();

static TRACE_LOCK: Mutex<M, ()> = Mutex::new(());

pub fn trace(args: fmt::Arguments<'_>) {
    use fmt::Write;
    let mut line: heapless::String<96> = heapless::String::new();
    let _ = write!(line, "{:>7} ", embassy_time::Instant::now().as_millis() as u32 / 100);
    let _ = line.write_fmt(args);
    let _ = line.push('\n');
    TRACE_LOCK.lock(|_| {
        // SAFETY: only touched inside critical sections; plain bytes.
        let t = unsafe { &mut *core::ptr::addr_of_mut!(TRACE).cast::<Trace>() };
        if t.magic != TRACE_MAGIC || t.len as usize > t.text.len() {
            t.magic = TRACE_MAGIC;
            t.len = 0;
        }
        let mut len = t.len as usize;
        if len + line.len() > t.text.len() {
            // Full: keep the newer half.
            let half = len / 2;
            t.text.copy_within(half..len, 0);
            len -= half;
        }
        t.text[len..len + line.len()].copy_from_slice(line.as_bytes());
        t.len = (len + line.len()) as u32;
    });
}

pub fn read_trace<R>(f: impl FnOnce(&str) -> R) -> R {
    let mut copy = [0u8; 900];
    let len = TRACE_LOCK.lock(|_| {
        // SAFETY: as in `trace`.
        let t = unsafe { &*core::ptr::addr_of_mut!(TRACE).cast::<Trace>() };
        if t.magic != TRACE_MAGIC || t.len as usize > t.text.len() {
            return 0;
        }
        copy[..t.len as usize].copy_from_slice(&t.text[..t.len as usize]);
        t.len as usize
    });
    f(core::str::from_utf8(&copy[..len]).unwrap_or("(unreadable)"))
}

pub fn log(args: fmt::Arguments<'_>) {
    if LOG_ENABLED.load(Ordering::Relaxed) {
        let mut out = Console::All;
        let _ = out.write_str("\r\n[log] ");
        let _ = out.write_fmt(args);
        let _ = out.write_str("\r\n");
        prompt();
    }
}

/// Print a message on every console, regardless of `log`.
pub fn announce(args: fmt::Arguments<'_>) {
    let mut out = Console::All;
    let _ = out.write_str("\r\n");
    let _ = out.write_fmt(args);
    let _ = out.write_str("\r\n");
    prompt();
}

pub fn write_addr(out: &mut impl Write, addr: &[u8; 6]) {
    let a = addr;
    let _ = write!(out, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", a[5], a[4], a[3], a[2], a[1], a[0]);
}

pub fn write_trigger(out: &mut impl Write, trigger: Trigger) {
    match trigger {
        Trigger::Key { mods, key } => {
            for (bit, name) in ["ctrl+", "shift+", "alt+", "gui+"].iter().enumerate() {
                if mods & (1 << bit) != 0 {
                    let _ = out.write_str(name);
                }
            }
            match key {
                0x04..=0x1D => {
                    let _ = out.write_char((b'a' + key - 0x04) as char);
                }
                0x1E..=0x26 => {
                    let _ = out.write_char((b'1' + key - 0x1E) as char);
                }
                0x3A..=0x45 => {
                    let _ = write!(out, "F{}", key - 0x39);
                }
                0x47 => {
                    let _ = out.write_str("scroll lock");
                }
                0x48 => {
                    let _ = out.write_str("pause");
                }
                _ => {
                    let _ = write!(out, "key 0x{:02x}", key);
                }
            }
        }
        Trigger::Button(mask) => {
            let _ = write!(out, "mouse button {}", mask.trailing_zeros() + 1);
        }
        Trigger::Consumer(usage) => {
            let _ = write!(out, "media key 0x{:03x}", usage);
        }
    }
}
