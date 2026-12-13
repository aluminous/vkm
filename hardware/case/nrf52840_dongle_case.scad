// =====================================================================
//  vkm - screwless snap-fit case for the nRF52840 Dongle (PCA10059)
// ---------------------------------------------------------------------
//  Shape: flat top and bottom, flat front (USB) and back ends, and
//  curved long sides that bulge out for a comfortable grip.
//
//  Two printed parts:
//    * TRAY - the board drops in and rests on a ledge
//    * LID  - pushes straight down. Four hidden cantilever tabs on the
//             lid (inside the side walls) click into grooves in the
//             tray. Pads under the lid clamp the board onto the ledge.
//             The catches are angled, so a fingernail in the pry notch
//             at the back opens the case again.
//  Features:
//    * flexure button in the lid over SW1 (switch host / hold to pair)
//    * light holes over LD1 (USB host) and LD2 (Bluetooth hosts)
//    * pin-hole for RESET (SW2), used to enter the USB bootloader
//    * USB-A tongue fully exposed; the case front is flush with the PCB
//      shoulders so insertion depth is preserved
//
//  Coordinates (mm): x = 0 at the PCB shoulder (where the USB tongue
//  meets the board body), +x toward the antenna; y = 0 on the board
//  centre line; z = 0 at the bottom of the case.
//
//  Print: TRAY floor-down, LID roof-down, 0.2 mm layers, no supports.
//  PETG flexes more forgivingly than PLA for the snaps and the button.
//  Set `part` to "assembly", "exploded", "section", "tray", "lid" or
//  "print" (both parts laid out for printing).
// =====================================================================

part = "assembly";

/* ---------------- BOARD ---------------- */
pcb_l       = 33.0;    // board body length, shoulder -> antenna end
pcb_w       = 15.5;    // board body width
pcb_t       = 1.6;     // PCB thickness
tongue_w    = 12.0;    // USB-A tongue width
tongue_l    = 12.0;    // USB-A tongue length (preview only)
bot_clear   = 0.8;     // space under the PCB for bottom-side pads
top_clear   = 3.2;     // space above the PCB for parts

sw1_pos     = [17.0, 0.0];   // user button SW1 centre
sw1_h       = 1.6;           // SW1 actuator height above PCB top
led_pos     = [[22.0, -3.5], // LD1 (green)
               [22.0,  3.5]];// LD2 (RGB)
reset_side  = true;          // true: SW2 is pressed from the -y edge
reset_x     = 25.0;
reset_y     = 0;             // used when reset_side = false
reset_z     = 0.8;           // SW2 actuator height above PCB top

/* ---------------- CASE ---------------- */
clr         = 0.25;    // board-to-case clearance per side
half_w      = 11.25;    // half-width of the case at its widest
side_bulge  = 1.4;     // how much narrower the flat faces are than the middle
end_wall    = 1.6;     // back wall
floor_t     = 1.2;
roof_t      = 1.4;
ledge       = 0.9;     // ledge the PCB rests on
stop_t      = 0.8;     // shoulder stops in front of the PCB (x < 0)
notch_w     = 12.6;    // opening around the USB tongue (port mouth ~12.5)

// hidden snaps (cantilevers hinged at one end, flexing inward)
lip_gap     = 0.45;    // room between PCB edge and lip for it to flex
lip_t       = 0.9;     // lip thickness
lip_fit     = 0.15;    // gap between lip and tray
tab_len     = 10.0;
tab_root    = 1.5;     // un-slit length that joins the tab to the lid
slit        = 0.5;
bump        = 0.35;    // engagement depth
tabs        = [[2.0, +1], [pcb_l + clr - 2.0, -1]];  // [hinge x, direction]

// SW1 flexure
flex_w      = 5.0;
flex_l      = 8.0;
flex_t      = 0.8;
nub_d       = 2.6;
nub_gap     = 0.2;

led_d       = 2.2;
reset_d     = 1.8;
pad_sz      = [2.0, 1.6];

$fn = 48;
eps = 0.01;

