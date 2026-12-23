# vkm

vkm is a KVM switch, minus the video, for Bluetooth keyboards and mice. It is
firmware in Rust for the nRF52840 Dongle (PCA10059).

Keyboards and mice pair with the dongle instead of with a computer. The dongle
then presents itself as a keyboard and mouse to several computers at once: the
one it is plugged into over USB, and up to four more over Bluetooth LE. Every
connection stays up all the time. Switching only changes where the dongle
routes reports, so it is instant and no computer sees a disconnect.

```
  BLE keyboard ─┐                         ┌─ USB host      (keyboard + mouse + HID++)
  BLE mouse    ─┼─►  vkm (nRF52840)  ─────┼─ BLE host 1    (HID over GATT)
  (up to 3)    ─┘     router/switch       └─ BLE hosts 2-4
```

## Status

**vkm works in hands-on use, but some paths are untested.** It was tried on an
nRF52840 Dongle with a Logitech MX Ergo, a Bluetooth LE keyboard, the USB host
and one Bluetooth host. These paths were tried: pairing, input relay, switching
by button, console and a diverted trackball button, button remapping over
HID++, and reflashing through Nordic's USB bootloader. These have not yet been
tried on the dongle: hotkeys other than a single switch key, diverted buttons
reaching hosts, keep-awake, the radio settings, relaying HID++ to software on a
host, and the least-recently-used replacement of a Bluetooth host. The
hardware-independent logic (`core/`) is unit tested. See
[Bring-up notes](#bring-up-notes).

vkm supports Bluetooth **LE only**. The nRF52840 has no Bluetooth Classic
radio, so keyboards and mice that only support Classic cannot be used.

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

rustup installs the pinned toolchain (`rust-toolchain.toml`) automatically.

## Flashing

### With a debug probe (default)

Use this method for a dongle whose factory bootloader has been erased.
Wire SWDIO, SWDCLK, GND and VTref to the pads on the underside of the dongle,
and install probe-rs once:

```bash
brew install probe-rs-tools
```

Then, with the dongle plugged into USB for power, run:

```bash
cd fw && cargo run --release
```

This command flashes and resets the dongle, then streams the firmware's debug
log. The firmware stores pairings and settings in the last pages of application
flash, and reflashing does not erase them.

The chip's I/O regulator defaults to 1.8 V, which is too low for the blue LED.
The first boot sets it to 3.0 V and resets once. This is the same setting
Nordic's own dongle firmware uses.

### Through Nordic's USB bootloader

With the bootloader on the dongle, no probe is needed. Install the tool once:

```bash
cargo install nrfdfu
```

To put the dongle in bootloader mode, press RESET, or send `dfu` from the web
configurator's console or the serial console. The red LED pulses and the dongle
appears as "Open DFU Bootloader". Then run:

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
that leaves the debug port unlocked. First erase the old application, which is
anything left between `0x1000` and `0xE0000`. Otherwise the bootloader will not
start. The probe and bootloader builds are not interchangeable, because the
bootloader only starts applications it installed itself.

#### Build options for working without a probe

- `--features bringup`: after a crash or hang, restart with USB only and
  print the reason on the console. Return to the bootloader if USB is not up
  within 15 seconds. This build is not for normal use, because it will not run
  from a USB charger.
- `--features usb-only`: leave Bluetooth out.

In every build the console banner shows the last crash message, if there was
one since the dongle was plugged in.

## Using it

The [web configurator](#web-configurator) is the normal way to set the dongle
up. The same commands are available on a serial console over USB. That console
is a debug interface and is off by default. Without it the dongle is a plain
USB keyboard and mouse and nothing else. To get the serial console, do one of
these:

- Hold the dongle's button (SW1, not RESET) while plugging it in. The console
  is then on for that power cycle only.
- Run `console usb on` from the web configurator's console. The dongle stores
  this setting and restarts with the serial port, which stays on until
  `console usb off`. Leave it on while developing, because flashing over USB
  starts with `dfu` on this console.

The dongle uses USB product ID 1209:0001 with the console and 0002 without it,
so a computer does not confuse the two layouts. Then open the port with any
terminal:

```bash
screen /dev/cu.usbmodem* 115200
```

`help` lists the commands. The Tab key completes them, and the up and down keys
recall history.

First-time setup:

1. Run `device scan` with the keyboard or mouse in pairing mode, then
   `device pair <n>`. A keyboard asks you to type a passkey shown on the
   console. A mouse pairs without a passkey. You can pair up to three devices.
2. The USB host works immediately. For a Bluetooth host, run `host pair` or
   hold the dongle's button for two seconds. Then pick "VKM Input Device" in
   that computer's Bluetooth settings. You can pair up to four Bluetooth hosts.
3. Run `hotkey record recent`, then press the key, button or combination that
   should switch hosts (see [Hotkeys](#hotkeys)). The dongle's button always
   switches too. One press goes to the host used before the current one. A
   second press within 0.4 s goes on to the one before that. The first press
   switches straight away, so there is no wait for a possible second one.
   Holding the dongle's button for two seconds lets a new Bluetooth host pair
   for two minutes, the same as `host pair`. Holding a diverted trackball
   button whose hotkey is `recent` does the same. If all four host slots are
   taken, the new host replaces the one that has gone unused the longest.

| Command | |
| --- | --- |
| `status` | active host, hotkeys, hosts, devices |
| `device scan [seconds]` / `pair <n>` / `list` / `forget <slot>` | keyboards and mice |
| `host pair` / `list` / `forget <slot>` / `disable <slot>` / `enable <slot>` | Bluetooth hosts; a disabled one stays paired but the dongle refuses it, see [Disabled hosts](#disabled-hosts) |
| `switch [recent\|next\|usb\|ble1…ble4]` | choose where input goes; `recent` is what the button does |
| `hotkey record <action>` / `list` / `set <n> <action>` / `clear <n>` / `cancel` | hotkeys; actions are `recent`, `next`, `usb`, `ble1`…`ble4` and `awake` (keep-awake on or off) |
| `awake off\|active\|dynamic\|all [hosts]` / `every <seconds>` / `with mouse` / `with key [name]` / `with both [name]` | keep computers awake, see [Keep-awake](#keep-awake) |
| `button list <slot>` / `map <slot> <button> <as>` / `clear <slot> <button>` | remap a Logitech device's buttons (HID++): `button map 1 dpi middle` makes one button act as another; stored and sent again on every connect |
| `button divert <slot> <button> [output]` | make such a button usable in hotkeys, and choose what hosts see of it; `button map 1 dpi switch` diverts it and adds the hotkey in one go |
| `radio measure [seconds]` / `slot <microseconds>` / `rhythm [on\|off]` | timing of the links, see [Radio time](#radio-time) |
| `hidpp ping <slot>` / `send <slot> <hex…>` | HID++ diagnostics |
| `log on\|off` | live event log |
| `console usb [on\|off]` | whether USB offers the serial console; changing it restarts the dongle |
| `reboot`, `dfu`, `version` | |

The LEDs are dark most of the time. After a switch or when the host in use
connects, a one-second pulse shows where input goes. The single green LED means
USB, and the colour LED means a Bluetooth host (1 = blue, 2 = red, 3 = green,
4 = purple). The colour LED blinks slowly for a Bluetooth host that is selected
but not connected. A fast blue blink means the dongle is open for a new
Bluetooth host.

Two white flashes mean that keep-awake was turned on with its hotkey. One white
flash means that it was turned off with its hotkey.

### Hotkeys

There are eight hotkeys. Each is a key, modifier, mouse button, media key or
diverted Logitech button, or a combination of up to three of them plus
modifiers, pressed once or twice in quick succession.

The dongle never holds input back to see whether a hotkey is coming, so:

- The host receives everything except the press that completes a hotkey. The
  first tap of a double-tap and the first button of a combination reach the
  host. For example, pressing the left and right buttons together is first a
  left click.
- A modifier by itself (`right ctrl`) works when it is tapped. A tap is a press
  of less than 0.6 s with nothing else used meanwhile. The host sees the
  modifier go down and up as it happens, and the modifier keeps working in
  shortcuts.
- If one press completes several hotkeys, only the one that needs the most
  inputs takes effect.

A key needs exactly the modifiers it was recorded with. A mouse button or media
key recorded without modifiers works whatever modifiers are held. The dongle
refuses the left or right mouse button alone as a hotkey.

Some buttons, such as a trackball's DPI button, send hosts nothing. `button
divert` makes them usable in hotkeys. Hosts see them as a key of your choice, by
default the first unused one from F13 on. The dongle does not also send hosts a
button that completes a hotkey by itself.

### Disabled hosts

`host disable <slot>` drops a Bluetooth host's connection and refuses the host
when it comes back, without forgetting its pairing. `host enable <slot>` lets it
connect again. You do not have to do anything on the computer. You cannot switch
to a disabled host, and the dongle does not look for it.

If such a host connects while the dongle is open for pairing (`host pair`, or
the button held for two seconds), the dongle enables it again, because whoever
opened pairing for it wants it to work.

A disabled computer keeps trying to reconnect. While the dongle is looking for
another host that is away, each attempt gets far enough for the dongle to
recognise the computer. The dongle then drops the connection.

### Keep-awake

When a computer has received nothing from the dongle for a while, the dongle
sends it a little input of its own. The wait differs every time. It is anything
up to `awake every <seconds>` (1 to 600, 30 unless set), so half of that on
average.

| | Which computers |
| --- | --- |
| `awake dynamic` | the connected hosts not in use, for as long as the one in use gets input. They stay awake while you work on another one, and all can go to sleep when you leave. This is the default |
| `awake active` | the host in use |
| `awake all` | every connected host, whether anyone is there or not |
| `awake off` | none |

Hosts named after the mode limit it to those hosts. For example,
`awake dynamic usb ble1 ble3` leaves `ble2` and `ble4` alone. Without names the
mode applies to all of them.

`awake with mouse`, the default, moves the pointer a few pixels in random steps
and back. `awake with key` taps Ctrl. `awake with key <name>` taps another key:
`shift`, `alt`, `gui`, `f13` to `f24`, or any usage of the HID keyboard page in
hex (`0x47`). Repeated Shift taps may bring up Sticky Keys on Windows, and `gui`
opens the Start menu there. `awake with both` does both, the pointer movement
and then a tap of Ctrl, and `awake with both <name>` taps another key. Use it
when one computer only reacts to the pointer and another only to a key. The
dongle sends the host in use neither pointer
movement nor key taps while you hold a mouse button. It also sends that host no
key tap while you hold anything.

A computer kept awake may not lock its screen either. A computer that you put to
sleep yourself may wake up again if it stays connected.

## Web configurator

<https://aluminous.github.io/vkm/> configures the dongle from a browser with
Web Bluetooth (Chrome or Edge on a computer or Android). It covers hosts,
keyboards and mice, hotkeys, Logitech button actions and keep-awake, and it has
a console. The page is [docs/index.html](docs/index.html).

The computer or phone running the page does not have to be one of the dongle's
hosts and does not become one. Because of that you need to tell the dongle to
let it in. Hold the dongle's button (or a diverted one with the hotkey `recent`)
for two seconds. This opens the dongle for two minutes. Then pick
"VKM Configurator" in the browser's list.

"VKM Configurator" is a second identity. While the dongle is open for pairing it
shows itself under two names. One is "VKM Input Device", the keyboard and mouse
that hosts pair with. The other, under another Bluetooth address, is
"VKM Configurator", which only serves the page and cannot be paired with. A
phone or computer that is already a host gets a separate connection for the page
that way. That matters on Android, where Chrome cannot use the configuration
service over the connection that Android's own keyboard handling is using. A
computer that is a paired host can also pick "VKM Input Device" at any time,
without the button. On a Mac that is quicker, because macOS takes about half a
minute over a first connection to "VKM Configurator".

### Configuration protocol

The page and the dongle exchange a plain stream of text lines, so anything that
moves bytes both ways can carry the same protocol. Today that is Bluetooth. USB
serial or HID could carry it later without changing it. The stream contains:

- **To the dongle:** console commands, one per line (`switch ble1`,
  `device scan 8`, `button divert 1 dpi`, …). `help` lists them.
- **From the dongle:** lines of text for a person, and lines of JSON for a
  program. A JSON line starts with `{` and has a `type`:
  - `status`: the answer to the `json` command. It holds the version, active
    host, whether pairing is open, every host and device slot, hotkeys,
    keep-awake and radio settings.
  - `found` (one per device) and `scan_end`: results of `device scan`.
  - `button` (one per control) and `buttons_end`: results of `button list`.
  - `recorded` or `record_failed`: how `hotkey record` ended.

Over Bluetooth the stream is a GATT service, `8a1f0001-3c5e-4b7a-9d2e-766b6d636667`.
Write to characteristic `8a1f0002-…` and subscribe to `8a1f0003-…`. Writes and
notifications are arbitrary pieces of the stream. Newlines separate the lines.
The `json` command also works on the serial console.

When a firmware update adds or removes a Bluetooth service, a host that is
already paired keeps using the list of services it remembers. On that host the
page fails with "handle is invalid" or "service not found". Turning the host's
Bluetooth off and on may refresh the list. Otherwise, forget "VKM Input Device"
on the host and pair again. The dongle does not yet announce such changes.

## How it behaves

- Hosts always see the same descriptors: boot keyboard, mouse
  (8 buttons, 16-bit X/Y, wheel, pan), consumer control, and a HID++
  long-message collection. The dongle translates upstream reports into these by
  parsing each device's report map, so the host never needs to re-enumerate.
- On a switch the dongle tells the old host that everything was released. The
  new host sees nothing until you have let go of everything physically held. As
  a result there are no stuck or phantom keys. The dongle never forwards the
  press that completes a hotkey.
- The dongle relays HID++ messages both ways. A host can address device index
  `0xFF` (the first connected HID++ device, as if directly connected) or
  `1..3` (the device in that input slot, like a receiver). Answers return to
  the host that asked.
- The USB ID is `1209:0001`, the pid.codes test ID. Change `VID`/`PID` in
  `fw/src/usb.rs` (and the PnP ID in `fw/src/ble/peripheral.rs`) if you want
  host software to treat it as a specific device.

### Radio time

All links share one radio. The order of priority is smooth input,
then immediate switching between connected hosts, and only then quick
reconnection of devices that are away. So the dongle keeps idle links quiet:

- It only advertises while a paired host is away or `host pair` is open. While
  a keyboard or mouse is sending input to a host, it advertises every 417.5 ms
  instead of every 160 ms, because each advertisement can cost that input a
  turn. A host that comes back while you are working on another one then takes
  a few seconds longer to connect.
- It only looks for paired keyboards and mice that are away while no input
  has arrived for a second, and stops the moment input resumes. A device
  that wakes up while another is in constant use connects at the next pause.
- The dongle asks every Bluetooth host for an 11.25-15 ms interval with a
  peripheral latency of 30. This latency allows the dongle to skip up to 30
  turns in a row on that link. It skips them only for a host that is waiting.
  For the host that receives input, and for a host that has asked the dongle
  something in the last few seconds (reading its services, the web
  configurator), it listens at every turn. That choice is the dongle's own
  and needs no agreement with the host, so it changes at once when you
  switch. `status` shows what each host agreed to.
- The dongle sets aside 1.25 ms for each turn of a link (`radio slot`). The
  radio controller's default is 7.5 ms. At that default, two devices at 11.25 ms
  would ask for more time than there is, and turns that overlap are dropped.
  The following losses were measured with a trackball, a keyboard and one
  Bluetooth host. At 7.5 ms, with input going to USB, the trackball missed
  about half of its turns. With input going to the Bluetooth host, 2.5 ms cost
  the trackball 25-50 % and the host 33-67 %. With input still going to the
  Bluetooth host, 1.25 ms cost the trackball 25 % and the host none.
- `radio rhythm on` (off by default, experimental) asks mice for 7.5 ms and
  keyboards for 15 ms. Rhythms that are multiples of each other stay a fixed
  time apart, but 11.25 and 15 ms collide regularly. The dongle asks each device
  once. If the device then asks for something else, the dongle grants that and
  does not ask again.

`radio measure 10` counts for ten seconds what every link got while you use the
mouse. "Missed" turns are the ones lost to other links. For a waiting host they
include the turns skipped on purpose. "Silent" turns are normal for a device
that is not being used.

## Bring-up notes

These notes list things learned on the first boots, then assumptions that are
still untested:

- The bootloader build keeps the top 64 bytes of RAM free
  (`fw/memory-bootloader.x`). Nordic's bootloader reads 16 bytes above the
  application's initial stack pointer when it hands over, and faults if the
  stack starts at the very end of RAM.
- The USB code assumes that bus power is always present, because the dongle has
  no other supply. When a probe alone powers the dongle, the USB side never
  comes up.
- The dongle asks devices for connection intervals of 7.5 to 11.25 ms. With
  three devices and four hosts the controller may need longer intervals or
  shorter event lengths to schedule everything.
- High-resolution scrolling and other vendor features only work through HID++
  software on the host. The plain mouse report carries ordinary wheel steps.
- The dongle does not translate a device whose report map uses usage *lists*
  (rather than ranges) for array fields. `log on` and the debug log show what
  was parsed.

## License

MIT, see [LICENSE](LICENSE).
