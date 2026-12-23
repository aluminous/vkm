//! Tries the Classic host against a virtual controller, without a chip.
//!
//! Connects to rootcanal (Android's virtual Bluetooth controller) over TCP,
//! plays the part the firmware plays around [`Host`], and goes through what
//! a user does: search, pair the device that `sim/hid_device.py` plays, use
//! it, lose it and get it back. See `../README.md` for how to run it.
//!
//!     cargo run --example sim -- [--restart] [--passkey-file FILE] [HOST:PORT]
//!
//! Every packet also goes past the [`Router`], as it would on the
//! ESP32-S31, where a Bluetooth LE host shares the controller: nothing of
//! this conversation may be sent the LE host's way.
//!
//! Exits with 0 once everything expected has happened, and with 1 if it
//! has not within a minute.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use vkm_classic::hci::{ev, op, Cmd, MAX_COMMAND};
use vkm_classic::host::TICKS_PER_SECOND;
use vkm_classic::route::{Router, Side, To};
use vkm_classic::{App, Bond, Host, Notice};
use vkm_core::descriptor::{self, Layout};

const SLOT: usize = 1;

/// The firmware's side of the host: remembers what the host tells.
#[derive(Default)]
struct Seen {
    ready: bool,
    found: Vec<([u8; 6], String)>,
    scan_done: bool,
    bond: Option<Bond>,
    connected: bool,
    connects: u32,
    disconnects: u32,
    layout: Option<Layout>,
    descriptors: u32,
    reports: u32,
    failed: Option<&'static str>,
    passkey_file: Option<String>,
}

impl App for Seen {
    fn notice(&mut self, notice: Notice) {
        println!("   {notice:?}");
        match notice {
            Notice::Ready { .. } => self.ready = true,
            Notice::Found(found) => {
                self.found.retain(|(addr, _)| *addr != found.addr);
                self.found.push((found.addr, found.name.as_str().into()));
            }
            Notice::ScanDone => self.scan_done = true,
            Notice::Passkey { value, .. } => {
                // The "user" reads it here and types it on the keyboard.
                if let Some(path) = &self.passkey_file {
                    std::fs::write(path, format!("{value:06}")).expect("passkey file");
                }
            }
            Notice::Paired { bond, .. } => self.bond = Some(bond),
            Notice::PairFailed { reason, .. } => self.failed = Some(reason),
            Notice::Connected { .. } => {
                self.connected = true;
                self.connects += 1;
            }
            Notice::Disconnected { .. } => {
                self.connected = false;
                self.disconnects += 1;
            }
            _ => {}
        }
    }

    fn descriptor(&mut self, slot: usize, bytes: &[u8]) {
        let layout = descriptor::parse(bytes);
        println!(
            "   descriptor of device {}: {} bytes, keyboard {}, mouse {}, LEDs on report {:?}",
            slot + 1,
            bytes.len(),
            layout.has_keyboard,
            layout.has_mouse,
            layout.led_report
        );
        assert_eq!(slot, SLOT);
        assert!(layout.has_keyboard && layout.has_mouse, "the descriptor did not survive");
        self.layout = Some(layout);
        self.descriptors += 1;
    }

    fn report(&mut self, slot: usize, report: &[u8]) {
        println!("   report from device {}: {report:02x?}", slot + 1);
        assert!(self.layout.is_some(), "a report before its descriptor");
        assert!(matches!(report, [1, _, _, 0 | 4, ..] | [2, 0, 5, 0xFB, 0]), "not what the device sent");
        self.reports += 1;
    }
}

enum Packet {
    Event(u8, Vec<u8>),
    Acl(u16, Vec<u8>),
}

