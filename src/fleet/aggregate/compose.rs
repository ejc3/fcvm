//! Pictures and placing tiles into a region. Pictures are planar YUV 4:4:4 (Y, then U, then
//! V, one byte per sample, BT.709 limited range), so a tile can land on any pixel without
//! chroma siting trouble; the encoder subsamples the composed region once.

use super::frame::Header;
use fleet_core::tiling::Rect;

#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Limited-range black.
pub const BLACK: [u8; 3] = [16, 128, 128];

impl Picture {
    pub fn size(width: u32, height: u32) -> usize {
        width as usize * height as usize * 3
    }

    pub fn filled(width: u32, height: u32, yuv: [u8; 3]) -> Picture {
        let plane = width as usize * height as usize;
        let mut data = Vec::with_capacity(plane * 3);
        for v in yuv {
            data.extend(std::iter::repeat_n(v, plane));
        }
        Picture {
            width,
            height,
            data,
        }
    }

    pub fn get(&self, x: u32, y: u32) -> [u8; 3] {
        let plane = self.width as usize * self.height as usize;
        let i = y as usize * self.width as usize + x as usize;
        [self.data[i], self.data[plane + i], self.data[2 * plane + i]]
    }

    pub fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, yuv: [u8; 3]) {
        let plane = self.width as usize * self.height as usize;
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for (p, v) in yuv.iter().enumerate() {
            for row in y.min(self.height)..y1 {
                let s = p * plane + row as usize * self.width as usize;
                self.data[s + x as usize..s + x1 as usize].fill(*v);
            }
        }
    }
}

/// Where a region sits in the whole image's pixel grid, and its encoded size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub full_width: u32,
    pub full_height: u32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

fn even_up(v: u32, limit: u32) -> u32 {
    if v.is_multiple_of(2) {
        v
    } else if v < limit {
        v + 1
    } else {
        v - 1
    }
}

/// The region's pixels in an image `image_height` tall, with even sizes (the encoder's
/// 4:2:0 output needs them).
pub fn geometry(region: Rect, image_aspect: f64, image_height: u32) -> Geometry {
    let full_height = image_height;
    let full_width = (image_height as f64 * image_aspect).round() as u32;
    let x = (region.x * full_width as f64).round() as u32;
    let y = (region.y * full_height as f64).round() as u32;
    let x1 = ((region.x + region.w) * full_width as f64).round() as u32;
    let y1 = ((region.y + region.h) * full_height as f64).round() as u32;
    Geometry {
        full_width,
        full_height,
        x,
        y,
        width: even_up(x1.saturating_sub(x), full_width - x),
        height: even_up(y1.saturating_sub(y), full_height - y),
    }
}

/// The height to ask a renderer for, so its whole-image grid is (to within rounding) the
/// region's: the renderer computes `full_h = round(h / rect.h)`.
pub fn tile_height(tile: Rect, full_height: u32) -> u32 {
    let h = (full_height as f64 * tile.h).round() as u32;
    (h & !1).max(16)
}

/// Draw a decoded tile's inner rectangle (the picture without its crop margins) at its place
/// in the region. A tile whose whole-image grid is the region's is copied pixel for pixel. Any
/// other grid is resampled onto the region's, so a tile covers its share of the image at
/// whatever size it was streamed.
pub fn blit(canvas: &mut Picture, g: &Geometry, h: &Header, pic: &Picture) {
    if pic.width != h.width || pic.height != h.height {
        return;
    }
    if h.width <= h.crop.left + h.crop.right || h.height <= h.crop.top + h.crop.bottom {
        return;
    }
    let same = |from: u32, to: u32| from == 0 || from == to;
    if same(h.full_width, g.full_width) && same(h.full_height, g.full_height) {
        copy(canvas, g, h, pic);
    } else {
        resample(canvas, g, h, pic);
    }
}

/// [`blit`] on one grid: whole rows of the inner rectangle, clipped to the canvas.
fn copy(canvas: &mut Picture, g: &Geometry, h: &Header, pic: &Picture) {
    let (sx, sy) = (h.crop.left as i64, h.crop.top as i64);
    let sw = (h.width - h.crop.left - h.crop.right) as i64;
    let sh = (h.height - h.crop.top - h.crop.bottom) as i64;
    let dx = h.x0 as i64 - g.x as i64;
    let dy = h.y0 as i64 - g.y as i64;
    let x0 = dx.max(0);
    let y0 = dy.max(0);
    let x1 = (dx + sw).min(canvas.width as i64);
    let y1 = (dy + sh).min(canvas.height as i64);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let cplane = canvas.width as usize * canvas.height as usize;
    let pplane = pic.width as usize * pic.height as usize;
    let n = (x1 - x0) as usize;
    for p in 0..3 {
        for row in y0..y1 {
            let src_row = (sy + row - dy) as usize;
            let src_col = (sx + x0 - dx) as usize;
            let s = p * pplane + src_row * pic.width as usize + src_col;
            let d = p * cplane + row as usize * canvas.width as usize + x0 as usize;
            canvas.data[d..d + n].copy_from_slice(&pic.data[s..s + n]);
        }
    }
}

