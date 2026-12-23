"""A Bluetooth Classic keyboard or mouse for trying vkm's Classic host on a PC.

Google's Bumble stack plays the device, on rootcanal's virtual radio:
discoverable, pairs, serves its report descriptor over SDP, and sends an
input report twice a second once its HID interrupt channel is open. Run it
next to `cargo run --example sim` (see ../README.md); TRANSPORT defaults to
rootcanal's HCI port, tcp-client:127.0.0.1:6402.

    python sim/hid_device.py [--mouse] [--long] [--passkey-file FILE]
                             [--reconnect SECONDS] [TRANSPORT]

--mouse              a mouse that just pairs; without it, a keyboard on
                     which the passkey the host shows has to be typed
--long               pad the report descriptor so that it takes several SDP
                     responses to read
--passkey-file FILE  where the "user" reads the passkey to type
--reconnect SECONDS  that long after the first report, drop the connection;
                     two seconds later come back, the way a device does
                     when a key is pressed

Needs bumble (pip install bumble==0.0.236).
"""

import argparse
import asyncio
import os

from bumble import hid
from bumble.core import (
    BT_BR_EDR_TRANSPORT,
    BT_HIDP_PROTOCOL_ID,
    BT_HUMAN_INTERFACE_DEVICE_SERVICE,
    BT_L2CAP_PROTOCOL_ID,
)
from bumble.device import Device
from bumble.pairing import PairingConfig, PairingDelegate
from bumble.sdp import DataElement, ServiceAttribute
from bumble.transport import open_transport

# Keyboard on report 1 (with LEDs), mouse on report 2.
DESCRIPTOR = bytes.fromhex(
    "05010906a1018501050719e029e71500250175019508810295017508810195067508"
    "150025650507190029658100050819012905950575019102950175039101c0"
    "05010902a10185020901a1000509190129031500250195037501810295017505"
    "810105010930093109381581257f750895038106c0c0"
)
# Long items of a vendor page that describe nothing.
PADDING = bytes.fromhex("0600ff") * 220


def sdp_records(descriptor):
    u16, u8 = DataElement.unsigned_integer_16, DataElement.unsigned_integer_8
    return {
        0x00010002: [
            ServiceAttribute(0x0000, DataElement.unsigned_integer_32(0x00010002)),
            ServiceAttribute(0x0001, DataElement.sequence([DataElement.uuid(BT_HUMAN_INTERFACE_DEVICE_SERVICE)])),
            ServiceAttribute(0x0004, DataElement.sequence([
                DataElement.sequence([DataElement.uuid(BT_L2CAP_PROTOCOL_ID), u16(hid.HID_CONTROL_PSM)]),
                DataElement.sequence([DataElement.uuid(BT_HIDP_PROTOCOL_ID)]),
            ])),
            ServiceAttribute(0x000D, DataElement.sequence([DataElement.sequence([
                DataElement.sequence([DataElement.uuid(BT_L2CAP_PROTOCOL_ID), u16(hid.HID_INTERRUPT_PSM)]),
                DataElement.sequence([DataElement.uuid(BT_HIDP_PROTOCOL_ID)]),
            ])])),
            ServiceAttribute(0x0100, DataElement.text_string(b"Sim HID")),
            ServiceAttribute(0x0201, u16(0x0111)),
            ServiceAttribute(0x0204, DataElement.boolean(True)),
            ServiceAttribute(0x0205, DataElement.boolean(True)),
            ServiceAttribute(0x0206, DataElement.sequence([
                DataElement.sequence([u8(0x22), DataElement.text_string(descriptor)]),
            ])),
        ]
    }


class Typist(PairingDelegate):
    """Types the passkey that the host shows."""

    def __init__(self, path):
        super().__init__(PairingDelegate.KEYBOARD_INPUT_ONLY)
        self.path = path

    async def get_number(self):
        for _ in range(100):
            if os.path.exists(self.path):
                with open(self.path) as file:
                    passkey = int(file.read().strip())
                os.remove(self.path)
                print(f"   typing passkey {passkey:06}")
                return passkey
            await asyncio.sleep(0.1)
        return None


async def main(args):
    async with await open_transport(args.transport) as (source, sink):
        name = "Sim Mouse" if args.mouse else "Sim Keyboard"
        device = Device.with_hci(name, "F0:F1:F2:F3:F4:F9", source, sink)
        device.classic_enabled = True
        device.le_enabled = False
        # Peripheral; pointing device or keyboard.
        device.class_of_device = 0x002580 if args.mouse else 0x002540
        device.sdp_service_records = sdp_records(DESCRIPTOR + (PADDING if args.long else b""))
        delegate = PairingDelegate() if args.mouse else Typist(args.passkey_file)
        device.pairing_config_factory = lambda connection: PairingConfig(
            sc=False, mitm=not args.mouse, bonding=True, delegate=delegate
        )
        keyboard = hid.Device(device)
        keyboard.on("interrupt_data", lambda pdu: print(f"   from host: {bytes(pdu).hex()}"))

        await device.power_on()
        await device.set_discoverable(True)
        await device.set_connectable(True)
        print(f"   {name} waiting to be found")

        async def reports(count):
            sent = 0
            while sent < count:
                await asyncio.sleep(0.5)
                if keyboard.l2cap_intr_channel is None:
                    continue
                if args.mouse:
                    keyboard.send_data(bytes([2, 0, 5, 0xFB, 0]))
                else:
                    # 'a' down, then up.
                    keyboard.send_data(bytes([1, 0, 0, 4 if sent % 2 == 0 else 0, 0, 0, 0, 0, 0]))
                sent += 1

        await reports(8 if args.reconnect is None else args.reconnect * 2)
        if args.reconnect is not None:
            host = keyboard.connection.peer_address
            print("   dropping the connection")
            await keyboard.connection.disconnect()
            await asyncio.sleep(2)
            for attempt in range(1, 4):
                print(f"   connecting back to {host} ({attempt})")
                try:
                    await device.connect(host, transport=BT_BR_EDR_TRANSPORT)
                    break
                except Exception as error:  # noqa: BLE001 - the host may not be listening yet
                    print(f"   no: {error!r}")
                    await asyncio.sleep(3)
            await keyboard.connect_control_channel()
            await keyboard.connect_interrupt_channel()
            await reports(8)
        await asyncio.sleep(2)
        print("   done")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mouse", action="store_true")
    parser.add_argument("--long", action="store_true")
    parser.add_argument("--passkey-file", default="passkey.txt")
    parser.add_argument("--reconnect", type=int)
    parser.add_argument("transport", nargs="?", default="tcp-client:127.0.0.1:6402")
    asyncio.run(main(parser.parse_args()))