/// Reads HCI packets as rootcanal sends them: a packet indicator (the UART
/// transport's), the header, the rest.
fn reader(mut stream: TcpStream, packets: mpsc::Sender<Packet>) {
    let mut take = move |n: usize| {
        let mut bytes = vec![0; n];
        stream.read_exact(&mut bytes).map(|()| bytes)
    };
    loop {
        let packet = (|| {
            Ok::<_, std::io::Error>(match take(1)?[0] {
                0x04 => {
                    let header = take(2)?;
                    Some(Packet::Event(header[0], take(header[1].into())?))
                }
                0x02 => {
                    let header = take(4)?;
                    let len = u16::from_le_bytes([header[2], header[3]]);
                    Some(Packet::Acl(u16::from_le_bytes([header[0], header[1]]), take(len.into())?))
                }
                other => {
                    println!("   unexpected packet indicator {other:#x}");
                    None
                }
            })
        })();
        let Ok(Some(packet)) = packet else { return };
        if packets.send(packet).is_err() {
            return;
        }
    }
}

/// What the test does next.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Step {
    Start,
    Scanning,
    Pairing,
    Using,
    /// Waiting for the device to come back (`--restart`: to a host that
    /// only has the stored pairing).
    Away,
    Back,
}

struct Sim {
    stream: TcpStream,
    packets: mpsc::Receiver<Packet>,
    router: Router,
    /// The controller has not answered the last command yet.
    busy: bool,
    host: Box<Host>,
    seen: Seen,
}

impl Sim {
    fn send_command(&mut self, side: Side, cmd: &Cmd) {
        let mut bytes = [0u8; MAX_COMMAND];
        let len = cmd.encode(&mut bytes);
        self.router.command_sent(side, cmd.opcode);
        self.busy = true;
        self.stream.write_all(&[0x01]).and_then(|()| self.stream.write_all(&bytes[..len])).expect("write");
    }