/// One axis of [`resample`]: the first canvas pixel drawn, and for it and each one after it
/// the two picture pixels it lies between and the second one's weight, of 256.
struct Axis {
    start: usize,
    taps: Vec<(usize, usize, u32)>,
}

/// A tile's span on one axis: `len` picture pixels, of which the inner ones start `before` in
/// and end `after` short of the end, at `at` in a whole image `from` pixels long.
struct Span {
    len: u32,
    before: u32,
    after: u32,
    at: u32,
    from: u32,
}

impl Axis {
    /// `s` on a canvas of `limit` pixels that starts at `origin` in a whole image `to` long.
    fn new(s: Span, to: u32, origin: u32, limit: u32) -> Axis {
        let (from, to64) = (s.from.max(1) as u64, to as u64);
        // Each tile's edges are rounded in its own grid, so two neighbours' edges can be a
        // pixel apart in this one. A side with a margin therefore takes one pixel of it (the
        // neighbour's own picture there), and starts round down and ends round up.
        let lo = s.at.saturating_sub(s.before.min(1)) as u64;
        let hi = (s.at + s.len - s.before - s.after + s.after.min(1)) as u64;
        let start = (lo * to64 / from).saturating_sub(origin as u64);
        let end = (hi * to64)
            .div_ceil(from)
            .saturating_sub(origin as u64)
            .min(limit as u64);
        let last = (s.len - 1) as f64;
        let taps = (start..end)
            .map(|d| {
                let whole = ((d + origin as u64) as f64 + 0.5) * from as f64 / to as f64 - 0.5;
                let at = (whole - s.at as f64 + s.before as f64).clamp(0.0, last);
                let i = at.floor();
                (
                    i as usize,
                    (i as usize + 1).min(last as usize),
                    ((at - i) * 256.0).round() as u32,
                )
            })
            .collect();
        Axis {
            start: start as usize,
            taps,
        }
    }
}

/// [`blit`] between grids: bilinear, at pixel centres.
fn resample(canvas: &mut Picture, g: &Geometry, h: &Header, pic: &Picture) {
    let xs = Axis::new(
        Span {
            len: h.width,
            before: h.crop.left,
            after: h.crop.right,
            at: h.x0,
            from: h.full_width,
        },
        g.full_width,
        g.x,
        canvas.width,
    );
    let ys = Axis::new(
        Span {
            len: h.height,
            before: h.crop.top,
            after: h.crop.bottom,
            at: h.y0,
            from: h.full_height,
        },
        g.full_height,
        g.y,
        canvas.height,
    );
    // A tile beside the canvas has no pixel in it, and its start lies past the canvas's end.
    if xs.taps.is_empty() || ys.taps.is_empty() {
        return;
    }
    let (cw, pw) = (canvas.width as usize, pic.width as usize);
    let cplane = cw * canvas.height as usize;
    let pplane = pw * pic.height as usize;
    // The two picture rows of one canvas row, mixed (256 times their value).
    let mut row = vec![0u32; pw];
    for p in 0..3 {
        let src = &pic.data[p * pplane..(p + 1) * pplane];
        for (y, &(a, b, w)) in ys.taps.iter().enumerate() {
            let (ra, rb) = (&src[a * pw..(a + 1) * pw], &src[b * pw..(b + 1) * pw]);
            for ((m, &va), &vb) in row.iter_mut().zip(ra).zip(rb) {
                *m = va as u32 * (256 - w) + vb as u32 * w;
            }
            let d = p * cplane + (ys.start + y) * cw + xs.start;
            for (out, &(a, b, w)) in canvas.data[d..d + xs.taps.len()].iter_mut().zip(&xs.taps) {
                *out = ((row[a] * (256 - w) + row[b] * w + (1 << 15)) >> 16) as u8;
            }
        }
    }
}

/// The height to ask a stream for when its whole image is not `full_height` tall, or `None`
/// when it is to within rounding. A renderer reads a height under the rectangle it draws at
/// that moment, and keeps the whole image's height when it moves to another (fleet/PROTOCOL.md,
/// "Layout generations"). A stream opened for a new layout before its first frame is thus read
/// under the old rectangle and would stay at the wrong size, so the stream's own header says
/// what to ask for.
pub fn height_to_ask(h: &Header, full_height: u32) -> Option<u32> {
    if h.full_height == 0 {
        return None;
    }
    let inner = h.height.checked_sub(h.crop.top + h.crop.bottom)?;
    let want = (inner as f64 * full_height as f64 / h.full_height as f64).round() as u32;
    let want = (want & !1).max(16);
    // Heights are even and whole-image heights are rounded: a pair of lines is no difference.
    (want.abs_diff(inner) > 2).then_some(want)
}

