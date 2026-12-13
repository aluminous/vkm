// =====================================================================
//  vkm - screwless snap-fit case for the nRF52840 Dongle (PCA10059)
// ---------------------------------------------------------------------
//  Shape: flat top and bottom, flat front (USB) and back ends, and
//  curved long sides that bulge out for a comfortable grip.
//
//  Two printed parts:
//    * TRAY - the board drops in and rests on a ledge
//    * LID  - pushes straight down. A solid lip runs along each side,
//             inside the walls, with small bumps that click into
//             grooves in the tray. Their sloped tops pull the lid down
//             hard onto the tray rim, so it can't rattle or give when
//             the button is pressed. Four sprung beams inside the lid
//             press the board onto the ledge and take up PCB and print
//             tolerances. A fingernail in the pry notch at the back
//             opens the case again.
//  Features:
//    * flexure button in the lid over SW1 (switch host / hold to pair)
//    * light holes over LD1 (USB host) and LD2 (Bluetooth hosts)
//    * pin-hole in the back end for RESET (SW2, used to enter the USB
//      bootloader): SW2 is side-actuated and faces the antenna end, so a
//      paperclip pushed in through the back reaches it
//    * USB-A tongue fully exposed; the case front hugs the 45-degree taper
//      behind the plug and sits behind the point where the taper meets the
//      port, so insertion depth is unchanged
//
//  Board dimensions are from Nordic's PCA10059 Schematic and PCB drawing
//  (rev 1.0.0, 2018-06-15) and the nRF52840 Dongle User Guide v1.1.
//  Component positions were measured off those drawings (+-0.1 mm).
//  Nordic does not publish PCB thickness or part heights; pcb_t and
//  sw1_h were measured on a real dongle (2.0 mm and 2.48 mm).
//
//  Coordinates (mm): x = 0 where the full-width board body ends and the
//  45-degree taper toward the USB plug begins, +x toward the antenna; y = 0 on the board
//  centre line; z = 0 at the bottom of the case.
//
//  Print: TRAY floor-down, LID roof-down, 0.2 mm layers, no supports.
//  PETG flexes more forgivingly than PLA for the snaps and the button.
//  Set `part` to "assembly", "exploded", "section", "section_spring",
//  "tray", "lid" or
//  "print" (both parts laid out for printing).
// =====================================================================

part = "assembly";

/* ---------------- BOARD ---------------- */
pcb_l       = 30.03;   // full-width body, taper start -> antenna end (Nordic)
pcb_w       = 15.24;   // body width (Nordic)
pcb_t       = 2.0;     // PCB thickness (measured; Nordic does not publish it)
tongue_w    = 12.02;   // USB-A tongue width (Nordic)
tongue_l    = 14.40;   // USB-A tongue length after the taper (Nordic)
taper       = (pcb_w - tongue_w) / 2;   // 45-degree taper, 1.61 mm
bot_clear   = 0.8;     // space under the PCB for bottom-side pads
top_clear   = 3.2;     // space above the PCB for parts

// positions measured from Nordic's drawings; seen from the component
// side, +y is the edge with the 1.10 ... VDD OUT, VBUS pads and -y the
// edge with the 0.10 ... 0.13 pads
sw1_pos     = [19.43, -2.88];  // user button SW1 plunger centre
sw1_h       = 2.5;             // SW1 top above PCB (measured 2.48)
led_pos     = [[1.83,  4.07],  // LD1 (green, USB host)
               [1.83, -4.08]]; // LD2 (RGB, Bluetooth hosts)
reset_pos   = [24.93, -2.83];  // SW2 actuator tip (faces the antenna end)
reset_z     = 0.8;             // SW2 actuator centre above PCB top