    /// Sends what the host has, takes what the controller has, for `time`.
    fn run(&mut self, time: Duration, mut until: impl FnMut(&Seen) -> bool) -> bool {
        let end = Instant::now() + time;
        let mut next_tick = Instant::now();
        loop {
            while !self.busy {
                let Some(cmd) = self.host.poll_command() else { break };
                self.send_command(Side::Classic, &cmd);
            }
            let mut acl = [0u8; 1028];
            while let Some(len) = self.host.poll_acl(&mut acl) {
                self.stream.write_all(&[0x02]).and_then(|()| self.stream.write_all(&acl[..len])).expect("write");
            }
            if until(&self.seen) {
                return true;
            }
            let now = Instant::now();
            if now >= end {
                return false;
            }
            if now >= next_tick {
                next_tick += Duration::from_millis(1000 / u64::from(TICKS_PER_SECOND));
                self.host.tick(&mut self.seen);
                continue;
            }
            match self.packets.recv_timeout(next_tick - now) {
                Ok(Packet::Event(code, params)) => {
                    let verdict = self.router.event(code, &params);
                    self.busy &= !verdict.command_done;
                    match verdict.to {
                        To::Classic => self.host.on_event(code, &params, &mut self.seen),
                        To::Split => {
                            let mut part = [0u8; 64];
                            assert_eq!(self.router.completed(&params, Side::Le, &mut part), 0, "packets of the LE host?");
                            let len = self.router.completed(&params, Side::Classic, &mut part);
                            self.host.on_event(code, &part[..len], &mut self.seen);
                        }
                        // Only the answers to what `main` sends in the LE host's place.
                        To::Le => assert!(
                            matches!(code, ev::COMMAND_COMPLETE | ev::COMMAND_STATUS),
                            "event {code:#x} went to the LE host"
                        ),
                    }
                }
                Ok(Packet::Acl(handle, data)) => {
                    assert_eq!(self.router.acl(handle), Side::Classic, "data went to the LE host");
                    self.host.on_acl(handle, &data, &mut self.seen);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the controller went away"),
            }
        }
    }

    /// What a Bluetooth LE host does first on the ESP32-S31, and what
    /// lets the Classic host start: reset, event mask, host buffer size.
    fn le_host_starts(&mut self) {
        let le_mask = [0x9C, 0x80, 0, 0, 0, 0x80, 0, 0x20];
        for (opcode, params) in [
            (op::RESET, &[][..]),
            (op::SET_EVENT_MASK, &le_mask[..]),
            (op::HOST_BUFFER_SIZE, &[255, 0, 0, 1, 0, 0, 0][..]),
        ] {
            self.send_command(Side::Le, &Cmd::new(opcode, params));
            let mut done = false;
            while !done {
                let Ok(Packet::Event(code, params)) = self.packets.recv_timeout(Duration::from_secs(5)) else {
                    panic!("no answer to command {opcode:#06x}");
                };
                let verdict = self.router.event(code, &params);
                assert_eq!(verdict.to, To::Le);
                done = verdict.command_done;
                if opcode == op::RESET && done {
                    assert!(verdict.le_reset);
                    self.host.reset(&mut self.seen);
                }
                if opcode == op::HOST_BUFFER_SIZE && done {
                    assert!(verdict.le_ready);
                }
            }
            self.busy = false;
        }
        self.host.start(le_mask);
    }
}

fn main() {
    let mut restart = false;
    let mut passkey_file = None;
    let mut address = String::from("127.0.0.1:6402");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--restart" => restart = true,
            "--passkey-file" => passkey_file = args.next(),
            _ => address = arg,
        }
    }

    let stream = TcpStream::connect(&address).expect("is rootcanal running?");
    stream.set_nodelay(true).ok();
    let (sender, packets) = mpsc::channel();
    let read_half = stream.try_clone().expect("clone");
    std::thread::spawn(move || reader(read_half, sender));

    let mut sim = Sim {
        stream,
        packets,
        router: Router::new(),
        busy: false,
        host: Box::new(Host::new()),
        seen: Seen { passkey_file, ..Seen::default() },
    };
    sim.le_host_starts();

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut step = Step::Start;
    let mut reports_before = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ok = match step {
            Step::Start => sim.run(left, |s| s.ready),
            Step::Scanning => sim.run(left, |s| s.scan_done),
            Step::Pairing => sim.run(left, |s| s.failed.is_some() || (s.connected && s.reports >= 3)),
            Step::Using => sim.run(left, |s| !s.connected),
            Step::Away => sim.run(left, |s| s.connected && s.reports >= reports_before + 3),
            Step::Back => break,
        };
        if !ok {
            println!("FAILED: nothing more happened while {step:?}");
            std::process::exit(1);
        }
        println!("== {step:?} done");
        step = match step {
            Step::Start => {
                sim.host.scan(5, &mut sim.seen);
                Step::Scanning
            }
            Step::Scanning => {
                let Some((addr, name)) = sim.seen.found.first().cloned() else {
                    println!("FAILED: no device found - is sim/hid_device.py running?");
                    std::process::exit(1);
                };
                assert!(name.starts_with("Sim "), "found {name:?}");
                println!("== pairing with {name}");
                // The slot is taken at once.
                sim.host.pair(addr, SLOT).expect("pair");
                assert_eq!(sim.host.pair(addr, 0), Err("another device is being paired"));
                Step::Pairing
            }
            Step::Pairing => {
                if let Some(reason) = sim.seen.failed {
                    println!("FAILED: pairing failed: {reason}");
                    std::process::exit(1);
                }
                let bond = sim.seen.bond.expect("connected without pairing");
                assert_eq!(sim.host.bond(SLOT), Some(bond));
                assert_eq!(sim.seen.descriptors, 1);
                // Caps lock on: report 1, as the descriptor says.
                assert_eq!(sim.seen.layout.as_ref().and_then(|l| l.led_report), Some(1));
                sim.host.send_output(SLOT, &[1, 0x02]);
                Step::Using
            }
            Step::Using => {
                assert_eq!((sim.seen.connects, sim.seen.disconnects), (1, 1));
                reports_before = sim.seen.reports;
                if restart {
                    // As after a power cycle: all the host has is the stored pairing.
                    println!("== the dongle restarts");
                    let bond = sim.seen.bond.expect("bond");
                    sim.host = Box::new(Host::new());
                    sim.seen.layout = None;
                    sim.le_host_starts();
                    sim.host.set_bond(SLOT, bond);
                }
                Step::Away
            }
            Step::Away => {
                assert_eq!(sim.seen.connects, 2);
                // The descriptor is only read again after a restart.
                assert_eq!(sim.seen.descriptors, if restart { 2 } else { 1 });
                Step::Back
            }
            Step::Back => unreachable!(),
        };
    }
    println!("PASSED: found, paired, used, lost and back; {} reports", sim.seen.reports);
}
