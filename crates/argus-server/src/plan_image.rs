//! Pictures for the agent that reads floor plans: the uploaded image at a
//! size models see without shrinking it, a grid to read positions off,
//! close-ups, and the traced plan drawn over the image to check it.

use argus_plan::OpeningKind;
use argus_plan::trace::{Built, Ink};
use image::{Rgb, RgbImage, imageops::FilterType};

/// Models shrink larger pictures themselves, and then the positions they
/// read are in a size we don't know.
const MAX_EDGE: f64 = 1500.0;
const MAX_AREA: f64 = 1_150_000.0;
/// Darker than this (0 to 255) is ink; hatching and tints are lighter.
const DARK: u8 = 110;

type Px = [f64; 2];

pub struct PlanImage {
    /// The image at the size the model sees.
    img: RgbImage,
    /// The uploaded image, for close-ups.
    full: RgbImage,
    /// Uploaded pixels per seen pixel.
    pub factor: f64,
}

/// Which uploaded pixels are part of something as thick as a wall.
pub struct Thick {
    mask: Vec<bool>,
    w: usize,
    h: usize,
    factor: f64,
    /// Millimetres per uploaded pixel.
    k: f64,
}

impl Thick {
    /// The stretches of a line (seen pixels) solid wall runs along, as
    /// distances from `a`.
    pub fn solid(&self, a: Px, b: Px) -> Vec<(f64, f64)> {
        let f = self.factor;
        let len = (b[0] - a[0]).hypot(b[1] - a[1]);
        if len < 1e-6 {
            return Vec::new();
        }
        let (ux, uy) = ((b[0] - a[0]) / len, (b[1] - a[1]) / len);
        // The faces of a cavity wall are up to this far off its middle.
        let reach = (140.0 / self.k).round() as i32;
        let at = |x: f64, y: f64| {
            let (x, y) = (x.round(), y.round());
            x >= 0.0
                && y >= 0.0
                && (x as usize) < self.w
                && (y as usize) < self.h
                && self.mask[y as usize * self.w + x as usize]
        };
        let n = (len * f).ceil() as usize;
        let mut runs: Vec<(f64, f64)> = Vec::new();
        for i in 0..=n {
            let d = i as f64 / n as f64 * len;
            let (x, y) = ((a[0] + ux * d) * f, (a[1] + uy * d) * f);
            let hit = (-reach..=reach).any(|r| at(x - uy * r as f64, y + ux * r as f64));
            if !hit {
                continue;
            }
            match runs.last_mut() {
                // Joints and specks don't break a wall.
                Some(r) if (d - r.1) * f * self.k <= 150.0 => r.1 = d,
                _ => runs.push((d, d)),
            }
        }
        // Slivers between two breaks are frames or lettering.
        runs.retain(|r| r.0 <= 0.0 || r.1 >= len || (r.1 - r.0) * f * self.k >= 60.0);
        runs
    }
}