/* ---------------- CASE ---------------- */
clr         = 0.25;    // board-to-case clearance per side
half_w      = 11.25;    // half-width of the case at its widest
side_bulge  = 1.4;     // how much narrower the flat faces are than the middle
end_wall    = 1.6;     // back wall
floor_t     = 1.2;
roof_t      = 1.4;
ledge       = 0.9;     // ledge the PCB rests on
stop_t      = 0.8;     // front cheeks that hug the taper (x < 0)
notch_w     = 12.6;    // opening around the USB tongue (port mouth ~12.5)

// snaps: a solid lip on each side with a few bumps
lip_gap     = 0.3;     // room between PCB edge and lip, so the lip can give
lip_t       = 1.0;     // lip thickness
lip_fit     = 0.05;    // gap between lip and tray wall (snug)
lip_end     = 1.0;     // lip starts/stops this far from the pocket ends
bump        = 0.25;    // how far the bump reaches past the tray wall
bump_len    = 4.0;
bump_x      = [5.0, (pcb_l + clr)/2, pcb_l + clr - 5.0];   // bump centres
// The top of each bump is a 45-degree slope that rests on the groove's
// top edge while the lip is still pushed outward, so the lip's spring
// pulls the lid down onto the tray rim: no play, and +-bump/2 of
// tolerance for print error.

// board hold-down springs: beams fixed at both ends, nub in the middle
spring_pre  = 0.2;     // nub reach below the PCB top (preload)
spring_span = 11.0;    // free length of each beam
spring_t    = 0.6;     // beam thickness (stiffness goes with its cube)
spring_w    = 1.4;     // beam width
spring_post = 1.2;     // posts that carry the beam ends
spring_lift = 0.4;     // gap between beam and board
slit        = 0.5;     // SW1 flexure slot width

// SW1 flexure
flex_w      = 5.0;
flex_l      = 8.0;
flex_t      = 0.8;
nub_d       = 2.6;
nub_gap     = 0.2;

led_d       = 2.2;
reset_d     = 1.8;     // fits a straightened paperclip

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
c_hi  = zt - 0.4;

sp_len = spring_span + 2*spring_post;
sp_x   = [0.4, L - 0.4 - sp_len];        // start x of the two beams per side
sp_y   = W/2 - 0.25 - spring_w/2;        // beam centre line, over the PCB edge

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

// opening at the front: follows the board's 45-degree taper (plus
// clearance) so the cheeks hold the board, then the plug passes through
module notch() {
    w0 = W/2;                 // at x = 0
    d  = w0 - notch_w/2;      // where the taper reaches the notch width
    translate([0, 0, -1]) linear_extrude(H + 2)
        polygon([[eps, w0], [-d, notch_w/2], [x0 - 1, notch_w/2],
                 [x0 - 1, -notch_w/2], [-d, -notch_w/2], [eps, -w0]]);
}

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

        for (s = [-1, 1]) {
            // slot for the lip (and the room inside it for the lip to give)
            translate([lip_end - 0.3, s > 0 ? W/2 - eps : -(ya + lip_t + lip_fit), lip_z - 0.2])
                cube([L - 2*lip_end + 0.6, ya + lip_t + lip_fit - W/2 + eps, zt]);
            // grooves the bumps click into
            for (bx = bump_x)
                translate([bx - bump_len/2 - 0.3,
                           s > 0 ? ya + lip_t - eps : -(ya + lip_t + lip_fit + bump + 0.1), lip_z - 0.2])
                    cube([bump_len + 0.6, lip_fit + bump + 0.1 + eps, c_hi - lip_z + 0.2]);
        }

        // pry notch at the back, on the parting line (beside the reset hole)
        translate([xe - 1.2, 1.5, zt - 0.6]) cube([2, 5, 1]);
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
            for (x = sp_x, s = [-1, 1]) translate([x, s*sp_y, 0]) spring();
            // solid lips with their bumps
            for (s = [-1, 1]) {
                translate([lip_end, s > 0 ? ya : -(ya + lip_t), lip_z])
                    cube([L - 2*lip_end, lip_t, zt - lip_z + eps]);
                for (bx = bump_x)
                    translate([bx, s*(ya + lip_t), 0]) snap_bump(s);
            }
        }

        notch();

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

        // reset pin-hole through the back wall, with a lead-in cone
        translate([L - 1, reset_pos[1], zt + reset_z]) rotate([0, 90, 0]) {
            cylinder(d = reset_d, h = end_wall + 2);
            translate([0, 0, end_wall + 1 - 0.8]) cylinder(d1 = reset_d, d2 = reset_d + 1.6, h = 0.8 + eps);
        }
    }
}

