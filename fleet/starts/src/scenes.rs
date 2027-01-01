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

/// The scene in which every flap changes at every step.
pub const FULL_BOARD_SCENE: u16 = 5;
/// The countdown to midnight.
pub const NEW_YEAR_SCENE: u16 = 6;
/// Scene ids this host draws are `0..SCENE_COUNT`.
pub const SCENE_COUNT: u16 = 7;

/// The Full board's colours, one every 128 units of phase, all light enough for dark ink.
const WAVE_STOPS: [[i32; 3]; 8] = [
    [60, 195, 190],
    [85, 178, 235],
    [140, 158, 245],
    [195, 145, 230],
    [232, 138, 182],
    [242, 148, 120],
    [228, 176, 82],
    [152, 192, 106],
];
/// Its glyphs, by band. Even and odd steps use two sets with nothing in common.
const WAVE_GLYPHS: [&[u8; 8]; 2] = [b"-=+*#*+=", b"~:x%@%x:"];

/// A sine in integers, so that the page draws the same picture: 1024 units to a turn and to the
/// amplitude.
fn wave(phase: i32) -> i32 {
    let p = phase & 1023;
    let half = p & 511;
    let v = (half * (512 - half)) >> 6;
    if p < 512 {
        v
    } else {
        -v
    }
}

/// Diagonal bands of colour travelling right and down, bent by two crossing waves and lit by a
/// third. The bands move 72 units a step and the two waves shift them by less than 45, so a
/// flap's colour never stands still.
fn render_full_board(buf: &mut [u8], step: u32) {
    // 2^32 is a multiple of a turn, so wrapping does not jump.
    let t = (step & 1023) as i32;
    for y in 0..i32::from(BOARD_ROWS) {
        for x in 0..i32::from(BOARD_COLS) {
            let phase = x * 32 + y * 16 - t * 72
                + ((wave(x * 23 - y * 41 + t * 37) * 80) >> 10)
                + ((wave(x * 9 + y * 47 - t * 53) * 50) >> 10);
            let p = phase & 1023;
            let (from, to) = (
                WAVE_STOPS[(p >> 7) as usize],
                WAVE_STOPS[(((p >> 7) + 1) & 7) as usize],
            );
            let light = 230 + ((wave(x * 29 - y * 31 - t * 29) * 26) >> 10);
            let mix = |c: usize| {
                let v = from[c] + (((to[c] - from[c]) * (p & 127)) >> 7);
                ((v * light) >> 8) as u8
            };
            let glyph = WAVE_GLYPHS[(step & 1) as usize][(p >> 7) as usize];
            set_cell(buf, x, y, mix(0), mix(1), mix(2), glyph);
        }
    }
}

