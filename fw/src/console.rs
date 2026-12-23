//! Runs console commands. The line editing, completion and parsing live in
//! `vkm_core::console`; this is the part that touches the firmware.

use core::fmt::Write;
use core::sync::atomic::Ordering;

use vkm_core::awake::AwakeMode;
use vkm_core::console::{parse, write_help, Command, SwitchTo};
use vkm_core::hidpp::{self, Message, Origin};
use vkm_core::hotkey::{Does, MAX_HOTKEYS};
use vkm_core::report::HIDPP_LONG_LEN;

use crate::awake;
use crate::ble::radio;
use crate::platform;
use crate::shared::{
    self, Addr, BleCmd, ButtonOp, Console, Json, BLE_CMD, LOG_ENABLED, MAX_BLE_HOSTS, MAX_DEVICES, TARGETS, VERSION,
};

pub fn banner(out: &mut Console) {
    let _ = write!(out, "\r\nvkm {VERSION} - keyboard/mouse switch. 'help' lists commands, Tab completes.\r\n");
    if let Some(text) = crate::crash::text() {
        let _ = write!(out, "last crash: {text}\r\n");
    }
}

fn ble(out: &mut Console, cmd: BleCmd) {
    if BLE_CMD.try_send(cmd).is_err() {
        let _ = out.write_str("busy, try again in a moment\r\n");
    }
}

