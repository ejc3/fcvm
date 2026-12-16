//! Deterministic 40x25 Solari split-flap scene generator and sparse frame delta calculator
//! for the Rust live coordinator (`fcvm fleet starts-demo`), matching `fleet/web/core/starts-scenes.ts`.

use crate::stream::{BOARD_COLS, BOARD_ROWS, BOARD_TILES};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileDelta {
    pub tile: u16,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub glyph: u8,
}

pub const REMEMBER_COLS: usize = 6;
pub const REMEMBER_ROWS: usize = 6;
pub const REMEMBER_COUNT: usize = REMEMBER_COLS * REMEMBER_ROWS;

pub fn remember_tile_index(idx: usize) -> u16 {
    let row = idx / REMEMBER_COLS;
    let col = idx % REMEMBER_COLS;
    let bx = 14 + col * 2;
    let by = 6 + row * 2;
    (by * (BOARD_COLS as usize) + bx) as u16
}

fn set_cell(buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, glyph: u8) {
    if x < 0 || x >= i32::from(BOARD_COLS) || y < 0 || y >= i32::from(BOARD_ROWS) {
        return;
    }
    let off = ((y as usize) * (BOARD_COLS as usize) + (x as usize)) * 4;
    buf[off] = r;
    buf[off + 1] = g;
    buf[off + 2] = b;
    buf[off + 3] = glyph;
}

fn write_text(buf: &mut [u8], x: i32, y: i32, text: &str, r: u8, g: u8, b: u8) {
    for (i, ch) in text.bytes().enumerate() {
        let gch = if (32..=126).contains(&ch) { ch } else { b' ' };
        set_cell(buf, x + i as i32, y, r, g, b, gch);
    }
}

fn fill_board(buf: &mut [u8], r: u8, g: u8, b: u8, glyph: u8) {
    for i in 0..BOARD_TILES {
        let off = i * 4;
        buf[off] = r;
        buf[off + 1] = g;
        buf[off + 2] = b;
        buf[off + 3] = glyph;
    }
}

fn hash32(n: u32) -> u32 {
    let mut x = n ^ 0x9e37_79b9;
    x = (x ^ (x >> 16)).wrapping_mul(0x85eb_ca6b);
    x = (x ^ (x >> 13)).wrapping_mul(0xc2b2_ae35);
    x ^ (x >> 16)
}

struct DepartureRow {
    trk: &'static str,
    dest: &'static str,
    dep: &'static str,
    status: &'static str,
    rgb: (u8, u8, u8),
}

const DEPARTURE_ROWS: [DepartureRow; 8] = [
    DepartureRow {
        trk: "01",
        dest: "MILANO CENTRALE   ",
        dep: "08:15",
        status: "ON TIME ",
        rgb: (46, 196, 134),
    },
    DepartureRow {
        trk: "02",
        dest: "ZURICH HB         ",
        dep: "08:22",
        status: "BOARDING",
        rgb: (245, 166, 35),
    },
    DepartureRow {
        trk: "03",
        dest: "PARIS GARE DE LYON",
        dep: "08:30",
        status: "VERIFIED",
        rgb: (124, 196, 255),
    },
    DepartureRow {
        trk: "04",
        dest: "TOKYO SHINJUKU    ",
        dep: "08:45",
        status: "EXPRESS ",
        rgb: (250, 215, 68),
    },
    DepartureRow {
        trk: "05",
        dest: "LONDON ST PANCRAS ",
        dep: "09:00",
        status: "ON TIME ",
        rgb: (46, 196, 134),
    },
    DepartureRow {
        trk: "06",
        dest: "NEW YORK GRAND CTL",
        dep: "09:12",
        status: "BOARDING",
        rgb: (245, 166, 35),
    },
    DepartureRow {
        trk: "07",
        dest: "VIENNA HBF        ",
        dep: "09:25",
        status: "PONG OK ",
        rgb: (124, 196, 255),
    },
    DepartureRow {
        trk: "08",
        dest: "SEATTLE KING ST   ",
        dep: "09:40",
        status: "VERIFIED",
        rgb: (46, 196, 134),
    },
];

struct Burst {
    x: f32,
    y: f32,
    phase: u32,
    rgb: (u8, u8, u8),
}