impl PlanImage {
    pub fn read(bytes: &[u8]) -> Result<Self, String> {
        let full = image::load_from_memory(bytes)
            .map_err(|e| format!("the image couldn't be read: {e}"))?;
        // See-through plans are drawn on white.
        let mut rgba = full.to_rgba8();
        for p in rgba.pixels_mut() {
            let a = p[3] as u32;
            for c in 0..3 {
                p[c] = ((p[c] as u32 * a + 255 * (255 - a)) / 255) as u8;
            }
        }
        let full = image::DynamicImage::ImageRgba8(rgba).to_rgb8();
        let (w, h) = (full.width() as f64, full.height() as f64);
        let k = (MAX_EDGE / w.max(h)).min((MAX_AREA / (w * h)).sqrt());
        let (nw, nh) = ((w * k).round().max(1.0), (h * k).round().max(1.0));
        let img = image::imageops::resize(&full, nw as u32, nh as u32, FilterType::Triangle);
        Ok(PlanImage {
            img,
            full,
            factor: w / nw,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.img.dimensions()
    }

    /// The image with a labelled grid.
    pub fn with_grid(&self) -> Vec<u8> {
        let mut img = self.img.clone();
        grid(&mut img, [0.0, 0.0], 1.0, 100);
        jpeg(&img)
    }

    /// The box from `a` to `b` (seen pixels), enlarged: the picture, its
    /// top left corner and the enlargement.
    fn cut(&self, a: Px, b: Px) -> Option<(RgbImage, Px, f64)> {
        let (w, h) = self.size();
        let lim = |v: f64, m: u32| v.clamp(0.0, m as f64);
        let (x0, x1) = (lim(a[0].min(b[0]), w), lim(a[0].max(b[0]), w));
        let (y0, y1) = (lim(a[1].min(b[1]), h), lim(a[1].max(b[1]), h));
        if !(x1 - x0 >= 20.0 && y1 - y0 >= 20.0) {
            return None;
        }
        let f = self.factor;
        let cut = image::imageops::crop_imm(
            &self.full,
            (x0 * f) as u32,
            (y0 * f) as u32,
            (((x1 - x0) * f) as u32).max(1),
            (((y1 - y0) * f) as u32).max(1),
        )
        .to_image();
        let zoom = (1100.0 / (x1 - x0).max(y1 - y0)).min(6.0);
        let out = image::imageops::resize(
            &cut,
            ((x1 - x0) * zoom) as u32,
            ((y1 - y0) * zoom) as u32,
            FilterType::Triangle,
        );
        Some((out, [x0, y0], zoom))
    }

    /// A close-up of the box from `a` to `b` (seen pixels), its grid
    /// labelled in the same pixels as the whole image.
    pub fn close_up(&self, a: Px, b: Px) -> Option<Vec<u8>> {
        let (mut out, from, zoom) = self.cut(a, b)?;
        grid(&mut out, from, zoom, step(zoom));
        Some(jpeg(&out))
    }

    /// The traced plan over the faded image, or over a close-up of part
    /// of it: rooms numbered in order, walls blue, doors orange, windows
    /// green.
    pub fn overlay(&self, b: &Built, part: Option<(Px, Px)>) -> Vec<u8> {
        let (mut img, from, zoom) = part
            .and_then(|(a, b)| self.cut(a, b))
            .unwrap_or_else(|| (self.img.clone(), [0.0, 0.0], 1.0));
        for p in img.pixels_mut() {
            for c in 0..3 {
                p[c] = (p[c] as u32 * 45 / 100 + 140) as u8;
            }
        }
        grid(&mut img, from, zoom, step(zoom));
        let to = |q: Px| [(q[0] - from[0]) * zoom, (q[1] - from[1]) * zoom];
        for r in b.rooms.iter().filter(|r| r.outdoor) {
            for i in 0..r.outline.len() {
                let (p, q) = (r.outline[i], r.outline[(i + 1) % r.outline.len()]);
                line(&mut img, to(p), to(q), 1.0, Rgb([120, 60, 160]));
            }
        }
        for w in &b.walls {
            let t = if w.outside { 2.5 } else { 1.5 };
            line(&mut img, to(w.a), to(w.b), t, Rgb([20, 60, 230]));
            let len = ((w.b[0] - w.a[0]).hypot(w.b[1] - w.a[1])).max(1e-9);
            let at = |d: f64| {
                to([
                    w.a[0] + (w.b[0] - w.a[0]) * d / len,
                    w.a[1] + (w.b[1] - w.a[1]) * d / len,
                ])
            };
            for (kind, mid, width) in &w.openings {
                let c = match kind {
                    OpeningKind::Door => Rgb([240, 110, 0]),
                    OpeningKind::Window => Rgb([0, 160, 70]),
                };
                line(
                    &mut img,
                    at(mid - width / 2.0),
                    at(mid + width / 2.0),
                    4.0,
                    c,
                );
            }
        }
        for s in &b.stairs {
            let c = Rgb([170, 0, 200]);
            for w in s.path.windows(2) {
                line(&mut img, to(w[0]), to(w[1]), 1.5, c);
            }
            // An arrowhead at the top.
            if let [.., a, z] = s.path[..] {
                let (a, z) = (to(a), to(z));
                let turn = (z[1] - a[1]).atan2(z[0] - a[0]);
                for side in [2.6, -2.6] {
                    let t: f64 = turn + side;
                    let q = [z[0] + 12.0 * t.cos(), z[1] + 12.0 * t.sin()];
                    line(&mut img, z, q, 1.5, c);
                }
            }
        }
        for (i, r) in b.rooms.iter().enumerate() {
            label(&mut img, to(r.at), i as u32 + 1, 3, Rgb([200, 0, 40]));
        }
        jpeg(&img)
    }

    /// The image with the walls found in it marked.
    pub fn with_walls(&self, walls: &[(Px, Px)]) -> Vec<u8> {
        let mut img = self.img.clone();
        grid(&mut img, [0.0, 0.0], 1.0, 100);
        for (a, b) in walls {
            line(&mut img, *a, *b, 1.5, Rgb([20, 60, 230]));
        }
        jpeg(&img)
    }

    /// Straight solid walls the image shows inside the box, longest side
    /// at least 700 mm, as centrelines. Thin lines, text and hatching
    /// aren't thick enough to count.
    pub fn strokes(&self, mm_per_px: f64, (lo, hi): (Px, Px)) -> Vec<(Px, Px)> {
        let f = self.factor;
        let k = mm_per_px / f;
        let (w, h) = self.full.dimensions();
        let (w, h) = (w as usize, h as usize);
        // The thinnest wall is about 70 mm; under 3 pixels nothing tells
        // a wall from a line.
        let thick = ((60.0 / k).floor() as usize).max(3);
        if 90.0 / k < 2.5 {
            return Vec::new();
        }
        let dark: Vec<bool> = self
            .full
            .pixels()
            .map(|p| ((p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10) as u8 <= DARK)
            .collect();
        let need = (700.0 / k) as usize;
        let speck = (60.0 / k) as usize;
        let mut out: Vec<(Px, Px)> = Vec::new();
        for across in [true, false] {
            let (lines, span) = if across { (h, w) } else { (w, h) };
            let at = |l: usize, s: usize| {
                if across {
                    dark[l * w + s]
                } else {
                    dark[s * w + l]
                }
            };
            // How many dark pixels follow, counting across the lines.
            let mut deep = vec![0u32; span];
            // Runs on the last few lines, to join into one wall.
            let mut open: Vec<(usize, usize, usize, usize)> = Vec::new();
            for l in 0..lines {
                for (s, d) in deep.iter_mut().enumerate() {
                    *d = if at(l, s) { *d + 1 } else { 0 };
                }
                let mut s = 0;
                while s < span {
                    let from = s;
                    // Specks in a scan don't end a wall.
                    let mut end = s;
                    while s < span && s - end <= speck {
                        if deep[s] as usize >= thick {
                            end = s + 1;
                        }
                        s += 1;
                    }
                    s = end;
                    if s - from >= need {
                        // The wall this run belongs to: just above it.
                        match open
                            .iter_mut()
                            .find(|o| l - o.1 <= thick && o.2 < s && from < o.3)
                        {
                            Some(o) => *o = (o.0, l, o.2.min(from), o.3.max(s)),
                            None => open.push((l + 1 - thick, l, from, s)),
                        }
                    }
                    s = s.max(from) + 1;
                }
            }
            for (a, b, s0, s1) in open {
                // Thicker than 450 mm is a filled area, not a wall.
                if (b - a) as f64 * k > 450.0 {
                    continue;
                }
                let mid = (a + b) as f64 / 2.0 / f;
                let (s0, s1) = (s0 as f64 / f, s1 as f64 / f);
                out.push(if across {
                    ([s0, mid], [s1, mid])
                } else {
                    ([mid, s0], [mid, s1])
                });
            }
        }
        let mut out = centrelines(out, 300.0 / mm_per_px);
        out.retain(|(a, b)| {
            [a, b]
                .iter()
                .all(|q| (0..2).all(|i| q[i] >= lo[i] && q[i] <= hi[i]))
        });
        out
    }

    /// Finds what is as thick as a wall at `mm_per_px` (seen pixels).
    pub fn thick(&self, mm_per_px: f64) -> Thick {
        let k = mm_per_px / self.factor;
        let (w, h) = self.full.dimensions();
        let (w, h) = (w as usize, h as usize);
        let side = ((60.0 / k).floor() as usize).max(3);
        // For each pixel, the largest dark square with its bottom right
        // corner there; every square at least `side` across is marked.
        let mut sq = vec![0u32; w * h];
        let mut mask = vec![false; w * h];
        for (i, p) in self.full.pixels().enumerate() {
            if ((p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10) as u8 > DARK {
                continue;
            }
            let (x, y) = (i % w, i / w);
            sq[i] = if x == 0 || y == 0 {
                1
            } else {
                1 + sq[i - 1].min(sq[i - w]).min(sq[i - w - 1])
            };
            if sq[i] as usize >= side {
                for yy in y + 1 - side..=y {
                    mask[yy * w + x + 1 - side..=yy * w + x].fill(true);
                }
            }
        }
        Thick {
            mask,
            w,
            h,
            factor: self.factor,
            k,
        }
    }

    /// How much of a line runs along walls. `mm_per_px` (seen pixels)
    /// tells how far apart the two faces of an outlined wall can be: the
    /// middle of such a wall is blank but counts.
    pub fn ink(&self, mm_per_px: f64) -> Box<Ink<'_>> {
        let (w, h) = self.size();
        let dark: Vec<bool> = self
            .img
            .pixels()
            .map(|p| ((p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10) as u8 <= DARK)
            .collect();
        let reach = (170.0 / mm_per_px).clamp(1.0, 40.0) as i32;
        let at = move |x: f64, y: f64| {
            let (x, y) = (x.round(), y.round());
            x >= 0.0
                && y >= 0.0
                && x < w as f64
                && y < h as f64
                && dark[y as usize * w as usize + x as usize]
        };
        Box::new(move |a: Px, b: Px| {
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let len = dx.hypot(dy);
            let n = (len / 2.0).ceil().max(1.0) as i32;
            let (nx, ny) = (-dy / len.max(1e-9), dx / len.max(1e-9));
            let hits = (0..=n)
                .filter(|i| {
                    let t = *i as f64 / n as f64;
                    let (x, y) = (a[0] + dx * t, a[1] + dy * t);
                    let side = |s: f64| {
                        (1..=reach).any(|r| at(x + nx * s * r as f64, y + ny * s * r as f64))
                    };
                    at(x, y) || (side(1.0) && side(-1.0))
                })
                .count();
            hits as f64 / (n + 1) as f64
        })
    }
}

/// Two strokes side by side are the faces (or the two leaves) of one wall:
/// the line between them stands for both.
fn centrelines(mut all: Vec<(Px, Px)>, apart: f64) -> Vec<(Px, Px)> {
    all.sort_by(|a, b| {
        let len = |s: &(Px, Px)| (s.1[0] - s.0[0]) + (s.1[1] - s.0[1]);
        len(b).total_cmp(&len(a))
    });
    let mut out: Vec<(Px, Px, bool)> = Vec::new();
    for (a, b) in all {
        // The axis it runs along.
        let run = if b[0] - a[0] > b[1] - a[1] { 0 } else { 1 };
        let side = 1 - run;
        let twin = out.iter_mut().find(|(c, d, _)| {
            let along = if d[0] - c[0] > d[1] - c[1] { 0 } else { 1 };
            let shared = d[run].min(b[run]) - c[run].max(a[run]);
            along == run && (c[side] - a[side]).abs() <= apart && shared > 0.5 * (b[run] - a[run])
        });
        match twin {
            Some((c, d, paired)) => {
                if !*paired {
                    let mid = (c[side] + a[side]) / 2.0;
                    (c[side], d[side], *paired) = (mid, mid, true);
                }
                c[run] = c[run].min(a[run]);
                d[run] = d[run].max(b[run]);
            }
            None => out.push((a, b, false)),
        }
    }
    out.into_iter().map(|(a, b, _)| (a, b)).collect()
}

/// Grid spacing for an enlargement.
fn step(zoom: f64) -> u32 {
    if zoom >= 3.5 {
        20
    } else if zoom > 1.2 {
        50
    } else {
        100
    }
}

fn jpeg(img: &RgbImage) -> Vec<u8> {
    let mut out = Vec::new();
    // Writing to memory doesn't fail.
    let _ = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 88).encode_image(img);
    out
}

fn blend(img: &mut RgbImage, x: i64, y: i64, c: Rgb<u8>, a: f64) {
    if x < 0 || y < 0 || x >= img.width() as i64 || y >= img.height() as i64 {
        return;
    }
    let p = img.get_pixel_mut(x as u32, y as u32);
    for i in 0..3 {
        p[i] = (p[i] as f64 * (1.0 - a) + c[i] as f64 * a) as u8;
    }
}

fn line(img: &mut RgbImage, a: Px, b: Px, half: f64, c: Rgb<u8>) {
    let len = (b[0] - a[0]).hypot(b[1] - a[1]);
    let n = (len * 2.0).ceil().max(1.0) as i64;
    let r = half.ceil() as i64;
    for i in 0..=n {
        let t = i as f64 / n as f64;
        let (x, y) = (a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t);
        for oy in -r..=r {
            for ox in -r..=r {
                if (ox as f64).hypot(oy as f64) <= half {
                    blend(img, x.round() as i64 + ox, y.round() as i64 + oy, c, 1.0);
                }
            }
        }
    }
}

/// Grid lines every `step` seen pixels, labelled along the top and left.
/// The image shows seen pixels from `from` at `zoom`.
fn grid(img: &mut RgbImage, from: Px, zoom: f64, step: u32) {
    let c = Rgb([225, 60, 160]);
    let (w, h) = (img.width() as i64, img.height() as i64);
    for (axis, span) in [(0, w), (1, h)] {
        let mut v = (from[axis] / step as f64).ceil() as u32 * step;
        loop {
            let at = ((v as f64 - from[axis]) * zoom).round() as i64;
            if at >= span {
                break;
            }
            for i in 0..if axis == 0 { h } else { w } {
                let (x, y) = if axis == 0 { (at, i) } else { (i, at) };
                blend(img, x, y, c, 0.3);
            }
            let spot = if axis == 0 {
                [at as f64 + 16.0, 8.0]
            } else {
                [16.0, at as f64 + 8.0]
            };
            label(img, spot, v, 2, c);
            v += step;
        }
    }
}

/// 3 x 5 digits, a row per three bits from the top.
const DIGITS: [u16; 10] = [
    0b111_101_101_101_111,
    0b010_110_010_010_111,
    0b111_001_111_100_111,
    0b111_001_111_001_111,
    0b101_101_111_001_001,
    0b111_100_111_001_111,
    0b111_100_111_101_111,
    0b111_001_010_010_010,
    0b111_101_111_101_111,
    0b111_101_111_001_111,
];

/// A number centred on `at`, on a white patch, each dot `size` pixels.
fn label(img: &mut RgbImage, at: Px, n: u32, size: i64, c: Rgb<u8>) {
    let text = n.to_string();
    let w = text.len() as i64 * 4 * size - size;
    let (x0, y0) = (at[0] as i64 - w / 2, at[1] as i64 - 5 * size / 2);
    for y in -size..6 * size {
        for x in -size..w + size {
            blend(img, x0 + x, y0 + y, Rgb([255, 255, 255]), 0.85);
        }
    }
    for (i, ch) in text.bytes().enumerate() {
        let bits = DIGITS[(ch - b'0') as usize];
        for k in 0..15i64 {
            if bits >> (14 - k) & 1 == 1 {
                for oy in 0..size {
                    for ox in 0..size {
                        blend(
                            img,
                            x0 + (i as i64 * 4 + k % 3) * size + ox,
                            y0 + k / 3 * size + oy,
                            c,
                            1.0,
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(img: &RgbImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn sizes_and_ink() {
        // 400 x 300: a solid wall at x = 100 and an outlined one, 12 px
        // across, around y = 200.
        let mut img = RgbImage::from_pixel(400, 300, Rgb([255, 255, 255]));
        for y in 0..300 {
            for x in 98..=102 {
                img.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        for x in 0..400 {
            img.put_pixel(x, 194, Rgb([0, 0, 0]));
            img.put_pixel(x, 206, Rgb([0, 0, 0]));
        }
        let p = PlanImage::read(&png(&img)).unwrap();
        let (w, h) = p.size();
        assert!(w * h <= 1_151_000 && w > 1000, "{w} x {h}");
        let k = 1.0 / p.factor;
        // The outlined wall is 240 mm across: 20 mm per uploaded pixel.
        let ink = p.ink(20.0 / k);
        let on = |a: Px, b: Px| ink([a[0] * k, a[1] * k], [b[0] * k, b[1] * k]);
        assert!(on([100.0, 10.0], [100.0, 180.0]) > 0.95);
        assert!(on([150.0, 200.0], [380.0, 200.0]) > 0.95);
        assert!(on([150.0, 100.0], [380.0, 100.0]) < 0.05);
        // Only the solid one is a stroke.
        let all = p.strokes(20.0 / k, ([0.0; 2], [f64::MAX; 2]));
        assert_eq!(all.len(), 1, "{all:?}");
        assert!((all[0].0[0] / k - 100.5).abs() < 1.0, "{all:?}");
        // The solid wall has no break, and a blank stretch no wall.
        let thick = p.thick(20.0 / k);
        let runs = thick.solid([100.0 * k, 0.0], [100.0 * k, 290.0 * k]);
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert!(
            thick
                .solid([200.0 * k, 100.0 * k], [300.0 * k, 100.0 * k])
                .is_empty()
        );
        let close = p.close_up([200.0, 100.0], [500.0, 400.0]).unwrap();
        assert!(image::load_from_memory(&close).unwrap().width() > 1000);
        assert!(p.close_up([5.0, 5.0], [6.0, 6.0]).is_none());
        assert!(PlanImage::read(b"nope").is_err());
    }
}