pub fn execute(mut out: Console, line: &str) {
    let out = &mut out;
    let command = match parse(line) {
        Ok(Some(command)) => command,
        Ok(None) => return,
        Err(message) => {
            let _ = write!(out, "{message}\r\n");
            return;
        }
    };
    defmt::info!("console: {=str}", line);
    match command {
        Command::Help => write_help(out),
        Command::Version => {
            let _ = write!(out, "vkm {VERSION}\r\n");
        }
        Command::Status => {
            status(out);
        }
        Command::Json => json_status(out),
        Command::DeviceList => devices(out),
        Command::HostList => hosts(out),
        Command::DeviceScan { seconds } => {
            let _ = write!(out, "scanning for {seconds} s - put the keyboard or mouse in pairing mode\r\n");
            ble(out, BleCmd::Scan { seconds });
        }
        Command::DevicePair { entry } => ble(out, BleCmd::PairDevice { entry }),
        Command::DeviceForget { slot } => {
            if (slot as usize) < MAX_DEVICES {
                ble(out, BleCmd::ForgetDevice { slot });
            } else {
                let _ = write!(out, "slots are 1..{MAX_DEVICES}\r\n");
            }
        }
        Command::HostForget { slot } => {
            if (slot as usize) < MAX_BLE_HOSTS {
                ble(out, BleCmd::ForgetHost { slot });
            } else {
                let _ = write!(out, "slots are 1..{MAX_BLE_HOSTS}\r\n");
            }
        }
        Command::HostEnable { slot, on } => {
            if (slot as usize) < MAX_BLE_HOSTS {
                ble(out, BleCmd::EnableHost { slot, on });
            } else {
                let _ = write!(out, "slots are 1..{MAX_BLE_HOSTS}\r\n");
            }
        }
        Command::HostPair => {
            let _ = out.write_str("open for pairing for 2 minutes: look for \"VKM Input Device\" in the computer's Bluetooth settings\r\n");
            ble(out, BleCmd::HostPairing);
        }
        Command::Switch(to) => match shared::switch(to) {
            Ok(target) => {
                let _ = write!(out, "input -> {}\r\n", shared::target_name(target));
            }
            Err(e) => {
                let _ = write!(out, "{e}\r\n");
            }
        },
        Command::HotkeyRecord(does) | Command::HotkeySet { does, .. } if !possible(does) => {
            let _ = write!(out, "Bluetooth hosts are ble1 to ble{MAX_BLE_HOSTS}\r\n");
        }
        Command::HotkeyRecord(does) => match shared::start_recording(does) {
            Ok(()) => {
                let _ = out.write_str(
                    "press the key, button or combination (twice for a double-tap), then let go; input goes nowhere until then\r\n",
                );
            }
            Err(e) => {
                let _ = write!(out, "{e}\r\n");
            }
        },
        Command::HotkeyCancel => shared::cancel_recording(),
        Command::HotkeyList => hotkeys(out),
        Command::HotkeySet { n, does } => {
            if shared::set_hotkey_action(n as usize, does) {
                shared::save(&shared::HOTKEYS_CHANGED);
            }
            hotkeys(out);
        }
        Command::HotkeyClear { n } => {
            shared::set_hotkey(n as usize, None);
            shared::save(&shared::HOTKEYS_CHANGED);
            hotkeys(out);
        }
        Command::AwakeShow => keep_awake(out),
        Command::Awake { mode, hosts } => {
            awake::set_mode(mode);
            if mode != AwakeMode::Off {
                awake::set_hosts(hosts);
            }
            shared::save(&shared::AWAKE_CHANGED);
            keep_awake(out);
        }
        Command::AwakeEvery { seconds } => {
            awake::set_seconds(seconds);
            shared::save(&shared::AWAKE_CHANGED);
            keep_awake(out);
        }
        Command::AwakeWith(with) => {
            awake::set_with(with);
            shared::save(&shared::AWAKE_CHANGED);
            keep_awake(out);
        }
        Command::RadioMeasure { .. } | Command::RadioSlot { .. } if !platform::radio::TUNABLE => {
            let _ = out.write_str("this chip's radio controller shares out its time by itself\r\n");
        }
        Command::RadioMeasure { seconds } => {
            let _ = write!(out, "counting for {seconds} s - use the mouse and keyboard meanwhile\r\n");
            radio::MEASURE.signal(seconds);
        }
        Command::RadioSlot { us } => {
            let _ = write!(out, "{us} us per turn: restarting\r\n");
            ble(out, BleCmd::RadioSlot(us));
        }
        Command::RadioRhythm(on) => {
            if let Some(on) = on {
                radio::RHYTHM.store(on, Ordering::Relaxed);
                shared::save(&shared::RADIO_CHANGED);
            }
            let on = radio::RHYTHM.load(Ordering::Relaxed);
            let _ = write!(out, "matched rhythms {}\r\n", if on { "on" } else { "off" });
        }
        Command::HidppPing { slot } => hidpp_send(out, slot, hidpp::ping(0x5A)),
        Command::HidppSend { slot, payload } => {
            let mut msg: Message = [0; HIDPP_LONG_LEN];
            msg[1..1 + payload.len()].copy_from_slice(&payload);
            // Function in the high nibble, our software ID in the low one.
            msg[2] = (msg[2] & 0xF0) | hidpp::CONSOLE_SW_ID;
            hidpp_send(out, slot, msg);
        }
        Command::ButtonList { slot } => button(out, slot, ButtonOp::List),
        Command::ButtonMap { slot, cid, target } => button(out, slot, ButtonOp::Map { cid, target }),
        Command::ButtonClear { slot, cid } => button(out, slot, ButtonOp::Clear { cid }),
        Command::Log(on) => {
            LOG_ENABLED.store(on, Ordering::Relaxed);
            let _ = write!(out, "log {}\r\n", if on { "on" } else { "off" });
        }
        Command::ConsoleUsb(None) => usb_console(out),
        Command::ConsoleUsb(Some(on)) => {
            if on == shared::USB_CONSOLE_STORED.load(Ordering::Relaxed) {
                usb_console(out);
            } else {
                let _ = write!(out, "usb console {}: restarting\r\n", if on { "on" } else { "off" });
                ble(out, BleCmd::UsbConsole(on));
            }
        }
        Command::Reboot => platform::reset(),
        Command::Dfu => platform::reboot_to_bootloader(),
    }
}

fn usb_console(out: &mut Console) {
    let stored = shared::USB_CONSOLE_STORED.load(Ordering::Relaxed);
    let now = shared::USB_CONSOLE.load(Ordering::Relaxed);
    let _ = write!(out, "usb console: {}", if stored { "on" } else { "off" });
    if now && !stored {
        let _ = out.write_str(" (on until the dongle is unplugged: the button was held at start)");
    }
    let _ = out.write_str("\r\n");
}

fn button(out: &mut Console, slot: u8, op: ButtonOp) {
    if (slot as usize) < MAX_DEVICES {
        ble(out, BleCmd::Button { slot, op });
    } else {
        let _ = write!(out, "slots are 1..{MAX_DEVICES}\r\n");
    }
}

fn hidpp_send(out: &mut Console, slot: u8, mut msg: Message) {
    msg[0] = slot + 1;
    if !shared::hidpp_from_host(Origin::Console, msg) {
        let _ = write!(out, "slot {} has no connected HID++ device\r\n", slot + 1);
    }
}