/* ---------------- derived ---------------- */
W     = pcb_w + 2*clr;               // PCB pocket width
L     = pcb_l + clr;                 // PCB pocket length (front open)
zb    = floor_t + bot_clear;         // PCB bottom
zt    = zb + pcb_t;                  // PCB top = parting plane
H     = zt + top_clear + roof_t;     // case height
x0    = -stop_t;                     // front face
xe    = L + end_wall;                // back face
ya    = W/2 + lip_gap;               // inner face of the snap lips
lip_z = floor_t + 0.4;               // bottom of the lips
// snap catch, z range
c_lo  = lip_z + 0.2;
c_hi  = zt - slit - 0.1;

pads  = [[1.2,  W/2-pad_sz[1]/2], [1.2, -(W/2-pad_sz[1]/2)],
         [pcb_l-1.2,  W/2-pad_sz[1]/2], [pcb_l-1.2, -(W/2-pad_sz[1]/2)]];

function free_x(t) = t[0] + t[1]*tab_len;
function side_y(z) = half_w - side_bulge * pow(2*z/H - 1, 2);

module box(p0, p1) translate(p0) cube(p1 - p0);

// cross-section in the y-z plane, extruded along x
module outer_shape() {
    n = 24;
    pts = concat([for (i = [0:n]) let(z = H*i/n) [ side_y(z), z]],
                 [for (i = [n:-1:0]) let(z = H*i/n) [-side_y(z), z]]);
    translate([x0, 0, 0]) rotate([90, 0, 90])
        linear_extrude(xe - x0) polygon(pts);
}

module notch() box([x0-1, -notch_w/2, -1], [0+eps, notch_w/2, H+1]);

/* =================== TRAY =================== */
module tray() {
    difference() {
        intersection() {
            outer_shape();
            box([x0-1, -half_w-1, -1], [xe+1, half_w+1, zt]);
        }
        box([0, -W/2, zb], [L, W/2, zt + 1]);                       // PCB pocket
        box([0, -(W/2-ledge), floor_t], [L-ledge, W/2-ledge, zt]);  // under PCB
        box([x0-1, -(W/2-ledge), floor_t], [0+eps, W/2-ledge, zt]);
        notch();

        for (t = tabs, s = [-1, 1]) {
            xa = min(t[0], free_x(t)) - (t[1] > 0 ? tab_root : 0) - 0.4;
            xb = max(t[0], free_x(t)) + (t[1] < 0 ? tab_root : 0) + 0.4;
            // pocket for the lip (and the room it flexes into)
            translate([xa, s > 0 ? W/2 - eps : -(ya + lip_t + lip_fit), lip_z - 0.2])
                cube([xb - xa, ya + lip_t + lip_fit - W/2 + eps, zt]);
            // groove the bump clicks into
            fx = free_x(t) - t[1]*2.2;
            translate([fx - 1.8, s > 0 ? ya + lip_t - eps : -(ya + lip_t + lip_fit + bump + 0.1), c_lo])
                cube([3.6, lip_fit + bump + 0.1 + eps, c_hi - c_lo]);
        }

        // pry notch at the back, on the parting line
        translate([xe - 1.2, -3, zt - 0.6]) cube([2, 6, 1]);
    }
}

/* =================== LID =================== */
module lid() {
    // SW1 nub hanging from the underside of the thinned flexure
    translate([sw1_pos[0], sw1_pos[1], zt + sw1_h + nub_gap])
        cylinder(d = nub_d, h = H - flex_t - (zt + sw1_h + nub_gap) + eps);