/// Every flap, in the order the Full board's wave crosses the board.
pub fn wave_order() -> Vec<u16> {
    let mut order: Vec<u16> = (0..BOARD_TILES as u16).collect();
    order.sort_by_key(|t| 2 * (t % BOARD_COLS) + t / BOARD_COLS);
    order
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

const fn burst(x: f32, y: f32, phase: u32, rgb: (u8, u8, u8)) -> Burst {
    Burst { x, y, phase, rgb }
}

/// Steps from one launch of a burst to its next. It has burnt out by step 15.
const BURST_STEPS: u32 = 18;

const FIREWORKS: [Burst; 5] = [
    burst(10.0, 7.0, 0, (245, 82, 86)),
    burst(29.0, 6.0, 4, (124, 196, 255)),
    burst(20.0, 10.0, 8, (250, 215, 68)),
    burst(13.0, 13.0, 12, (64, 214, 152)),
    burst(28.0, 13.0, 15, (224, 118, 242)),
];

/// Burst `b`, `age` steps after its launch: a streak up from the ground, then the ring.
fn draw_burst(buf: &mut [u8], b: &Burst, age: u32) {
    let (cr, cg, cb) = b.rgb;
    if age < 4 {
        // Launch streak ascending from horizon toward burst apex
        let frac = (age as f32 + 1.0) / 4.0;
        let ry = (22.0 - (22.0 - b.y) * frac).round() as i32;
        set_cell(buf, b.x as i32, ry, 255, 236, 170, b'|');
        set_cell(buf, b.x as i32, ry + 1, 148, 112, 64, b'.');
    } else if age < 15 {
        let b_age = age - 4; // 0..10
        let rad = 1.2 + (b_age as f32) * 0.85;
        let droop = (b_age as f32) * (b_age as f32) * 0.045;
        let fade = (1.0 - (b_age as f32) / 11.5).max(0.22);
        let rays = if b_age < 6 { 14 } else { 12 };
        let glyph = if b_age < 3 {
            b'*'
        } else if b_age < 7 {
            b'+'
        } else {
            b'.'
        };
        for k in 0..rays {
            let ang = (k as f32 / rays as f32) * std::f32::consts::TAU + (b_age as f32) * 0.04;
            let px = (b.x + ang.cos() * rad * 1.28).round() as i32;
            let py = (b.y + ang.sin() * rad * 0.82 + droop).round() as i32;
            set_cell(
                buf,
                px,
                py,
                (f32::from(cr) * fade).round() as u8,
                (f32::from(cg) * fade).round() as u8,
                (f32::from(cb) * fade).round() as u8,
                glyph,
            );
        }
        if b_age < 2 {
            set_cell(buf, b.x as i32, b.y as i32, 255, 252, 224, b'*');
        }
    }
}

/// What the New Year scene counts down to and says, the one place to change it next year.
/// fleet/web/core/starts-scenes.ts has the same.
const NEW_YEAR: NewYear = NewYear {
    year: "2027",
    greeting: "HAPPY NEW YEAR",
};

struct NewYear {
    year: &'static str,
    greeting: &'static str,
}

/// Steps each number of the countdown stays: a second at the host's fastest, 200 ms a step.
const COUNT_STEPS: u32 = 5;
/// The step at which the countdown is over.
const MIDNIGHT: u32 = 10 * COUNT_STEPS;
/// The steps of the year and its fireworks after midnight.
const PARTY_STEPS: u32 = 110;
/// The steps after which it starts again.
pub const NEW_YEAR_STEPS: u32 = MIDNIGHT + PARTY_STEPS;
/// The steps at the loop's end in which the flaps of the 10 stay sky.
const TEN_WAITS: u32 = 5;

/// Each digit as five rows of three cells, a bit a cell.
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 1, 1, 1],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];
/// The digits' gold, by row of the digit.
const GOLD: [(u8, u8, u8); 5] = [
    (255, 240, 176),
    (253, 226, 124),
    (250, 210, 84),
    (245, 188, 60),
    (236, 164, 46),
];

const NIGHT: (u8, u8, u8) = (9, 11, 26);

/// How soon a New Year flap is flipped: 0 a number (gold, with nothing written on it), 1 the
/// greeting, 2 the sparkles, which are all a host short of starts may leave out.
pub fn new_year_rank(r: u8, glyph: u8) -> u8 {
    if glyph == b' ' && r > 200 {
        0
    } else if glyph.is_ascii_uppercase() {
        1
    } else {
        2
    }
}

/// Fired from four steps before midnight, so that the first ones open on it.
const NEW_YEAR_BURSTS: [Burst; 7] = [
    burst(7.0, 5.0, 0, (245, 82, 86)),
    burst(32.0, 5.0, 0, (124, 196, 255)),
    burst(20.0, 4.0, 5, (224, 118, 242)),
    burst(3.0, 14.0, 7, (64, 214, 152)),
    burst(12.0, 3.0, 10, (250, 150, 70)),
    burst(36.0, 14.0, 12, (245, 82, 86)),
    burst(28.0, 3.0, 14, (64, 214, 152)),
];

/// Mark `text` in digits of `scale` flaps a cell, its top left at `left` and `top`: a flap gets 1
/// plus its row of the digit. `shown` picks the digits.
fn mark_digits(
    marks: &mut [u8],
    text: &str,
    scale: usize,
    (left, top): (usize, usize),
    shown: impl Fn(u32) -> bool,
) {
    let cols = usize::from(BOARD_COLS);
    let pitch = 3 * scale + 2;
    for (i, digit) in text.bytes().enumerate() {
        let rows = DIGITS[usize::from(digit - b'0')];
        for y in 0..5 * scale {
            let row = y / scale;
            for x in 0..3 * scale {
                if shown(i as u32) && (rows[row] >> (2 - x / scale)) & 1 == 1 {
                    marks[(top + y) * cols + left + i * pitch + x] = row as u8 + 1;
                }
            }
        }
    }
}

