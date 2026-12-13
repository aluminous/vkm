# nRF52840 Dongle case

A two-part case for the nRF52840 Dongle (PCA10059) that needs no screws. The lid snaps onto the tray.

| File | What |
| --- | --- |
| `nrf52840_dongle_case.scad` | OpenSCAD source with every dimension as a parameter |
| `tray.stl`, `lid.stl` | Ready to print: tray floor-down, lid roof-down, no supports |
| `*.png` | Renders |

- **SW1:** press the flap in the lid.
- **LD1 / LD2:** visible through the holes in the lid, near the USB end.
- **Reset:** push a straightened paperclip into the hole in the back end. Use this to enter the USB bootloader.
- **Opening:** put a fingernail in the notch at the back.

The board outline comes from Nordic's PCA10059 Schematic and PCB drawing. Component positions were measured off that drawing and the nRF52840 Dongle User Guide. Nordic doesn't publish the PCB thickness or the height of SW1. They were measured on a real dongle: the PCB is 2.0 mm (`pcb_t`) and SW1 stands 2.48 mm above it (`sw1_h` = 2.5).

To regenerate the STLs:

```bash
openscad -o tray.stl -D 'part="tray"' nrf52840_dongle_case.scad
openscad -o lid.stl  -D 'part="lid"'  nrf52840_dongle_case.scad
```
