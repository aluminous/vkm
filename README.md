# vkm

A KVM switch, minus the video, for Bluetooth keyboards and mice — firmware in
Rust for the nRF52840 Dongle (PCA10059).

Keyboards and mice pair with the dongle instead of with a computer. The dongle
then presents itself as a keyboard/mouse to several computers at once: the one
it is plugged into over USB, and up to two more over Bluetooth LE. Every
connection stays up all the time; switching only changes where reports are
routed, so it is instant and no computer sees a disconnect.

```
  BLE keyboard ─┐                         ┌─ USB host      (keyboard + mouse + HID++ + serial console)
  BLE mouse    ─┼─►  vkm (nRF52840)  ─────┼─ BLE host 1    (HID over GATT)
  (up to 3)    ─┘     router/switch       └─ BLE host 2
```

## Status

**Works in hands-on use; some paths untested.** Tried on an nRF52840 Dongle
with a Logitech MX Ergo, a Bluetooth LE keyboard, the USB host and one
Bluetooth host: pairing, input relay, switching by button, console and a
diverted trackball button, button remapping over HID++, and reflashing through
Nordic's USB bootloader. Not yet exercised: relaying HID++ to software on a
host, a second Bluetooth host, the console over Bluetooth, and running from a
USB charger with no USB host. The hardware-independent logic (`core/`) is
unit tested. See [Bring-up notes](#bring-up-notes).

Bluetooth **LE only**: the nRF52840 has no Bluetooth Classic radio, so
keyboards and mice that only speak Classic cannot be used.

## Layout

| Path | What |
| --- | --- |
| `core/` | `no_std` logic, tested on the host: HID report descriptor parser, input router (merging, switching, switch key), HID++ relay bookkeeping, console (line editor, tab completion, command grammar) |
| `fw/` | The firmware: Embassy, Nordic SoftDevice Controller (`nrf-sdc`), TrouBLE host |
| `fw/src/usb.rs` | USB composite device |
| `fw/src/ble/central.rs` | Scanning, pairing and relaying keyboards/mice |
| `fw/src/ble/peripheral.rs` | Appearing as a keyboard/mouse to Bluetooth hosts; console over BLE |
| `fw/src/shared.rs` | Queues and state shared between tasks; the switch itself |

## Build and test

```bash
cd core && cargo test
```

```bash
cd fw && cargo build --release
```

The pinned toolchain (`rust-toolchain.toml`) is installed automatically by
rustup.

## Flashing

### With a debug probe (default)

This is the path for a dongle whose factory bootloader has been erased.
Wire SWDIO, SWDCLK, GND and VTref to the pads on the underside of the dongle,
install probe-rs once:

```bash
brew install probe-rs-tools
```

then, with the dongle plugged into USB for power:

```bash
cd fw && cargo run --release
```

That flashes, resets, and streams the firmware's debug log. Pairings and
settings live in the last pages of application flash and survive reflashing.

The first boot sets the chip's I/O regulator to 3.0 V (it defaults to 1.8 V,
too low for the blue LED) and resets once. This is the same setting Nordic's
own dongle firmware uses.

### Through Nordic's USB bootloader

With the bootloader on the dongle, no probe is needed. Install the tool once:

```bash
cargo install nrfdfu
```

Put the dongle in bootloader mode (press RESET, or type `dfu` on the console;
the red LED pulses and it appears as "Open DFU Bootloader"), then:

```bash
cd fw && cargo build --release --features bootloader && nrfdfu target/thumbv7em-none-eabihf/release/vkm-fw
```

`nrfdfu` ends with "error while reading from serial port: Operation timed
out". That is the bootloader restarting into vkm, not a failure.

#### Restoring the bootloader

A dongle that was flashed with a probe has lost the factory bootloader. To put
it back, flash `open_bootloader_usb_mbr_pca10059_debug.hex` from Nordic's nRF5
SDK 17.1.0 (`examples/dfu/open_bootloader/pca10059_usb_debug/hex/`):

```bash
probe-rs download --chip nRF52840_xxAA --binary-format hex --restore-unwritten open_bootloader_usb_mbr_pca10059_debug.hex
```

`--restore-unwritten` keeps the chip's other settings, in particular the one
that leaves the debug port unlocked. Erase the old application first
(anything left between `0x1000` and `0xE0000`), or the bootloader will not
start. The probe and bootloader builds are not interchangeable: the bootloader
only starts applications it installed itself.

#### Build options for working without a probe

- `--features bringup`: after a crash or hang, restart with USB only and
  print the reason on the console; return to the bootloader if USB is not up
  within 15 seconds. Not for normal use: it will not run from a USB charger.
- `--features usb-only`: leave Bluetooth out.

In every build the console banner shows the last crash message, if there was
one since the dongle was plugged in.