/// Draw the marked digits, and one flap of sky around them so that nothing changes their shape.
fn draw_marks(buf: &mut [u8], marks: &[u8]) {
    let (cols, rows) = (i32::from(BOARD_COLS), i32::from(BOARD_ROWS));
    let at = |x: i32, y: i32| {
        if x < 0 || x >= cols || y < 0 || y >= rows {
            0
        } else {
            marks[(y * cols + x) as usize]
        }
    };
    for y in 0..rows {
        for x in 0..cols {
            let mark = at(x, y);
            let near = || (-1..=1).any(|dy| (-1..=1).any(|dx| at(x + dx, y + dy) > 0));
            let (r, g, b) = if mark > 0 {
                GOLD[usize::from(mark) - 1]
            } else if near() {
                NIGHT
            } else {
                continue;
            };
            set_cell(buf, x, y, r, g, b, b' ');
        }
    }
}

/// A countdown from 10 under falling glitter, then the year, its greeting and fireworks. Every
/// changed flap is a microVM, and with music on those of a beat share the host's slots
/// (`MAX_DEFAULT_SLOTS`, 128). A number replaces the last one in one step, so that it lands on one
/// beat. The 1 of 10 comes a beat ahead, at the loop's end, and its 0 stands where the 9 will. The
/// year comes in two halves. It goes a digit at a step, before that 1, and the greeting two
/// letters at a step. No star twinkles where the 10 will stand in the last second: such a flap
/// would still be in the air, waiting for its beat, when the number needs it. The year has left
/// by then for the same reason.
fn render_new_year(buf: &mut [u8], step: u32) {
    let s = step % (MIDNIGHT + PARTY_STEPS);
    let (cols, rows) = (u32::from(BOARD_COLS), u32::from(BOARD_ROWS));
    fill_board(buf, NIGHT.0, NIGHT.1, NIGHT.2, b' ');
    // Stars above the greeting.
    for i in 0..30u32 {
        let h = hash32(i * 71 + 5);
        let (x, y) = ((h % cols) as i32, ((h >> 8) % 19) as i32);
        let (r, g, b) = if (s + i) % 8 < 2 {
            (190, 200, 235)
        } else {
            (52, 60, 96)
        };
        set_cell(buf, x, y, r, g, b, b'.');
    }
    if s < MIDNIGHT {
        for i in 0..26u32 {
            let h = hash32(i * 89 + 17);
            let (x, y) = ((h % cols) as i32, (((h >> 8) + s) % rows) as i32);
            let (r, g, b) = GOLD[i as usize % GOLD.len()];
            let glyph = if i.is_multiple_of(2) { b'*' } else { b'+' };
            set_cell(buf, x, y, r, g, b, glyph);
        }
    }
    // Steps since the first launch, four before midnight.
    if let Some(fired) = (s + 4).checked_sub(MIDNIGHT) {
        for b in &NEW_YEAR_BURSTS {
            let Some(since) = fired.checked_sub(b.phase) else {
                continue;
            };
            let age = since % BURST_STEPS;
            // One that would still be burning when the countdown starts again is not fired.
            if fired - age + 15 <= PARTY_STEPS + 4 {
                draw_burst(buf, b, age);
            }
        }
    }
    if s >= NEW_YEAR_STEPS - TEN_WAITS {
        let mut ten = [0u8; BOARD_TILES];
        mark_digits(&mut ten, "10", 3, (4, 5), |_| true);
        for (cell, _) in buf.chunks_mut(4).zip(ten).filter(|(_, mark)| *mark > 0) {
            cell.copy_from_slice(&[NIGHT.0, NIGHT.1, NIGHT.2, b' ']);
        }
    }
    let mut marks = [0u8; BOARD_TILES];
    let NewYear { year, greeting } = NEW_YEAR;
    let party = s.checked_sub(MIDNIGHT);
    if let Some(party) = party {
        let leave = PARTY_STEPS - 5 - year.len() as u32;
        mark_digits(&mut marks, year, 2, (5, 8), |digit| {
            digit / 2 <= party && party < leave + digit
        });
    }
    let number = 10u32.saturating_sub(s / COUNT_STEPS);
    if number == 10 || s >= NEW_YEAR_STEPS - 2 {
        mark_digits(&mut marks, "10", 3, (4, 5), |digit| {
            digit == 0 || number == 10
        });
    } else if number > 0 {
        mark_digits(&mut marks, &number.to_string(), 3, (15, 5), |_| true);
    }
    draw_marks(buf, &marks);
    let Some(party) = party else {
        return;
    };
    let from = (usize::from(BOARD_COLS) - greeting.len()) / 2;
    for (i, letter) in greeting.bytes().enumerate() {
        let at = i as u32 / 2;
        if at + 4 <= party && party < PARTY_STEPS - 8 + at && letter != b' ' {
            set_cell(buf, (from + i) as i32, 21, 250, 236, 196, letter);
        }
    }
}