/// Whether a hotkey can do this here.
fn possible(does: Does) -> bool {
    !matches!(does, Does::Switch(SwitchTo::Ble(n)) if n as usize >= MAX_BLE_HOSTS)
}

fn hotkeys(out: &mut Console) {
    let _ = out.write_str("hotkeys (the dongle's button always switches too):\r\n");
    let hotkeys = shared::hotkeys();
    for (n, hotkey) in &hotkeys {
        let _ = write!(out, "   {}  {}  ->  ", n + 1, shared::describe(&hotkey.trigger));
        let _ = hotkey.does.write(out);
        let _ = out.write_str("\r\n");
    }
    if hotkeys.is_empty() {
        let _ = out.write_str("   none\r\n");
    }
}

fn keep_awake(out: &mut Console) {
    let _ = write!(out, "keep awake: {}", awake::mode().name());
    if awake_hosts().count() < TARGETS {
        let _ = out.write_str(" (only");
        for target in awake_hosts() {
            let _ = write!(out, " {}", shared::target_name(target));
        }
        let _ = out.write_str(")");
    }
    let _ = write!(out, ", after at most {} s, with ", awake::seconds());
    let _ = awake::with().write(out);
    let _ = out.write_str("\r\n");
}

/// The hosts keep-awake is not limited away from.
fn awake_hosts() -> impl Iterator<Item = u8> {
    (0..TARGETS as u8).filter(|t| awake::hosts() & (1 << t) != 0)
}

fn status(out: &mut Console) {
    let active = shared::active_target();
    let _ = write!(out, "input goes to: {}\r\n", shared::target_name(active));
    hotkeys(out);
    keep_awake(out);
    hosts(out);
    devices(out);
    let _ = write!(out, "running for {} s since:", embassy_time::Instant::now().as_secs());
    platform::reset_cause(out);
    let _ = out.write_str("\r\n");
    let _ = write!(out, "stack: {} bytes never used\r\n", platform::stack_free());
    shared::read_trace(|t| {
        if !t.is_empty() {
            let _ = out.write_str("recent host-side connections (time in 0.1 s):\r\n");
            for line in t.lines() {
                let _ = write!(out, "   {}\r\n", line);
            }
        }
    });
}

/// Everything `status` shows, as one line of JSON.
fn json_status(out: &mut Console) {
    let active = shared::active_target();
    let hotkeys = shared::hotkeys();
    shared::read_status(|s| {
        let _ = write!(
            out,
            "{{\"type\":\"status\",\"version\":{},\"active\":{},\"pairing\":{},\"usb_console\":{},\"hosts\":[",
            Json(VERSION),
            active,
            s.host_pairing,
            shared::USB_CONSOLE_STORED.load(Ordering::Relaxed)
        );
        let _ = write!(out, "{{\"id\":0,\"name\":\"usb\",\"paired\":true,\"connected\":{}}}", s.usb_ready);
        for (i, h) in s.hosts.iter().enumerate() {
            let _ = write!(
                out,
                ",{{\"id\":{},\"name\":{},\"paired\":{},\"connected\":{},\"disabled\":{},\"addr\":\"{}\",\"interval_us\":{},\"latency\":{}}}",
                i + 1,
                Json(shared::target_name(i as u8 + 1)),
                h.paired,
                h.connected,
                h.disabled,
                Addr(&h.addr),
                h.interval_us,
                h.latency
            );
        }
        let _ = out.write_str("],\"devices\":[");
        for (i, d) in s.devices.iter().enumerate() {
            let _ = write!(
                out,
                "{}{{\"slot\":{},\"paired\":{},\"connected\":{},\"name\":{},\"addr\":\"{}\",\"keyboard\":{},\"mouse\":{},\"hidpp\":{},\"classic\":{}}}",
                if i == 0 { "" } else { "," },
                i + 1,
                d.paired,
                d.connected,
                Json(&d.name),
                Addr(&d.addr),
                d.keyboard,
                d.mouse,
                d.hidpp,
                d.classic
            );
        }
    });
    let _ = out.write_str("],\"hotkeys\":[");
    for (i, (n, hotkey)) in hotkeys.iter().enumerate() {
        let _ = write!(
            out,
            "{}{{\"n\":{},\"trigger\":{},\"double\":{},\"action\":\"",
            if i == 0 { "" } else { "," },
            n + 1,
            Json(&shared::trigger_name(&hotkey.trigger)),
            hotkey.trigger.double
        );
        let _ = hotkey.does.write(out);
        let _ = out.write_str("\"}");
    }
    let _ = write!(
        out,
        "],\"hotkey_max\":{},\"recording\":{},\"awake\":{{\"mode\":\"{}\",\"seconds\":{},\"hosts\":[",
        MAX_HOTKEYS,
        shared::recording().map_or(0, |n| n + 1),
        awake::mode().name(),
        awake::seconds()
    );
    for (i, target) in awake_hosts().enumerate() {
        let _ = write!(out, "{}{}", if i == 0 { "" } else { "," }, target);
    }
    let _ = out.write_str("],\"with\":\"");
    let _ = awake::with().write(out);
    let _ = write!(
        out,
        "\"}},\"radio\":{{\"slot_us\":{},\"rhythm\":{}}}}}\r\n",
        radio::SLOT_US.load(Ordering::Relaxed),
        radio::RHYTHM.load(Ordering::Relaxed)
    );
}

