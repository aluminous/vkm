# vkm

A KVM switch, minus the video, for Bluetooth keyboards and mice — firmware in
Rust for the nRF52840 Dongle (PCA10059).

Keyboards and mice pair with the dongle instead of with a computer. The dongle
then presents itself as a keyboard/mouse to several computers at once: the one
it is plugged into over USB, and up to four more over Bluetooth LE. Every
connection stays up all the time; switching only changes where reports are
routed, so it is instant and no computer sees a disconnect.

```
  BLE keyboard ─┐                         ┌─ USB host      (keyboard + mouse + HID++)
  BLE mouse    ─┼─►  vkm (nRF52840)  ─────┼─ BLE host 1    (HID over GATT)
  (up to 3)    ─┘     router/switch       └─ BLE hosts 2-4
```

## Status

**Works in hands-on use; some paths untested.** Tried on an nRF52840 Dongle
with a Logitech MX Ergo, a Bluetooth LE keyboard, the USB host and one
Bluetooth host: pairing, input relay, switching by button, console and a
diverted trackball button, button remapping over HID++, and reflashing through
Nordic's USB bootloader. Not yet tried on the
dongle: hotkeys other than a single switch key, diverted buttons reaching hosts,
keep-awake, the radio settings, relaying HID++ to software on a
host, and the least-recently-used replacement of a Bluetooth host. The hardware-independent logic (`core/`) is
unit tested. See [Bring-up notes](#bring-up-notes).

Bluetooth **LE only**: the nRF52840 has no Bluetooth Classic radio, so
keyboards and mice that only speak Classic cannot be used.

## Layout

| Path | What |
| --- | --- |
| `core/` | `no_std` logic, tested on the host: HID report descriptor parser, input router (merging, switching), hotkeys, HID++ relay bookkeeping, console (line editor, tab completion, command grammar) |
| `fw/` | The firmware: Embassy, Nordic SoftDevice Controller (`nrf-sdc`), TrouBLE host |
| `fw/src/usb.rs` | USB composite device |
| `fw/src/ble/central.rs` | Scanning, pairing and relaying keyboards/mice |
| `fw/src/ble/peripheral.rs` | Appearing as a keyboard/mouse to Bluetooth hosts; the configuration service |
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

Put the dongle in bootloader mode (press RESET, or send `dfu` from the web
configurator's console or the serial console; the red LED pulses and it
appears as "Open DFU Bootloader"), then:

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

The [web configurator](#web-configurator) is the normal way to set the dongle
up. The same commands are available on a serial console over USB, which is a
debug interface and off by default: without it the dongle is a plain USB
keyboard and mouse and nothing else. To get the serial console:

- hold the dongle's button (SW1, not RESET) while plugging it in - on for
  that power cycle only; or
- `console usb on` (from the web configurator's console) - stored; the dongle
  restarts with the serial port, until `console usb off`. Leave it on while
  developing: flashing over USB starts with `dfu` on this console.

With the console the dongle uses a different USB product ID (1209:0001; 0002
without), so a computer does not confuse the two layouts. Then open the port
with any terminal:

```bash
screen /dev/cu.usbmodem* 115200
```

`help` lists the commands; Tab completes, up/down recall history.

First-time setup:

1. `device scan` with the keyboard or mouse in pairing mode, then
   `device pair <n>`. A keyboard asks you to type a passkey shown on the
   console; a mouse just pairs. Up to three devices.
2. The USB host works immediately. For a Bluetooth host, run `host pair` (or
   hold the dongle's button for two seconds) and pick "VKM Input Device" in that computer's
   Bluetooth settings. Up to four.
3. `hotkey record recent`, then press the key, button or combination that
   should switch hosts (see [Hotkeys](#hotkeys)). The dongle's button always
   switches too. One press goes to the host used before the current one; a
   second press within 0.4 s goes on to the one before that. The first press
   switches straight away, so there is no wait for a possible second one.
   Holding the dongle's button for two seconds lets a new Bluetooth host pair
   for two minutes (same as `host pair`); so does holding a diverted trackball
   button whose hotkey is `recent`. If all four host slots are taken, the new
   host replaces the one that has gone unused the longest.

| Command | |
| --- | --- |
| `status` | active host, hotkeys, hosts, devices |
| `device scan [seconds]` / `pair <n>` / `list` / `forget <slot>` | keyboards and mice |
| `host pair` / `list` / `forget <slot>` / `disable <slot>` / `enable <slot>` | Bluetooth hosts; a disabled one stays paired but is turned away, see [Disabled hosts](#disabled-hosts) |
| `switch [recent\|next\|usb\|ble1…ble4]` | choose where input goes; `recent` is what the button does |
| `hotkey record <action>` / `list` / `set <n> <action>` / `clear <n>` / `cancel` | hotkeys; actions are `recent`, `next`, `usb`, `ble1`…`ble4` and `awake` (keep-awake on or off) |
| `awake off\|active\|dynamic\|all [hosts]` / `every <seconds>` / `with mouse` / `with key [name]` | keep computers awake, see [Keep-awake](#keep-awake) |
| `button list <slot>` / `map <slot> <button> <as>` / `clear <slot> <button>` | remap a Logitech device's buttons (HID++): `button map 1 dpi middle` makes one button act as another; stored and sent again on every connect |
| `button divert <slot> <button> [output]` | make such a button usable in hotkeys, and choose what hosts see of it; `button map 1 dpi switch` diverts it and adds the hotkey in one go |
| `radio measure [seconds]` / `slot <microseconds>` / `rhythm [on\|off]` | timing of the links, see [Radio time](#radio-time) |
| `hidpp ping <slot>` / `send <slot> <hex…>` | HID++ diagnostics |
| `log on\|off` | live event log |
| `console usb [on\|off]` | whether USB offers the serial console; changing it restarts the dongle |
| `reboot`, `dfu`, `version` | |

LEDs: dark most of the time. A one-second pulse shows where input goes, after
a switch or when the host in use connects: the single green LED for USB, the
colour LED for a Bluetooth host (1 = blue, 2 = red, 3 = green, 4 = purple). A
Bluetooth host that is selected but not connected blinks slowly. Fast blue
blink = open for a new Bluetooth host.

Two white flashes: keep-awake was turned on with its hotkey; one: off.

### Hotkeys

There are eight. Each is a key, modifier, mouse button, media key or diverted
Logitech button, or a combination of up to three of them plus modifiers,
pressed once or twice in quick succession.

Input is never held back to see whether a hotkey is coming, so:

- Only the press that completes a hotkey is kept from the host. The first tap
  of a double-tap and the first button of a combination get there: left and
  right button together is first a left click.
- A modifier by itself (`right ctrl`) works when it is tapped: pressed for less
  than 0.6 s with nothing else used meanwhile. The host sees it go down and up
  as it happens, and it keeps working in shortcuts.
- If one press completes several hotkeys, the one that asks for the most wins.

A key needs exactly the modifiers it was recorded with. A mouse button or media
key recorded without modifiers works whatever modifiers are held. The left or
right mouse button alone is refused.

Some buttons, such as a trackball's DPI button, send hosts nothing. `button
divert` makes them usable in hotkeys, and hosts see them as a key of your
choice, by default the first unused one from F13 on. A button that completes a
hotkey by itself is not sent as well.

### Disabled hosts

`host disable <slot>` drops a Bluetooth host's connection and turns it away
when it comes back, without forgetting its pairing. `host enable <slot>` lets it
in again; nothing has to be done on the computer. A disabled host cannot be
switched to and the dongle does not look for it.

If such a host connects while the dongle is open for pairing (`host pair`, or
the button held for two seconds), it is enabled again: whoever opened pairing
for it wants it to work.

A disabled computer keeps trying to reconnect. While the dongle is looking for
another host that is away, each attempt gets as far as being recognised and is
then dropped.

### Keep-awake

A computer that has received nothing from the dongle for a while gets a
little input of the dongle's own. How long that is differs every time: anything
up to `awake every <seconds>` (1 to 600, 30 unless set), so half of it on
average.

| | Which computers |
| --- | --- |
| `awake dynamic` | the connected hosts not in use, for as long as the one in use gets input. They stay awake while you work on another one, and all can go to sleep when you leave. This is the default |
| `awake active` | the host in use |
| `awake all` | every connected host, whether anyone is there or not |
| `awake off` | none |

Hosts named after the mode limit it to those: `awake dynamic usb ble1 ble3`
leaves `ble2` and `ble4` alone. Without names it is for all of them.

`awake with mouse`, the default, moves the pointer a few pixels in random steps
and back. `awake with key` taps Ctrl, and `awake with key <name>` another key:
`shift`, `alt`, `gui`, `f13` to `f24`, or any usage of the HID keyboard page in
hex (`0x47`). Repeated Shift taps may bring up Sticky Keys on Windows, and `gui`
opens the Start menu there. Neither is sent to the host in use
while you hold a mouse button, nor a key tap while you hold anything.

A computer kept awake may not lock its screen either, and one that you put to
sleep yourself may wake up again if it stays connected.

## Web configurator

<https://aluminous.github.io/vkm/> configures the dongle from a browser with
Web Bluetooth (Chrome or Edge on a computer or Android): hosts, keyboards and
mice, hotkeys, Logitech button actions, keep-awake, and a console. The page is
[docs/index.html](docs/index.html).

The computer or phone running the page does not have to be one of the dongle's
hosts and does not become one. Because of that the dongle needs to be told to
let it in: hold the dongle's button (or a diverted one with the hotkey `recent`) for two
seconds, which opens it for two minutes, and pick "VKM Configurator" in the browser's
list.

"VKM Configurator" is a second identity: while the dongle is open for pairing it
shows itself both as "VKM Input Device", the keyboard and mouse that hosts pair with, and
under another Bluetooth address as "VKM Configurator", which only serves the page
and cannot be paired with. A phone or computer that is already a host
gets a separate connection for the page that way. That matters on Android,
where Chrome cannot use the configuration service over the connection that
Android's own keyboard handling is using. A computer that is a paired host can
also pick "VKM Input Device" at any time, without the button; on a Mac that is quicker,
because macOS takes about half a minute over a first connection to
"VKM Configurator".

### Configuration protocol

The page talks to the dongle over a plain stream of text lines, so the same
protocol can be carried by anything that moves bytes both ways (Bluetooth
today; USB serial or HID later without changing it):

- **To the dongle:** console commands, one per line (`switch ble1`,
  `device scan 8`, `button divert 1 dpi`, …). `help` lists them.
- **From the dongle:** lines of text for a person, and lines of JSON for a
  program. A JSON line starts with `{` and has a `type`:
  - `status` — the answer to the `json` command: version, active host,
    whether pairing is open, every host and device slot, hotkeys, keep-awake
    and radio settings.
  - `found` (one per device) and `scan_end` — results of `device scan`.
  - `button` (one per control) and `buttons_end` — results of `button list`.
  - `recorded` or `record_failed` — how `hotkey record` ended.

Over Bluetooth the stream is a GATT service, `8a1f0001-3c5e-4b7a-9d2e-766b6d636667`:
write to characteristic `8a1f0002-…` and subscribe to `8a1f0003-…`. Writes and
notifications are arbitrary pieces of the stream; lines are split on newlines.
The `json` command also works on the serial console.

When a firmware update adds or removes a Bluetooth service, a host that is
already paired keeps using the list of services it remembers, and the page
fails with "handle is invalid" or "service not found" there. Turning that
host's Bluetooth off and on may refresh it; otherwise forget "VKM Input Device" on the host
and pair again. (The dongle does not yet announce such changes.)

## How it behaves

- **Fixed identity.** Hosts always see the same descriptors: boot keyboard,
  mouse (8 buttons, 16-bit X/Y, wheel, pan), consumer control, and a HID++
  long-message collection. Upstream reports are translated into these by
  parsing each device's report map, so the host never needs to re-enumerate.
- **Clean switches.** On a switch the old host is told everything was
  released, and the new host sees nothing until everything physically held
  has been let go — no stuck or phantom keys. The press that
  completes a hotkey is never forwarded.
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
- Every Bluetooth host is asked for an 11.25-15 ms interval with a
  peripheral latency of 30, which allows the dongle to skip up to 30 turns in
  a row on that link. It skips them only for a host that is waiting. For the
  host that receives input, and for a host that has asked the dongle
  something in the last few seconds (reading its services, the web
  configurator), it listens at every turn. That choice is the dongle's own
  and needs no agreement with the host, so it changes at once when you
  switch. `status` shows what each host agreed to.
- Each turn of a link has 1.25 ms set aside (`radio slot`). The radio
  controller's default is 7.5 ms: two devices at 11.25 ms would ask for more
  than there is, and turns that overlap are dropped. Measured with a trackball,
  a keyboard and one Bluetooth host: at 7.5 ms, with input going to USB, the
  trackball missed about half of its turns. With input going to the Bluetooth
  host, 2.5 ms cost the trackball 25-50 % and the host 33-67 %; 1.25 ms cost
  the trackball 25 % and the host none.
- `radio rhythm on` (off by default, experimental) asks mice for 7.5 ms and
  keyboards for 15 ms. Rhythms that are multiples of each other keep their
  distance; 11.25 and 15 ms collide regularly. A device is asked once, and if
  it then asks for something else it gets that and is left alone.

`radio measure 10` counts for ten seconds what every link got while you use the
mouse. "Missed" turns are the ones lost to other links. For a waiting host they
include the turns skipped on purpose, and "silent" ones are normal for a device
that is not being used.

## Bring-up notes

Things learned on the first boots, then assumptions still untested:

- The bootloader build keeps the top 64 bytes of RAM free
  (`fw/memory-bootloader.x`). Nordic's bootloader reads 16 bytes above the
  application's initial stack pointer when it hands over, and faults if the
  stack starts at the very end of RAM.
- USB assumes bus power is always present (the dongle has no other supply).
  Powered from a probe alone, the USB side simply never comes up.
- Connection intervals: devices are asked for 7.5–11.25 ms. With three
  devices and four hosts the controller may need longer intervals or shorter
  event lengths to schedule everything.
- Hi-res scrolling and other vendor features only work through HID++ software
  on the host; the plain mouse report carries ordinary wheel steps.
- A device whose report map uses usage *lists* (rather than ranges) for array
  fields is not translated; `log on` plus the debug log show what was parsed.

## License

MIT, see [LICENSE](LICENSE).