#[cfg(test)]
mod tests {
    use super::super::frame::Crop;
    use super::*;

    fn header(x0: u32, y0: u32, w: u32, h: u32, crop: Crop) -> Header {
        Header {
            codec: "raw".into(),
            width: w,
            height: h,
            full_width: 64,
            full_height: 36,
            x0,
            y0,
            fps: 30,
            crop,
        }
    }

    #[test]
    fn geometry_is_even_and_inside_the_image() {
        let g = geometry(
            Rect {
                x: 0.0,
                y: 0.0,
                w: 0.5,
                h: 1.0,
            },
            16.0 / 9.0,
            1080,
        );
        assert_eq!(
            (g.full_width, g.full_height, g.x, g.y, g.width, g.height),
            (1920, 1080, 0, 0, 960, 1080)
        );
        for k in 0..7 {
            let r = Rect {
                x: 0.0,
                y: k as f64 / 7.0,
                w: 0.5,
                h: 1.0 / 7.0 - 1e-12,
            };
            let g = geometry(r, 16.0 / 9.0, 1080);
            assert_eq!(g.width % 2, 0);
            assert_eq!(g.height % 2, 0);
            assert!(g.y + g.height <= 1080);
        }
        assert_eq!(
            tile_height(
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 0.25,
                    h: 1.0 / 3.0
                },
                1080
            ),
            360
        );
    }

    #[test]
    fn blit_drops_the_crop_margins_and_clips_to_the_region() {
        // A tile whose inner rect is 8x6 at (8, 6) with a margin of 2 left and 1 below.
        let mut pic = Picture::filled(10, 7, [200, 100, 50]);
        pic.fill_rect(0, 0, 2, 7, [1, 1, 1]); // left margin
        pic.fill_rect(0, 6, 10, 1, [2, 2, 2]); // bottom margin
        let h = header(
            8,
            6,
            10,
            7,
            Crop {
                left: 2,
                top: 0,
                right: 0,
                bottom: 1,
            },
        );
        // Region covers whole-image (4..14, 4..10): the tile's inner rect lands at (4, 2)
        // and its right part is clipped.
        let g = Geometry {
            full_width: 64,
            full_height: 36,
            x: 4,
            y: 4,
            width: 10,
            height: 6,
        };
        let mut canvas = Picture::filled(10, 6, BLACK);
        blit(&mut canvas, &g, &h, &pic);
        assert_eq!(canvas.get(3, 2), BLACK);
        assert_eq!(canvas.get(4, 2), [200, 100, 50]);
        assert_eq!(canvas.get(9, 5), [200, 100, 50]);
        assert_eq!(canvas.get(9, 1), BLACK);
        for y in 0..6 {
            for x in 0..10 {
                let p = canvas.get(x, y);
                assert!(
                    p != [1, 1, 1] && p != [2, 2, 2],
                    "a margin pixel reached ({x},{y})"
                );
            }
        }
    }

    /// The whole image as a function of place (0..1), smooth so that any grid's sampling of it
    /// is close to any other's.
    fn scene(u: f64, v: f64) -> [u8; 3] {
        [
            (40.0 + 160.0 * u) as u8,
            (40.0 + 160.0 * v) as u8,
            (40.0 + 80.0 * (u + v)) as u8,
        ]
    }

    /// The picture a renderer sends for `rect` at height `h` (fleet/PROTOCOL.md, "Tile
    /// geometry"), with up to 16 pixels of its neighbours around it.
    fn rendered(rect: Rect, h: u32) -> (Header, Picture) {
        let full_height = (h as f64 / rect.h).round() as u32;
        let full_width = (full_height as f64 * 16.0 / 9.0).round() as u32;
        let (x0, y0) = (
            (rect.x * full_width as f64).round() as u32,
            (rect.y * full_height as f64).round() as u32,
        );
        let w = ((rect.w * full_width as f64).round() as u32 + 1) & !1;
        let crop = Crop {
            left: x0.min(16),
            top: y0.min(16),
            right: full_width.saturating_sub(x0 + w).min(16),
            bottom: full_height.saturating_sub(y0 + h).min(16),
        };
        let mut pic = Picture::filled(
            w + crop.left + crop.right,
            h + crop.top + crop.bottom,
            BLACK,
        );
        for y in 0..pic.height {
            for x in 0..pic.width {
                let u = (x0 + x - crop.left) as f64 + 0.5;
                let v = (y0 + y - crop.top) as f64 + 0.5;
                pic.fill_rect(
                    x,
                    y,
                    1,
                    1,
                    scene(u / full_width as f64, v / full_height as f64),
                );
            }
        }
        let header = Header {
            codec: "raw".into(),
            width: pic.width,
            height: pic.height,
            full_width,
            full_height,
            x0,
            y0,
            fps: 30,
            crop,
        };
        (header, pic)
    }

    /// Twelve tiles of a 3 x 4 grid, streamed at the sizes a re-tile from eleven tiles left
    /// them at: six 0.92 of their cell, five 1.10 and the last one 0.38. Every pixel is the
    /// image's pixel for that place, with none left black and none from another place.
    #[test]
    fn a_tile_of_another_size_beside_the_canvas_draws_nothing() {
        let g = Geometry {
            full_width: 1920,
            full_height: 1080,
            x: 480,
            y: 270,
            width: 960,
            height: 540,
        };
        // left of the canvas, right of it, above it, below it
        for (x, y) in [(0.0, 0.6), (0.8, 0.6), (0.4, 0.0), (0.4, 0.8)] {
            let rect = Rect {
                x,
                y,
                w: 0.2,
                h: 0.2,
            };
            let (header, pic) = rendered(rect, 200);
            let mut canvas = Picture::filled(g.width, g.height, BLACK);
            blit(&mut canvas, &g, &header, &pic);
            assert_eq!(
                canvas.data,
                Picture::filled(g.width, g.height, BLACK).data,
                "a tile at ({x},{y})"
            );
        }
    }

    #[test]
    fn tiles_streamed_at_other_sizes_cover_their_cells() {
        let g = Geometry {
            full_width: 1920,
            full_height: 1080,
            x: 0,
            y: 0,
            width: 1152,
            height: 1080,
        };
        let mut canvas = Picture::filled(g.width, g.height, BLACK);
        for i in 0..12u32 {
            let rect = Rect {
                x: (i % 3) as f64 * 0.2,
                y: (i / 3) as f64 * 0.25,
                w: 0.2,
                h: 0.25,
            };
            let h = match i {
                0..=5 => 248,
                6..=10 => 298,
                _ => 102,
            };
            let (header, pic) = rendered(rect, h);
            blit(&mut canvas, &g, &header, &pic);
        }
        for y in 0..g.height {
            for x in 0..g.width {
                let got = canvas.get(x, y);
                let want = scene((x as f64 + 0.5) / 1920.0, (y as f64 + 0.5) / 1080.0);
                assert!(
                    got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 3),
                    "({x},{y}) is {got:?}, the image there is {want:?}"
                );
            }
        }
    }

    /// Every cut of the image a fleet can have, at the heights `tile_height` asks for: rounded
    /// grids leave no line between tiles.
    #[test]
    fn no_line_is_left_between_tiles_of_rounded_grids() {
        for rows in 1..=11u32 {
            for cols in 1..=5u32 {
                let g = Geometry {
                    full_width: 640,
                    full_height: 360,
                    x: 0,
                    y: 0,
                    width: 640,
                    height: 360,
                };
                let mut canvas = Picture::filled(640, 360, [0, 0, 0]);
                for i in 0..rows * cols {
                    let rect = Rect {
                        x: (i % cols) as f64 / cols as f64,
                        y: (i / cols) as f64 / rows as f64,
                        w: 1.0 / cols as f64,
                        h: 1.0 / rows as f64,
                    };
                    let (header, pic) = rendered(rect, tile_height(rect, 360));
                    blit(&mut canvas, &g, &header, &pic);
                }
                let bare = canvas.data.iter().filter(|v| **v == 0).count();
                assert_eq!(bare, 0, "{rows} rows of {cols}: pixels no tile covers");
            }
        }
    }

    #[test]
    fn a_stream_of_another_whole_image_is_asked_for_the_regions() {
        let rect = |h: f64| Rect {
            x: 0.0,
            y: 0.0,
            w: 0.2,
            h,
        };
        let ask = |r: f64, h: u32| height_to_ask(&rendered(rect(r), h).0, 1080);
        // Asked for 270 lines while it still draws the old rectangle: 3/11, 5/22 or all of
        // the image's height.
        assert_eq!(ask(3.0 / 11.0, 270), Some(294));
        assert_eq!(ask(5.0 / 22.0, 270), Some(244));
        assert_eq!(ask(1.0, 270), Some(1080));
        // Already the region's, to within rounding.
        assert_eq!(ask(0.25, 270), None);
        for rows in 1..=24 {
            let r = rect(1.0 / rows as f64);
            assert_eq!(
                height_to_ask(&rendered(r, tile_height(r, 1080)).0, 1080),
                None,
                "{rows} rows"
            );
        }
    }
}
