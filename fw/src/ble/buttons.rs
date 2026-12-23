//! Button remapping for Logitech devices, over HID++ feature 0x1B04
//! ("reprogrammable controls"). The device forgets a remap when it is
//! switched off, so remaps are stored here and sent again on every connect.

use core::fmt::Write;
use core::sync::atomic::Ordering;

use embassy_time::{with_timeout, Duration};
use vkm_core::console::{control_name, CONTROL_SWITCH};
use vkm_core::hidpp::{Message, Origin, CONSOLE_SW_ID};
use vkm_core::hotkey::{divert, Trigger};
use vkm_core::report::HIDPP_LONG_LEN;

use super::Ctx;
use crate::shared::{self, ButtonOp, Console, HIDPP_REPLY, HIDPP_WAITING};
use crate::store::{ButtonMaps, Key};

const FEATURE_REPROG_CONTROLS: u16 = 0x1B04;

/// Send one request to the device in `slot` and wait for its answer.
async fn request(slot: usize, feature: u8, function: u8, params: &[u8]) -> Result<Message, &'static str> {
    let mut msg: Message = [0; HIDPP_LONG_LEN];
    msg[0] = slot as u8 + 1;
    msg[1] = feature;
    msg[2] = function << 4 | CONSOLE_SW_ID;
    msg[3..3 + params.len()].copy_from_slice(params);
    while HIDPP_REPLY.try_receive().is_ok() {}
    HIDPP_WAITING.store(true, Ordering::Relaxed);
    let result = if shared::hidpp_from_host(Origin::Console, msg) {
        let answer = async {
            loop {
                let r = HIDPP_REPLY.receive().await;
                if r[1] == feature && r[2] == msg[2] {
                    return Ok(r);
                }
                // Error: [index, 0xFF, feature, function, code]
                if r[1] == 0xFF && r[2] == feature && r[3] == msg[2] {
                    return Err(match r[4] {
                        2 => "the device refused: it has no such button, or the button cannot act as that",
                        5 => "the device refused: not allowed",
                        _ => "the device refused the request",
                    });
                }
            }
        };
        with_timeout(Duration::from_secs(1), answer)
            .await
            .unwrap_or(Err("the device did not answer"))
    } else {
        Err("no connected HID++ device in that slot")
    };
    HIDPP_WAITING.store(false, Ordering::Relaxed);
    result
}

/// Where the device keeps the remapping feature.
async fn feature(slot: usize) -> Result<u8, &'static str> {
    let r = request(slot, 0, 0, &FEATURE_REPROG_CONTROLS.to_be_bytes()).await?;
    match r[3] {
        0 => Err("this device cannot remap buttons (no HID++ feature 1B04)"),
        index => Ok(index),
    }
}

async fn remap(slot: usize, feature: u8, cid: u16, target: u16) -> Result<(), &'static str> {
    let c = cid.to_be_bytes();
    // Flags: bit 1 says "set diverting", bit 0 is its new value. A
    // diverted button is reported to us in a message of its own instead
    // of acting as a button.
    let params = if divert::is(target) {
        [c[0], c[1], 0x03, 0, 0]
    } else {
        let t = target.to_be_bytes();
        [c[0], c[1], 0x02, t[0], t[1]]
    };
    request(slot, feature, 3, &params).await.map(|_| ())
}

/// Tell the input path which buttons of this device are diverted.
fn watch(slot: usize, feature: u8, maps: &ButtonMaps) {
    let diverted = maps.maps.iter().filter(|(_, target)| divert::is(*target));
    shared::set_diverted(slot, feature, diverted.map(|(cid, target)| (*cid, divert::shown(*target))).collect());
}

fn write_control(out: &mut impl Write, cid: u16) {
    match control_name(cid) {
        Some(name) => {
            let _ = write!(out, "{name}");
        }
        None => {
            let _ = write!(out, "0x{cid:04x}");
        }
    }
}