// hold-down spring: beam on two posts hanging from the roof, nub below.
// Prints as a short bridge with the lid roof-down.
module spring() {
    zb0 = zt + spring_lift;                 // beam underside
    translate([0, -spring_w/2, 0]) {
        for (dx = [0, sp_len - spring_post])
            translate([dx, 0, zb0]) cube([spring_post, spring_w, H - roof_t - zb0 + eps]);
        translate([0, 0, zb0]) cube([sp_len, spring_w, spring_t]);
    }
    translate([sp_len/2, 0, zt - spring_pre])
        cylinder(d = 1.2, h = spring_lift + spring_pre + eps);
}

// bump on the outside of a lip: ramp below for push-on, 45-degree
// draw-down catch above (also lets the lid be pried off again)
module snap_bump(s) {
    mirror([0, s > 0 ? 0 : 1, 0])
        translate([-bump_len/2, 0, 0]) rotate([90, 0, 90]) linear_extrude(bump_len)
            // P = full reach; the slope meets the groove's top edge
            // (z = c_hi, y = lip_fit) halfway, with the lip deflected bump/2
            let(P = lip_fit + bump, zf = c_hi - bump/2)
            polygon([[-eps, lip_z + 0.05],
                     [P, c_lo + 0.4],
                     [P, zf],
                     [-eps, zf + P]]);
}

/* =================== DONGLE (preview only) =================== */
module dongle() {
    color("DarkGreen") {
        box([0, -pcb_w/2, zb], [pcb_l, pcb_w/2, zt]);
        translate([0, 0, zb]) linear_extrude(pcb_t)
            polygon([[0, pcb_w/2], [-taper, tongue_w/2], [-taper - tongue_l, tongue_w/2],
                     [-taper - tongue_l, -tongue_w/2], [-taper, -tongue_w/2], [0, -pcb_w/2]]);
    }
    color("Gold") for (i = [0:3])
        translate([-taper - tongue_l + 1, -4.5 + i*2.5 - 0.5 + (i > 1 ? 0.5 : 0), zt])
            cube([i == 0 || i == 3 ? 7.5 : 6.5, 1.0, 0.05]);
    color("Black") translate([12.9, 0, zt + 0.45]) cube([7, 7, 0.9], center = true);   // U1
    color("Silver") translate([sw1_pos[0], sw1_pos[1], zt + (sw1_h - 0.5)/2])
        cube([3.1, 4.2, sw1_h - 0.5], center = true);
    color("WhiteSmoke") translate([sw1_pos[0], sw1_pos[1], zt]) scale([2.2/3, 1, 1])
        cylinder(d = 3, h = sw1_h);
    color("White") for (p = led_pos) translate([p[0], p[1], zt + 0.35]) cube([0.9, 2.0, 0.7], center = true);
    color("Silver") translate([reset_pos[0] - 0.6 - 2.7/2, reset_pos[1], zt + reset_z])
        cube([2.7, 3.4, 1.6], center = true);
    color("Black") translate([reset_pos[0] - 0.5, reset_pos[1], zt + reset_z])
        cube([1.0, 1.7, 0.9], center = true);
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
        box([bump_x[0], -50, -50], [50, 50, 50]);
    }
}
if (part == "section_spring") {   // cut through a hold-down spring nub
    intersection() {
        union() { color("SteelBlue") tray(); color("LightSkyBlue") lid(); dongle(); }
        box([sp_x[0] + sp_len/2, -50, -50], [50, 50, 50]);
    }
}