pub fn render_scene_frame(scene_id: u16, step: u32) -> Vec<u8> {
    let mut buf = vec![0u8; BOARD_TILES * 4];
    match scene_id {
        0 => {
            // Solari Train Departures board (dark physical split-flap cards, aligned columns)
            fill_board(&mut buf, 18, 20, 25, b' ');
            for x in 0..i32::from(BOARD_COLS) {
                set_cell(&mut buf, x, 1, 28, 33, 42, b' ');
                set_cell(&mut buf, x, 2, 24, 28, 36, b' ');
                set_cell(&mut buf, x, 3, 38, 44, 56, b' ');
            }
            write_text(
                &mut buf,
                1,
                1,
                "FCVM GRAND CENTRAL    MICROVM BOARD   ",
                36,
                44,
                58,
            );
            write_text(
                &mut buf,
                1,
                2,
                "TRK DESTINATION        DEP   STATUS   ",
                245,
                166,
                35,
            );
            let scroll = ((step / 6) as usize) % DEPARTURE_ROWS.len();
            for i in 0..6 {
                let y = 5 + (i as i32) * 3;
                let row = &DEPARTURE_ROWS[(i + scroll) % DEPARTURE_ROWS.len()];
                let (cr, cg, cb) = row.rgb;
                let pulse = (step as usize + i).is_multiple_of(4) && row.status == "BOARDING";
                // Dark flap backplate across row
                for x in 1..39 {
                    set_cell(&mut buf, x, y, 26, 30, 38, b' ');
                }
                write_text(&mut buf, 1, y, row.trk, 245, 166, 35);
                write_text(&mut buf, 5, y, row.dest, 34, 39, 48);
                write_text(&mut buf, 24, y, row.dep, 42, 48, 60);
                write_text(
                    &mut buf,
                    30,
                    y,
                    row.status,
                    if pulse { 250 } else { cr },
                    if pulse { 215 } else { cg },
                    if pulse { 68 } else { cb },
                );
            }
            let ticker = "   EVERY FLAP FLIP IS ONE FIRECRACKER MICROVM * PING VERIFIED BEFORE REVEAL * TAP ANY CARD TO INSPECT   ";
            let doubled = format!("{ticker}{ticker}");
            let off = (step as usize) % ticker.len();
            write_text(
                &mut buf,
                0,
                23,
                &doubled[off..off + usize::from(BOARD_COLS)],
                34,
                42,
                56,
            );
        }
        1 => {
            // Christmas Tree: tiered evergreen + gold star + ornaments + twilight snowbank
            fill_board(&mut buf, 10, 16, 30, b' ');
            // Twilight snowbank (soft moonlit blue-white, not harsh neon)
            for y in 22..i32::from(BOARD_ROWS) {
                let (sr, sg, sb) = if y == 22 {
                    (182, 200, 224)
                } else if y == 23 {
                    (156, 176, 204)
                } else {
                    (132, 152, 182)
                };
                for x in 0..i32::from(BOARD_COLS) {
                    set_cell(&mut buf, x, y, sr, sg, sb, b' ');
                }
            }
            // Star topper
            let star = if step.is_multiple_of(2) { 255 } else { 232 };
            set_cell(&mut buf, 19, 1, star, 232, 118, b'*');
            set_cell(&mut buf, 20, 1, star, 232, 118, b'*');
            set_cell(&mut buf, 19, 2, 250, 215, 68, b'+');
            set_cell(&mut buf, 20, 2, 250, 215, 68, b'+');
            // 3-tier sculpted evergreen silhouette (rows 3..18)
            for row in 0..16i32 {
                let y = 3 + row;
                let half_w = if row < 5 {
                    1 + row
                } else if row < 10 {
                    3 + (row - 5) * 6 / 5
                } else {
                    5 + (row - 10) * 6 / 5
                };
                for dx in -half_w..=half_w {
                    let x = 19 + dx;
                    let is_edge = dx.abs() == half_w;
                    let g = if is_edge {
                        136
                    } else {
                        (94 + ((row * 5 + dx.abs() * 7) % 34)) as u8
                    };
                    set_cell(&mut buf, x, y, 18, g, 52, b' ');
                }
            }
            // Tree trunk
            for y in 19..22 {
                set_cell(&mut buf, 18, y, 116, 68, 38, b' ');
                set_cell(&mut buf, 19, y, 138, 82, 46, b' ');
                set_cell(&mut buf, 20, y, 138, 82, 46, b' ');
                set_cell(&mut buf, 21, y, 116, 68, 38, b' ');
            }
            // Gift boxes under the tree
            for x in 12..=15 {
                set_cell(&mut buf, x, 20, 218, 62, 64, b' ');
                set_cell(&mut buf, x, 21, 218, 62, 64, b' ');
            }
            set_cell(&mut buf, 13, 20, 250, 215, 68, b' ');
            set_cell(&mut buf, 13, 21, 250, 215, 68, b' ');
            for x in 24..=27 {
                set_cell(&mut buf, x, 20, 56, 138, 212, b' ');
                set_cell(&mut buf, x, 21, 56, 138, 212, b' ');
            }
            set_cell(&mut buf, 25, 20, 250, 215, 68, b' ');
            set_cell(&mut buf, 25, 21, 250, 215, 68, b' ');

            // Twinkling ornaments across all three tiers
            let cols = [
                (235, 75, 65),
                (250, 215, 68),
                (124, 196, 255),
                (232, 112, 198),
            ];
            for i in 0..22u32 {
                let row = 2 + ((i * 5) % 13) as i32;
                let half_w = if row < 5 {
                    (row).max(1)
                } else if row < 10 {
                    2 + (row - 5) * 5 / 5
                } else {
                    4 + (row - 10) * 5 / 5
                };
                let dx = (hash32(i * 31 + 7) % (half_w as u32 * 2 + 1)) as i32 - half_w;
                let x = 19 + dx;
                let y = 3 + row;
                if !(step + i).is_multiple_of(3) {
                    let (r, g, b) = cols[((i + step / 2) as usize) % cols.len()];
                    set_cell(&mut buf, x, y, r, g, b, b'O');
                }
            }
            // Falling snowflakes outside the tree silhouette
            for f in 0..34u32 {
                let h = hash32(f * 97 + 13);
                let drift = ((step / 2) as i32) * ((f % 3) as i32 - 1);
                let x = (h as i32 + drift).rem_euclid(i32::from(BOARD_COLS));
                let y = (((h >> 8) + step) % 22) as i32;
                let off = ((y as usize) * (BOARD_COLS as usize) + (x as usize)) * 4;
                if buf[off + 1] < 72 {
                    set_cell(&mut buf, x, y, 206, 224, 248, b'*');
                }
            }
            write_text(&mut buf, 10, 23, "HOLIDAY MICROVM SHOW", 24, 34, 52);
        }
        2 => {
            // Firecracker: sculpted tapering teardrop flame + rising embers
            fill_board(&mut buf, 14, 13, 18, b' ');
            let cx = 19.5f32;
            let base_y = 19.5f32;
            let tip_y = 2.0f32;
            for y in 2..21i32 {
                let t = ((base_y - y as f32) / (base_y - tip_y)).clamp(0.0, 1.0);
                let sway = (step as f32 * 0.72 + t * 4.2).sin() * (2.2 * t * t);
                let bulb = (t.powf(0.7) * std::f32::consts::PI).sin();
                let envelope = (1.0 - t).powf(0.95) * (0.28 + 1.12 * bulb);
                let half_w = 8.4 * envelope;
                for x in 0..i32::from(BOARD_COLS) {
                    let dx = (x as f32 - (cx + sway)).abs();
                    if dx <= half_w && half_w > 0.25 {
                        let norm = dx / half_w.max(0.25);
                        let heat = (1.0 - norm * norm) * (1.0 - t * 0.52);
                        if heat > 0.56 && t < 0.58 {
                            set_cell(&mut buf, x, y, 255, 244, 178, b' ');
                        } else if heat > 0.28 {
                            set_cell(&mut buf, x, y, 248, 152, 34, b' ');
                        } else {
                            set_cell(&mut buf, x, y, 214, 54, 34, b' ');
                        }
                    }
                }
            }
            // Rising sparks strictly outside the hottest flame core
            for s in 0..18u32 {
                let h = hash32(s * 53 + 19);
                let sx = 7 + (h % 26) as i32;
                let sy = (19 - ((step + (h >> 6)) % 18) as i32).rem_euclid(19);
                let off = ((sy as usize) * (BOARD_COLS as usize) + (sx as usize)) * 4;
                if buf[off] < 120 {
                    let bright = (step + s).is_multiple_of(2);
                    set_cell(
                        &mut buf,
                        sx,
                        sy,
                        255,
                        if bright { 224 } else { 158 },
                        if bright { 112 } else { 44 },
                        if bright { b'+' } else { b'.' },
                    );
                }
            }
            write_text(&mut buf, 10, 23, "FIRECRACKER MICROVMS", 36, 26, 22);
        }
        3 => {
            // Fireworks: choreographed launch trail -> burst ring -> drooping fading embers
            fill_board(&mut buf, 9, 11, 22, b' ');
            // Subtle dark horizon silhouette
            for x in 0..i32::from(BOARD_COLS) {
                let h = (hash32(x as u32 * 17 + 3) % 3) as i32;
                for y in (24 - h)..25 {
                    set_cell(&mut buf, x, y, 16, 19, 28, b' ');
                }
            }
            let bursts: [Burst; 5] = [
                Burst {
                    x: 10.0,
                    y: 7.0,
                    phase: 0,
                    rgb: (245, 82, 86),
                },
                Burst {
                    x: 29.0,
                    y: 6.0,
                    phase: 4,
                    rgb: (124, 196, 255),
                },
                Burst {
                    x: 20.0,
                    y: 10.0,
                    phase: 8,
                    rgb: (250, 215, 68),
                },
                Burst {
                    x: 13.0,
                    y: 13.0,
                    phase: 12,
                    rgb: (64, 214, 152),
                },
                Burst {
                    x: 28.0,
                    y: 13.0,
                    phase: 15,
                    rgb: (224, 118, 242),
                },
            ];
            for b in bursts {
                let (cr, cg, cb) = b.rgb;
                let age = (step + b.phase) % 18;
                if age < 4 {
                    // Launch streak ascending from horizon toward burst apex
                    let frac = (age as f32 + 1.0) / 4.0;
                    let ry = (22.0 - (22.0 - b.y) * frac).round() as i32;
                    set_cell(&mut buf, b.x as i32, ry, 255, 236, 170, b'|');
                    set_cell(&mut buf, b.x as i32, ry + 1, 148, 112, 64, b'.');
                } else if age < 15 {
                    let b_age = age - 4; // 0..10
                    let rad = 1.2 + (b_age as f32) * 0.85;
                    let droop = (b_age as f32) * (b_age as f32) * 0.045;
                    let fade = (1.0 - (b_age as f32) / 11.5).max(0.22);
                    let rays = if b_age < 6 { 14 } else { 12 };
                    for k in 0..rays {
                        let ang = (k as f32 / rays as f32) * std::f32::consts::TAU
                            + (b_age as f32) * 0.04;
                        let px = (b.x + ang.cos() * rad * 1.28).round() as i32;
                        let py = (b.y + ang.sin() * rad * 0.82 + droop).round() as i32;
                        let glyph = if b_age < 3 {
                            b'*'
                        } else if b_age < 7 {
                            b'+'
                        } else {
                            b'.'
                        };
                        set_cell(
                            &mut buf,
                            px,
                            py,
                            (f32::from(cr) * fade).round() as u8,
                            (f32::from(cg) * fade).round() as u8,
                            (f32::from(cb) * fade).round() as u8,
                            glyph,
                        );
                    }
                    if b_age < 2 {
                        set_cell(&mut buf, b.x as i32, b.y as i32, 255, 252, 224, b'*');
                    }
                }
            }
        }
        _ => {
            // Scene 4: Paint (clean charcoal board; prompt lives outside canvas)
            fill_board(&mut buf, 22, 25, 31, b' ');
        }
    }
    buf
}

pub fn diff_board_frames(prev: &[u8], next: &[u8]) -> Vec<TileDelta> {
    let mut out = Vec::new();
    for tile in 0..BOARD_TILES {
        let o = tile * 4;
        if prev[o..o + 4] != next[o..o + 4] {
            out.push(TileDelta {
                tile: tile as u16,
                r: next[o],
                g: next[o + 1],
                b: next[o + 2],
                glyph: next[o + 3],
            });
        }
    }
    out
}