    difference() {
        union() {
            difference() {
                intersection() {
                    outer_shape();
                    box([x0-1, -half_w-1, zt], [xe+1, half_w+1, H+1]);
                }
                box([x0-1, -W/2, zt-eps], [L, W/2, zt + top_clear]);   // parts space
            }
            for (p = pads)
                translate([p[0]-pad_sz[0]/2, p[1]-pad_sz[1]/2, zt])
                    cube([pad_sz[0], pad_sz[1], top_clear + eps]);
            // snap lips with their bumps
            for (t = tabs, s = [-1, 1]) {
                xa = min(t[0], free_x(t)) - (t[1] > 0 ? tab_root : 0);
                xb = max(t[0], free_x(t)) + (t[1] < 0 ? tab_root : 0);
                translate([xa, s > 0 ? ya : -(ya + lip_t), lip_z])
                    cube([xb - xa, lip_t, zt - lip_z + eps]);
                fx = free_x(t) - t[1]*2.2;
                translate([fx, s*(ya + lip_t), 0]) snap_bump(s);
            }
        }

        notch();

        // free the tabs: slit along their top and across their free end
        for (t = tabs, s = [-1, 1]) {
            xa = min(t[0], free_x(t));
            xb = max(t[0], free_x(t));
            yy = s > 0 ? ya - 0.5 : -(ya + lip_t + 0.5);
            translate([xa, yy, zt - slit]) cube([xb - xa, lip_t + 1, slit + eps]);
            translate([t[1] > 0 ? xb : xa - slit, yy, lip_z - 1])
                cube([slit, lip_t + 1, zt - lip_z + 1]);
        }

        // SW1 flexure: U-slot, hinge toward the USB end (clear of the LEDs)
        translate([sw1_pos[0] - flex_l/4, sw1_pos[1], 0]) mirror([1, 0, 0]) {
            difference() {
                box([-flex_l/2 - slit, -flex_w/2 - slit, H - roof_t - 1],
                    [ flex_l/2,        flex_w/2 + slit, H + 1]);
                box([-flex_l/2, -flex_w/2, H - roof_t - 2],
                    [ flex_l/2 + 1, flex_w/2, H + 2]);
            }
            box([-flex_l/2, -flex_w/2, H - roof_t - 1], [flex_l/2, flex_w/2, H - flex_t]);
            translate([-flex_l/4, 0, H + 2.2]) sphere(r = 2.5);   // finger dimple
        }

        for (p = led_pos)
            translate([p[0], p[1], H - roof_t - 1]) cylinder(d = led_d, h = roof_t + 2);

        if (reset_side)
            translate([reset_x, -half_w - 1, zt + reset_z]) rotate([-90, 0, 0])
                cylinder(d = reset_d, h = half_w - W/2 + 1 + eps);
        else
            translate([reset_x, reset_y, H - roof_t - 1]) cylinder(d = reset_d, h = roof_t + 2);
    }
}

// bump on the outside of a lip: ramp below for push-on, catch above
// angled at ~35 degrees so the lid can be pried off again
module snap_bump(s) {
    mirror([0, s > 0 ? 0 : 1, 0])
        translate([-1.5, 0, 0]) rotate([90, 0, 90]) linear_extrude(3.0)
            polygon([[-eps, lip_z + 0.05],
                     [bump, c_lo + 0.5],
                     [bump, c_hi - 0.55],
                     [-eps, c_hi - 0.05]]);
}

/* =================== DONGLE (preview only) =================== */
module dongle() {
    color("DarkGreen") {
        box([0, -pcb_w/2, zb], [pcb_l, pcb_w/2, zt]);
        box([-tongue_l, -tongue_w/2, zb], [0, tongue_w/2, zt]);
    }
    color("Gold") for (i = [0:3])
        translate([-tongue_l + 1, -4.5 + i*2.5 - 0.5 + (i > 1 ? 0.5 : 0), zt])
            cube([i == 0 || i == 3 ? 7.5 : 6.5, 1.0, 0.05]);
    color("Black") translate([7, 0, zt + 0.45]) cube([7, 7, 0.9], center = true);
    color("WhiteSmoke") translate([sw1_pos[0], sw1_pos[1], zt + sw1_h/2])
        cube([3.5, 5, sw1_h], center = true);
    color("White") for (p = led_pos) translate([p[0], p[1], zt + 0.35]) cube([1.6, 0.8, 0.7], center = true);
    color("Silver") if (reset_side) translate([reset_x, -pcb_w/2 + 1, zt + reset_z]) cube([3, 2, 1.6], center = true);
}

/* =================== OUTPUT =================== */
if (part == "tray")  tray();
if (part == "lid")   translate([0, 0, H]) rotate([180, 0, 0]) lid();
if (part == "print") {
    tray();
    translate([0, 2*half_w + 4, H]) rotate([180, 0, 0]) lid();
}
if (part == "assembly") {
    color("SteelBlue") tray();
    dongle();
    color("LightSkyBlue") lid();
}
if (part == "exploded") {
    color("SteelBlue") tray();
    translate([0, 0, 10]) dongle();
    translate([0, 0, 22]) color("LightSkyBlue") lid();
}
if (part == "section") {   // cut through a snap, seen from the front
    intersection() {
        union() { color("SteelBlue") tray(); color("LightSkyBlue") lid(); dongle(); }
        box([free_x(tabs[0]) - 2.2, -50, -50], [50, 50, 50]);
    }
}