async fn list(ctx: &Ctx<'_>, slot: usize) -> Result<(), &'static str> {
    let feature = feature(slot).await?;
    let count = request(slot, feature, 0, &[]).await?[3];
    let mut out = Console::All;
    let _ = write!(out, "\r\nbuttons of device {}:\r\n", slot + 1);
    for n in 0..count {
        let info = request(slot, feature, 1, &[n]).await?;
        let cid = u16::from_be_bytes([info[3], info[4]]);
        let (remappable, divertable) = (info[7] & 0x10 != 0, info[7] & 0x20 != 0);
        let reporting = request(slot, feature, 2, &[info[3], info[4]]).await?;
        let target = u16::from_be_bytes([reporting[6], reporting[7]]);
        let diverted = reporting[5] & 0x01 != 0;
        let ours = ctx.buttons.borrow()[slot].maps.iter().find(|(c, t)| *c == cid && divert::is(*t)).map(|(_, t)| *t);
        let mut shown: heapless::String<24> = heapless::String::new();
        if let Some(target) = ours {
            let _ = divert::write(&mut shown, target);
        }
        shared::event(format_args!(
            "{{\"type\":\"button\",\"slot\":{},\"cid\":{},\"name\":{},\"remap\":{},\"divert\":{},\"switch\":{},\"target\":{},\"as\":{}}}",
            slot + 1,
            cid,
            shared::Json(control_name(cid).unwrap_or("")),
            remappable,
            divertable,
            diverted,
            if target == cid { 0 } else { target },
            shared::Json(&shown)
        ));
        // After the event: a configuration tool only reads a line as JSON
        // if nothing stands before it.
        let _ = write!(out, "  0x{cid:04x}  {:<10}  ", control_name(cid).unwrap_or(""));
        if diverted {
            let _ = match ours {
                Some(_) => write!(out, "for hotkeys; hosts see {shown}"),
                None => out.write_str("diverted by software on a host"),
            };
        } else if target != 0 && target != cid {
            let _ = out.write_str("acts as ");
            write_control(&mut out, target);
        } else {
            let _ = out.write_str(match (remappable, divertable) {
                (true, true) => "can act as another button, or be used in hotkeys",
                (true, false) => "can act as another button",
                (false, true) => "can be used in hotkeys",
                (false, false) => "fixed",
            });
        }
        let _ = out.write_str("\r\n");
    }
    shared::event(format_args!("{{\"type\":\"buttons_end\",\"slot\":{}}}", slot + 1));
    shared::prompt();
    Ok(())
}

async fn map(ctx: &Ctx<'_>, slot: usize, cid: u16, target: u16) -> Result<(), &'static str> {
    let mut maps = ctx.buttons.borrow()[slot].clone();
    maps.maps.retain(|(c, _)| *c != cid);
    // "switch" is short for diverting it and giving it the hotkey.
    let switch = target == CONTROL_SWITCH;
    if switch && !shared::room_for(&Trigger::control(slot as u8, cid)) {
        return Err(shared::HOTKEYS_FULL);
    }
    let target = if switch || target == divert::AUTO { free_output(ctx, slot, &maps) } else { target };
    if target != cid && maps.maps.push((cid, target)).is_err() {
        return Err("at most 6 changed buttons per device - clear one first");
    }
    let feature = feature(slot).await?;
    remap(slot, feature, cid, target).await?;
    ctx.store.lock().await.save_buttons(Key::Buttons(slot), &maps).await;
    watch(slot, feature, &maps);
    ctx.buttons.borrow_mut()[slot] = maps;
    let hotkeys_changed = if switch {
        shared::add_switch_hotkey(Trigger::control(slot as u8, cid))
    } else {
        !divert::is(target) && shared::drop_control_hotkeys(slot, Some(cid))
    };
    if hotkeys_changed {
        super::save_hotkeys(ctx).await;
    }
    let mut out = Console::All;
    let _ = out.write_str("\r\n");
    write_control(&mut out, cid);
    if target == cid {
        let _ = out.write_str(" is itself again");
    } else if divert::is(target) {
        let _ = out.write_str(" can be used in hotkeys; hosts see ");
        let _ = divert::write(&mut out, target);
    } else {
        let _ = out.write_str(" now acts as ");
        write_control(&mut out, target);
    }
    if hotkeys_changed {
        let _ = out.write_str(if switch { "; it now switches hosts" } else { "; its hotkey was removed" });
    }
    let _ = out.write_str("\r\n");
    shared::prompt();
    Ok(())
}

/// A key for hosts to see that no other diverted button uses. `maps` is
/// what the device in `slot` is about to have.
pub fn free_output(ctx: &Ctx<'_>, slot: usize, maps: &ButtonMaps) -> u16 {
    let all = ctx.buttons.borrow();
    let others = all.iter().enumerate().filter(|(n, _)| *n != slot).flat_map(|(_, m)| m.maps.iter());
    divert::free(others.chain(maps.maps.iter()).map(|(_, target)| *target))
}

/// Send the stored remaps to a device that has just connected.
async fn apply(ctx: &Ctx<'_>, slot: usize) -> Result<(), &'static str> {
    let maps = ctx.buttons.borrow()[slot].clone();
    if maps.maps.is_empty() {
        return Ok(());
    }
    let feature = feature(slot).await?;
    for (cid, target) in maps.maps.iter() {
        remap(slot, feature, *cid, *target).await?;
    }
    watch(slot, feature, &maps);
    shared::log(format_args!("device {}: {} button remaps applied", slot + 1, maps.maps.len()));
    Ok(())
}

pub async fn run(ctx: &Ctx<'_>, slot: usize, op: ButtonOp) {
    let result = match op {
        ButtonOp::List => list(ctx, slot).await,
        ButtonOp::Map { cid, target } => map(ctx, slot, cid, target).await,
        ButtonOp::Clear { cid } => map(ctx, slot, cid, cid).await,
        ButtonOp::Apply => apply(ctx, slot).await,
    };
    if let Err(e) = result {
        shared::announce(format_args!("buttons of device {}: {}", slot + 1, e));
    }
}