fn hosts(out: &mut Console) {
    let active = shared::active_target();
    shared::read_status(|s| {
        let _ = out.write_str("hosts:\r\n");
        for target in 0..TARGETS as u8 {
            let mark = if target == active { '*' } else { ' ' };
            let _ = write!(out, " {mark} {:<5}", shared::target_name(target));
            if target == 0 {
                let _ = write!(out, "{}\r\n", if s.usb_ready { "connected" } else { "not connected" });
                continue;
            }
            let host = &s.hosts[target as usize - 1];
            if !host.paired {
                let _ = out.write_str("empty\r\n");
                continue;
            }
            shared::write_addr(out, &host.addr);
            let state = match (host.disabled, host.connected) {
                (true, _) => "disabled",
                (false, true) => "connected",
                (false, false) => "not connected",
            };
            let _ = write!(out, "  {state}");
            if host.connected && host.interval_us != 0 {
                let us = host.interval_us;
                let _ = write!(out, ", {}.{:02} ms, latency {}", us / 1000, us % 1000 / 10, host.latency);
            }
            if host.connected {
                let _ = out.write_str(match host.listens {
                    (true, true) => "",
                    (true, false) => "; has not asked for mouse input",
                    (false, true) => "; has not asked for keyboard input",
                    (false, false) => "; has not asked for input - remove it on both sides and pair again",
                });
            }
            let _ = out.write_str("\r\n");
        }
        let _ = out.write_str("   queue overflows:");
        for (target, count) in s.overflows.iter().enumerate() {
            let _ = write!(out, " {} {}", shared::target_name(target as u8), count);
        }
        let _ = out.write_str("\r\n");
        if s.host_pairing {
            let _ = out.write_str("   (open for pairing)\r\n");
        }
    });
}

fn devices(out: &mut Console) {
    shared::read_status(|s| {
        let _ = out.write_str("devices:\r\n");
        for (i, d) in s.devices.iter().enumerate() {
            let _ = write!(out, "   {}  ", i + 1);
            if !d.paired {
                let _ = out.write_str("empty\r\n");
                continue;
            }
            shared::write_addr(out, &d.addr);
            let _ = write!(out, "  {:<24} ", d.name.as_str());
            if d.connected {
                let _ = out.write_str("connected");
                for (flag, name) in [(d.keyboard, "keyboard"), (d.mouse, "mouse"), (d.hidpp, "hid++"), (d.classic, "classic")] {
                    if flag {
                        let _ = write!(out, " {name}");
                    }
                }
            } else {
                let _ = out.write_str("not connected");
            }
            let _ = out.write_str("\r\n");
            if d.connected {
                let _ = write!(out, "      link: ");
                match d.interval_us {
                    _ if d.classic => {
                        let _ = out.write_str("Bluetooth Classic");
                    }
                    0 => {
                        let _ = out.write_str("7.5-11.25 ms");
                    }
                    us => {
                        let _ = write!(out, "{}.{:02} ms, latency {}", us / 1000, us % 1000 / 10, d.latency);
                    }
                }
                let _ = write!(
                    out,
                    "; {} reports, {} pauses of 40-400 ms (longest {} ms)\r\n",
                    d.reports, d.gaps, d.longest_gap_ms
                );
            }
        }
    });
}