pub fn render_scene_frame(scene_id: u16, step: u32) -> Vec<u8> {
    let mut buf = vec![0u8; BOARD_TILES * 4];
    match scene_id {
        FULL_BOARD_SCENE => render_full_board(&mut buf, step),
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
            for b in &FIREWORKS {
                draw_burst(&mut buf, b, (step + b.phase) % BURST_STEPS);
            }
        }
        NEW_YEAR_SCENE => render_new_year(&mut buf, step),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(c: &[u8]) -> f64 {
        let lin = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
    }

    #[test]
    fn every_flap_of_the_full_board_changes_at_every_step() {
        for step in 0..1100 {
            let a = render_scene_frame(FULL_BOARD_SCENE, step);
            let b = render_scene_frame(FULL_BOARD_SCENE, step + 1);
            assert_eq!(diff_board_frames(&a, &b).len(), BOARD_TILES, "step {step}");
            for tile in 0..BOARD_TILES {
                let o = tile * 4;
                assert_ne!(a[o..o + 3], b[o..o + 3], "colour, step {step} tile {tile}");
                assert_ne!(a[o + 3], b[o + 3], "glyph, step {step} tile {tile}");
            }
        }
    }

    /// Under a tenth of relative luminance per step is no flash by WCAG's definition, and a face
    /// that stays above 0.1791 keeps dark ink, so the glyph never turns light and back.
    #[test]
    fn the_full_board_never_flashes_and_neighbours_differ_little() {
        for step in 0..1100 {
            let a = render_scene_frame(FULL_BOARD_SCENE, step);
            let b = render_scene_frame(FULL_BOARD_SCENE, step + 1);
            for tile in 0..BOARD_TILES {
                let o = tile * 4;
                let (was, now) = (luminance(&a[o..]), luminance(&b[o..]));
                assert!(
                    (was - now).abs() < 0.1,
                    "step {step} tile {tile}: {was} {now}"
                );
                assert!(was > 0.1791, "step {step} tile {tile}: {was}");
                let cols = usize::from(BOARD_COLS);
                for n in [
                    (tile % cols + 1 < cols).then_some(tile + 1),
                    (tile + cols < BOARD_TILES).then_some(tile + cols),
                ]
                .into_iter()
                .flatten()
                {
                    for c in 0..3 {
                        let d = a[o + c].abs_diff(a[n * 4 + c]);
                        assert!(d <= 70, "step {step} tiles {tile} and {n}: {d}");
                    }
                }
            }
        }
    }

    fn digest(scene: u16, steps: impl Iterator<Item = u32>) -> u32 {
        let mut h = 0x811c_9dc5u32;
        for step in steps {
            for byte in render_scene_frame(scene, step) {
                h = (h ^ u32::from(byte)).wrapping_mul(0x0100_0193);
            }
        }
        h
    }

    /// The same number is in fleet/web/core/test/starts-full.test.ts, over the same frames.
    #[test]
    fn the_full_board_is_the_pages_full_board() {
        let steps = (0..200).chain([1023, 1024, u32::MAX]);
        assert_eq!(digest(FULL_BOARD_SCENE, steps), FULL_BOARD_DIGEST);
    }

    /// Every frame of both loops, and New Year at the last step there is. The same numbers are in
    /// fleet/web/core/test/starts-new-year.test.ts, over the same frames.
    #[test]
    fn fireworks_and_new_year_are_the_pages() {
        assert_eq!(digest(3, 0..BURST_STEPS), 3_095_683_116);
        let steps = (0..=MIDNIGHT + PARTY_STEPS).chain([u32::MAX]);
        assert_eq!(digest(NEW_YEAR_SCENE, steps), 1_918_077_754);
    }

    const FULL_BOARD_DIGEST: u32 = 2_479_421_670;

    #[test]
    fn the_wave_order_is_every_flap_once_along_the_wave() {
        let order = wave_order();
        let mut seen = order.clone();
        seen.sort_unstable();
        assert_eq!(seen, (0..BOARD_TILES as u16).collect::<Vec<_>>());
        let along = |t: u16| 2 * (t % BOARD_COLS) + t / BOARD_COLS;
        assert!(order.windows(2).all(|w| along(w[0]) <= along(w[1])));
    }
}