## Using it

The dongle exposes a serial port. Open it with any terminal:

```bash
screen /dev/cu.usbmodem* 115200
```

`help` lists the commands; Tab completes, up/down recall history.

First-time setup:

1. `device scan` with the keyboard or mouse in pairing mode, then
   `device pair <n>`. A keyboard asks you to type a passkey shown on the
   console; a mouse just pairs. Up to three devices.
2. The USB host works immediately. For a Bluetooth host, run `host pair` (or
   hold the dongle's button for two seconds) and pick "vkm" in that computer's
   Bluetooth settings. Up to two.
3. `hotkey record`, then press the key combination, extra mouse button or
   media key that should switch hosts. The dongle's button always switches too.
   One press goes to the host used before the current one; a second press
   within 0.4 s goes on to the one before that. The first press switches
   straight away, so there is no wait for a possible second one.

| Command | |
| --- | --- |
| `status` | active host, switch key, hosts, devices |
| `device scan [seconds]` / `pair <n>` / `list` / `forget <slot>` | keyboards and mice |
| `host pair` / `list` / `forget <slot>` | Bluetooth hosts |
| `switch [recent\|next\|usb\|ble1\|ble2]` | choose where input goes; `recent` is what the button does |
| `hotkey record` / `clear` / `show` | the switch key |
| `button list <slot>` / `map <slot> <button> <as>` / `clear <slot> <button>` | remap a Logitech device's buttons (HID++): `button map 1 dpi middle` makes one button act as another, `button map 1 dpi switch` makes it switch hosts without giving up another button; stored and sent again on every connect |
| `hidpp ping <slot>` / `send <slot> <hex…>` | HID++ diagnostics |
| `log on\|off` | live event log |
| `reboot`, `dfu`, `version` | |

The same console is available over Bluetooth to a paired host, as a
Nordic-UART-style service that BLE terminal apps understand.

LEDs: green = input goes to USB, blue = Bluetooth host 1, red = Bluetooth
host 2; blinking = that host is not connected; fast blue blink = open for a new
Bluetooth host.

## How it behaves

- **Fixed identity.** Hosts always see the same descriptors: boot keyboard,
  mouse (8 buttons, 16-bit X/Y, wheel, pan), consumer control, and a HID++
  long-message collection. Upstream reports are translated into these by
  parsing each device's report map, so the host never needs to re-enumerate.
- **Clean switches.** On a switch the old host is told everything was
  released, and the new host sees nothing until everything physically held
  has been let go — no stuck or phantom keys. The switch key itself is never
  forwarded.
- **HID++.** Messages are relayed both ways. A host can address device index
  `0xFF` (the first connected HID++ device, as if directly connected) or
  `1..3` (the device in that input slot, like a receiver). Answers return to
  the host that asked.
- **USB IDs.** `1209:0001`, the pid.codes test ID. Change `VID`/`PID` in
  `fw/src/usb.rs` (and the PnP ID in `fw/src/ble/peripheral.rs`) if you want
  host software to treat it as a specific device.

### Radio time

There is one radio for every link. The order of priority is smooth input,
then immediate switching between connected hosts, and only then quick
reconnection of devices that are away. So the dongle keeps idle links quiet:

- It only advertises while a paired host is away or `host pair` is open.
- It only looks for paired keyboards and mice that are away while no input
  has arrived for a second, and stops the moment input resumes. A device
  that wakes up while another is in constant use connects at the next pause.
- A Bluetooth host that is not receiving input is asked for a 15-30 ms
  interval with a peripheral latency of 30, which lets the dongle skip most
  of its turns on that link. It can still send at any turn, so switching to
  that host stays immediate; what the host sends (lock LEDs, HID++, console
  typing) can take up to a second while it is idle. The active host is asked
  for 11.25-15 ms with no latency. `status` shows what each host agreed to.

## Bring-up notes

Things learned on the first boots, then assumptions still untested:

- The bootloader build keeps the top 64 bytes of RAM free
  (`fw/memory-bootloader.x`). Nordic's bootloader reads 16 bytes above the
  application's initial stack pointer when it hands over, and faults if the
  stack starts at the very end of RAM.
- USB assumes bus power is always present (the dongle has no other supply).
  Powered from a probe alone, the USB side simply never comes up.
- Connection intervals: devices are asked for 7.5–11.25 ms. With three
  devices and two hosts the controller may need longer intervals or shorter
  event lengths to schedule everything.
- Hi-res scrolling and other vendor features only work through HID++ software
  on the host; the plain mouse report carries ordinary wheel steps.
- A device whose report map uses usage *lists* (rather than ranges) for array
  fields is not translated; `log on` plus the debug log show what was parsed.

## License

MIT, see [LICENSE](LICENSE).
