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
    status: &'static str,
    rgb: (u8, u8, u8),
}

const DEPARTURE_ROWS: [DepartureRow; 8] = [
    DepartureRow {
        trk: "01",
        dest: "MILANO CENTRALE",
        status: "ON TIME ",
        rgb: (46, 196, 134),
    },
    DepartureRow {
        trk: "02",
        dest: "ZURICH HB      ",
        status: "BOARDING",
        rgb: (245, 166, 35),
    },
    DepartureRow {
        trk: "03",
        dest: "PARIS GARE LYON",
        status: "37MS P50",
        rgb: (42, 168, 224),
    },
    DepartureRow {
        trk: "04",
        dest: "TOKYO SHINJUKU ",
        status: "1000 VM/S",
        rgb: (250, 215, 68),
    },
    DepartureRow {
        trk: "05",
        dest: "LONDON ST PANCR",
        status: "VERIFIED",
        rgb: (46, 196, 134),
    },
    DepartureRow {
        trk: "06",
        dest: "NEW YORK GRAND ",
        status: "EXPRESS ",
        rgb: (235, 75, 65),
    },
    DepartureRow {
        trk: "07",
        dest: "VIENNA HAUPTBHF",
        status: "PONG OK ",
        rgb: (42, 168, 224),
    },
    DepartureRow {
        trk: "08",
        dest: "SEATTLE KING ST",
        status: "NONCE OK",
        rgb: (218, 92, 196),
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
            fill_board(&mut buf, 22, 24, 28, b' ');
            for x in 0..i32::from(BOARD_COLS) {
                set_cell(&mut buf, x, 1, 34, 38, 46, b' ');
                set_cell(&mut buf, x, 2, 245, 166, 35, b' ');
            }
            write_text(
                &mut buf,
                2,
                1,
                "FCVM GRAND CENTRAL  MICROVM DEPARTURES",
                248,
                232,
                185,
            );
            write_text(
                &mut buf,
                2,
                2,
                "TRK  DESTINATION       STATUS   VM/SEC",
                20,
                22,
                26,
            );
            let scroll = ((step / 6) as usize) % DEPARTURE_ROWS.len();
            for i in 0..6 {
                let y = 5 + (i as i32) * 3;
                let row = &DEPARTURE_ROWS[(i + scroll) % DEPARTURE_ROWS.len()];
                let (cr, cg, cb) = row.rgb;
                let blink = (step as usize + i).is_multiple_of(4);
                write_text(&mut buf, 2, y, row.trk, 250, 215, 68);
                write_text(&mut buf, 7, y, row.dest, 238, 238, 232);
                write_text(
                    &mut buf,
                    25,
                    y,
                    row.status,
                    if blink { 255 } else { cr },
                    if blink { 255 } else { cg },
                    if blink { 255 } else { cb },
                );
                let rate = format!("{:>4}", 996 + ((step as usize * 7 + i * 3) % 9));
                write_text(&mut buf, 34, y, &rate, 46, 196, 134);
            }
            let ticker = "   1000 MICROVMS PER SECOND * EACH FLAP IS A REAL PING-VERIFIED FIRECRACKER VM * ZERO COMMITS/S   ";
            let doubled = format!("{ticker}{ticker}");
            let off = (step as usize) % ticker.len();
            write_text(
                &mut buf,
                0,
                23,
                &doubled[off..off + usize::from(BOARD_COLS)],
                245,
                166,
                35,
            );
        }
        1 => {
            // Christmas Tree + Twinkling Ornaments + Falling Snow
            fill_board(&mut buf, 11, 18, 34, b' ');
            for y in 22..i32::from(BOARD_ROWS) {
                let shade = if y == 22 { 225 } else { 196 };
                for x in 0..i32::from(BOARD_COLS) {
                    set_cell(&mut buf, x, y, shade, shade + 6, 245, b' ');
                }
            }
            let star = if step.is_multiple_of(2) { 255 } else { 235 };
            set_cell(&mut buf, 19, 2, star, 224, 70, b'*');
            set_cell(&mut buf, 20, 2, star, 224, 70, b'*');
            set_cell(&mut buf, 19, 1, 255, 245, 160, b'+');
            set_cell(&mut buf, 20, 1, 255, 245, 160, b'+');
            for row in 0..16i32 {
                let y = 3 + row;
                let half_w = 1 + (row * 10) / 15;
                for dx in -half_w..=half_w {
                    let x = 19 + dx;
                    let is_edge = dx.abs() == half_w;
                    let g = if is_edge {
                        148
                    } else {
                        (112 + ((row * 3 + dx.abs() * 7) % 36)) as u8
                    };
                    set_cell(&mut buf, x, y, 22, g, 58, b' ');
                }
            }
            for y in 19..22 {
                set_cell(&mut buf, 18, y, 128, 76, 42, b' ');
                set_cell(&mut buf, 19, y, 148, 88, 48, b' ');
                set_cell(&mut buf, 20, y, 148, 88, 48, b' ');
                set_cell(&mut buf, 21, y, 128, 76, 42, b' ');
            }
            for x in 13..=16 {
                set_cell(&mut buf, x, 20, 224, 58, 62, b' ');
                set_cell(&mut buf, x, 21, 224, 58, 62, b' ');
            }
            set_cell(&mut buf, 14, 20, 250, 215, 68, b' ');
            set_cell(&mut buf, 14, 21, 250, 215, 68, b' ');
            for x in 23..=26 {
                set_cell(&mut buf, x, 20, 46, 150, 224, b' ');
                set_cell(&mut buf, x, 21, 46, 150, 224, b' ');
            }
            set_cell(&mut buf, 25, 20, 250, 215, 68, b' ');
            set_cell(&mut buf, 25, 21, 250, 215, 68, b' ');

            let cols = [
                (245, 62, 62),
                (255, 216, 70),
                (64, 214, 255),
                (240, 96, 214),
            ];
            for i in 0..24u32 {
                let row = 2 + ((i * 5) % 13) as i32;
                let half_w = ((row * 9) / 15).max(1);
                let dx = (hash32(i * 31 + 7) % (half_w as u32 * 2 + 1)) as i32 - half_w;
                let x = 19 + dx;
                let y = 3 + row;
                if !(step + i).is_multiple_of(3) {
                    let (r, g, b) = cols[((i + step / 2) as usize) % cols.len()];
                    set_cell(&mut buf, x, y, r, g, b, b'O');
                }
            }
            for f in 0..38u32 {
                let h = hash32(f * 97 + 13);
                let drift = ((step / 2) as i32) * ((f % 3) as i32 - 1);
                let x = (h as i32 + drift).rem_euclid(i32::from(BOARD_COLS));
                let y = (((h >> 8) + step) % 22) as i32;
                let off = ((y as usize) * (BOARD_COLS as usize) + (x as usize)) * 4;
                if buf[off + 1] < 80 {
                    set_cell(&mut buf, x, y, 226, 238, 255, b'*');
                }
            }
            write_text(&mut buf, 2, 23, "HOLIDAY VM SHOW", 235, 75, 65);
            write_text(&mut buf, 24, 23, "FCVM 1000 VM/S", 30, 128, 72);
        }
        2 => {
            // Firecracker flame & sparks
            fill_board(&mut buf, 16, 14, 18, b' ');
            let cx = 19.5f32;
            let cy = 13.0f32;
            for y in 0..i32::from(BOARD_ROWS) {
                for x in 0..i32::from(BOARD_COLS) {
                    let dx = (x as f32 - cx) * 0.72;
                    let dy = y as f32 - cy;
                    let r = dx.hypot(dy);
                    let wave = (step as f32 * 0.65 + y as f32 * 0.45 - dx.abs() * 0.4).sin() * 1.1;
                    let flame_r = 8.2 - (cy - y as f32) * 0.35 + wave;
                    if y < 21 && y > 2 && r < flame_r && dy < 7.2 {
                        let core = r / flame_r.max(1.0);
                        if core < 0.36 {
                            set_cell(&mut buf, x, y, 255, 246, 175, b' ');
                        } else if core < 0.68 {
                            set_cell(&mut buf, x, y, 255, 152, 36, b' ');
                        } else {
                            set_cell(&mut buf, x, y, 224, 56, 34, b' ');
                        }
                    }
                }
            }
            for s in 0..22u32 {
                let h = hash32(s * 53 + 19);
                let sx = 8 + (h % 24) as i32;
                let sy = (20 - ((step + (h >> 6)) % 19) as i32).rem_euclid(20);
                let bright = (step + s).is_multiple_of(2);
                set_cell(
                    &mut buf,
                    sx,
                    sy,
                    255,
                    if bright { 228 } else { 164 },
                    if bright { 120 } else { 48 },
                    b'+',
                );
            }
            write_text(&mut buf, 11, 22, "FIRECRACKER + FCVM", 255, 214, 102);
        }
        3 => {
            // Fireworks
            fill_board(&mut buf, 10, 12, 24, b' ');
            let bursts: [Burst; 5] = [
                Burst {
                    x: 10.0,
                    y: 8.0,
                    phase: 0,
                    rgb: (245, 76, 86),
                },
                Burst {
                    x: 29.0,
                    y: 7.0,
                    phase: 4,
                    rgb: (62, 198, 255),
                },
                Burst {
                    x: 20.0,
                    y: 12.0,
                    phase: 8,
                    rgb: (255, 214, 64),
                },
                Burst {
                    x: 14.0,
                    y: 16.0,
                    phase: 11,
                    rgb: (68, 224, 148),
                },
                Burst {
                    x: 28.0,
                    y: 15.0,
                    phase: 14,
                    rgb: (228, 108, 245),
                },
            ];
            for b in bursts {
                let (cr, cg, cb) = b.rgb;
                let age = (step + b.phase) % 16;
                if age < 11 {
                    let rad = 1.0 + (age as f32) * 0.9;
                    let fade = (1.0 - (age as f32) / 12.0).max(0.25);
                    for k in 0..16 {
                        let ang = (k as f32 / 16.0) * std::f32::consts::TAU + (age as f32) * 0.05;
                        let px = (b.x + ang.cos() * rad * 1.25).round() as i32;
                        let py = (b.y + ang.sin() * rad * 0.85).round() as i32;
                        set_cell(
                            &mut buf,
                            px,
                            py,
                            (f32::from(cr) * fade).round() as u8,
                            (f32::from(cg) * fade).round() as u8,
                            (f32::from(cb) * fade).round() as u8,
                            if age < 4 { b'*' } else { b'.' },
                        );
                    }
                    if age < 3 {
                        set_cell(&mut buf, b.x as i32, b.y as i32, 255, 255, 230, b'*');
                    }
                }
            }
        }
        _ => {
            fill_board(&mut buf, 24, 26, 31, b' ');
            write_text(&mut buf, 7, 11, "CLICK OR DRAG TO FLIP VMs", 110, 118, 134);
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
