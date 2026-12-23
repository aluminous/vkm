# vkm-classic

A Bluetooth Classic (BR/EDR) HID host for vkm: what it takes to use a keyboard
or mouse that does not speak Bluetooth LE. It is used by the ESP32-S31
firmware in `../fw-esp`.

The crate does no I/O and knows no chip. `Host` is given the HCI events and
ACL data that a controller sends, and hands back the HCI commands and ACL data
to send. That is why it can be tested here, on a PC.

| File | What |
| --- | --- |
| `src/host.rs` | Search (inquiry), pairing (Secure Simple Pairing and PIN), accepting paired devices that reconnect, the HID control and interrupt channels, input and output reports |
| `src/sdp.rs` | Reading a device's HID report descriptor |
| `src/hci.rs` | The HCI commands and events used, as bytes |
| `src/route.rs` | Which packets of a dual-mode controller belong to this host and which to a Bluetooth LE host on the same controller |
| `examples/sim.rs`, `sim/hid_device.py` | The host against a simulated keyboard and mouse |

L2CAP is [bt-classic](https://github.com/zompinc/bt-classic)'s, the crate
Espressif's own Bluetooth Classic example for these chips uses.

## Tests

```bash
cargo test
```

These need nothing else. They cover the byte formats, the routing rules and
what the host must refuse: devices it is not paired with, input before a link
is encrypted, a device that has lost its key.

## Against a virtual controller

`examples/sim.rs` runs the host the way the firmware does, against
[rootcanal](https://github.com/google/rootcanal), Android's virtual Bluetooth
controller. `sim/hid_device.py` is the other end: Google's
[Bumble](https://github.com/google/bumble) stack as a Classic keyboard or
mouse on the same virtual radio. Together they go through search, pairing,
reading the report descriptor, input reports, a keyboard LED report, losing
the device and getting it back. Both need Python:

```bash
python3 -m venv venv
venv/bin/pip install rootcanal==1.13.0 bumble==0.0.236
venv/bin/python -m rootcanal &          # HCI on TCP port 6402
```

A mouse that just pairs, and comes back by itself after the dongle restarted:

```bash
venv/bin/python sim/hid_device.py --mouse --reconnect 4 &
cargo run --example sim -- --restart
```

A keyboard that wants a passkey typed and has a report descriptor too long
for one SDP response:

```bash
venv/bin/python sim/hid_device.py --long --reconnect 4 --passkey-file /tmp/passkey &
cargo run --example sim -- --passkey-file /tmp/passkey
```

`sim` prints what the host reports and ends with `PASSED`, or with `FAILED`
and exit code 1 if something expected has not happened within a minute.

This checks the host's side of the protocols against two independent
implementations. It does not check a radio, the ESP32-S31's controller, real
keyboards and mice, or the two hosts together on one controller: only the
routing rules of `src/route.rs` take part, with no LE traffic to route.
