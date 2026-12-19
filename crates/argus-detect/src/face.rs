//! Faces: finding them in a picture, lining them up, and turning each into
//! a fingerprint (an embedding) that can be compared with the faces of the
//! people Argus knows.
//!
//! Two ONNX models, both downloaded at run time (never kept in the repo):
//!
//! * The detector is RetinaFace with a MobileNetV2 backbone, as exported by
//!   `yakhyo/retinaface-pytorch` (MIT): one input `input`
//!   `[batch, 3, height, width]`, BGR minus the ImageNet means (104, 117,
//!   123); outputs `loc` `[batch, anchors, 4]`, `conf` `[batch, anchors, 2]`
//!   (after the softmax) and `landmarks` `[batch, anchors, 10]` (eyes,
//!   nose, mouth corners), all relative to fixed anchors.
//! * The fingerprint is AuraFace (Apache-2.0; `fal/AuraFace-v1`, as
//!   exported by `yakhyo/auraface-onnx`), or any ArcFace-style model: input
//!   `[batch, 3, 112, 112]`, RGB scaled to -1..1, from a face lined up on
//!   the standard five-point template; output `[batch, 512]`.
//!
//! Fingerprints are L2-normalised, so comparing two is a dot product
//! (cosine similarity): about 0.5 and up for the same person, near 0 for
//! strangers.

use std::path::Path;

use ort::session::Session;
use ort::value::Tensor;

use crate::decode::Picture;
use crate::model::{Device, ModelError, open_session};

/// The detector's input is this many pixels square; pictures are shrunk to
/// fit (keeping their shape) and padded.
pub const DETECT_SIZE: usize = 640;
/// Lined-up faces are this many pixels square.
pub const CROP: usize = 112;
/// Numbers in a fingerprint.
pub const EMBEDDING: usize = 512;

/// Where the five landmarks of a face sit in a [`CROP`] x [`CROP`] crop
/// (the ArcFace template): left eye, right eye, nose, left and right mouth
/// corner, as seen in the picture.
pub const TEMPLATE: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

const MEANS_BGR: [f32; 3] = [104.0, 117.0, 123.0];

/// A face found in a picture.
#[derive(Clone, Debug, PartialEq)]
pub struct Face {
    /// Left, top, right, bottom, in the picture's pixels.
    pub bbox: [f32; 4],
    pub score: f32,
    /// Left eye, right eye, nose, left and right mouth corner (as seen in
    /// the picture), in the picture's pixels.
    pub landmarks: [[f32; 2]; 5],
}

/// Which way a face is turned, roughly, from its landmarks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pose {
    Straight,
    /// Turned to the picture's left (the person's right).
    Left,
    Right,
    Up,
    Down,
}

impl Pose {
    pub fn name(self) -> &'static str {
        match self {
            Pose::Straight => "straight",
            Pose::Left => "left",
            Pose::Right => "right",
            Pose::Up => "up",
            Pose::Down => "down",
        }
    }
}

impl Face {
    /// Distance between the eyes, in pixels: how big the face is.
    pub fn eye_distance(&self) -> f32 {
        let [l, r, ..] = self.landmarks;
        ((r[0] - l[0]).powi(2) + (r[1] - l[1]).powi(2)).sqrt()
    }

    /// How far the nose sits from the middle of the eyes, across (yaw) and
    /// down (pitch). Yaw is in eye distances, near 0 for a face looking
    /// straight at the camera; pitch is the nose's height as a share of
    /// eyes-to-mouth, about 0.5 to 0.75 looking straight (it varies from
    /// face to face, so enrolment compares with the person's own).
    pub fn turn(&self) -> (f32, f32) {
        let [l, r, n, ml, mr] = self.landmarks;
        let d = self.eye_distance().max(1.0);
        // Along and across the line between the eyes, so a tilted head
        // isn't taken for a turned one.
        let (ux, uy) = ((r[0] - l[0]) / d, (r[1] - l[1]) / d);
        let mid = [(l[0] + r[0]) / 2.0, (l[1] + r[1]) / 2.0];
        let (nx, ny) = (n[0] - mid[0], n[1] - mid[1]);
        let yaw = (nx * ux + ny * uy) / d;
        let mouth = [(ml[0] + mr[0]) / 2.0, (ml[1] + mr[1]) / 2.0];
        let down = |p: [f32; 2]| (p[0] - mid[0]) * -uy + (p[1] - mid[1]) * ux;
        // Nose height as a share of eyes-to-mouth.
        let pitch = down(n) / down(mouth).max(1.0);
        (yaw, pitch)
    }

    /// The face's rough pose.
    pub fn pose(&self) -> Pose {
        let (yaw, pitch) = self.turn();
        if yaw <= -0.18 {
            Pose::Left
        } else if yaw >= 0.18 {
            Pose::Right
        } else if pitch <= 0.45 {
            Pose::Up
        } else if pitch >= 0.82 {
            Pose::Down
        } else {
            Pose::Straight
        }
    }
}

/// RetinaFace's anchors for an input of `w` x `h`: centre x, centre y,
/// width, height, all 0..1 of the input.
pub fn anchors(w: usize, h: usize) -> Vec<[f32; 4]> {
    const STEPS: [usize; 3] = [8, 16, 32];
    const SIZES: [[f32; 2]; 3] = [[16.0, 32.0], [64.0, 128.0], [256.0, 512.0]];
    let mut out = Vec::new();
    for (k, &step) in STEPS.iter().enumerate() {
        let (fh, fw) = (h.div_ceil(step), w.div_ceil(step));
        for i in 0..fh {
            for j in 0..fw {
                for s in SIZES[k] {
                    out.push([
                        (j as f32 + 0.5) * step as f32 / w as f32,
                        (i as f32 + 0.5) * step as f32 / h as f32,
                        s / w as f32,
                        s / h as f32,
                    ]);
                }
            }
        }
    }
    out
}

/// Shrinks `p` to fit `size` square (keeping its shape, top left, the rest
/// black) into `out` (`3 * size * size`), planar BGR minus the detector's
/// means. Returns the scale (input pixels per picture pixel).
pub fn letterbox(p: &Picture, size: usize, out: &mut [f32]) -> f32 {
    let (w, h) = (p.width as usize, p.height as usize);
    let scale = (size as f32 / w as f32).min(size as f32 / h as f32);
    let (nw, nh) = (
        ((w as f32 * scale) as usize).clamp(1, size),
        ((h as f32 * scale) as usize).clamp(1, size),
    );
    let plane = size * size;
    for (c, m) in MEANS_BGR.iter().enumerate() {
        out[c * plane..(c + 1) * plane].fill(-m);
    }
    let (sx, sy) = (w as f32 / nw as f32, h as f32 / nh as f32);
    for y in 0..nh {
        let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (h - 1) as f32);
        for x in 0..nw {
            let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (w - 1) as f32);
            let rgb = sample(p, fx, fy);
            // BGR.
            for (c, m) in MEANS_BGR.iter().enumerate() {
                out[c * plane + y * size + x] = rgb[2 - c] - m;
            }
        }
    }
    scale
}

/// The picture's colour at (`x`, `y`), bilinear; black outside it.
fn sample(p: &Picture, x: f32, y: f32) -> [f32; 3] {
    let (w, h) = (p.width as i64, p.height as i64);
    let (x0, y0) = (x.floor() as i64, y.floor() as i64);
    let (wx, wy) = (x - x0 as f32, y - y0 as f32);
    let px = |xx: i64, yy: i64| -> [f32; 3] {
        if xx < 0 || yy < 0 || xx >= w || yy >= h {
            return [0.0; 3];
        }
        let i = ((yy * w + xx) * 3) as usize;
        [p.rgb[i] as f32, p.rgb[i + 1] as f32, p.rgb[i + 2] as f32]
    };
    let (a, b, c, d) = (
        px(x0, y0),
        px(x0 + 1, y0),
        px(x0, y0 + 1),
        px(x0 + 1, y0 + 1),
    );
    let mut out = [0.0; 3];
    for i in 0..3 {
        let top = a[i] * (1.0 - wx) + b[i] * wx;
        let bot = c[i] * (1.0 - wx) + d[i] * wx;
        out[i] = top * (1.0 - wy) + bot * wy;
    }
    out
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let iw = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let ih = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    let inter = iw * ih;
    let area = |r: &[f32; 4]| (r[2] - r[0]).max(0.0) * (r[3] - r[1]).max(0.0);
    inter / (area(a) + area(b) - inter).max(1e-6)
}

/// Faces from the detector's raw outputs for one picture: `loc`, `conf`
/// and `landmarks` per anchor, at `threshold` or above, overlapping ones
/// merged, best first. `scale` is what [`letterbox`] returned; `size` the
/// input's side.
pub fn decode_faces(
    loc: &[f32],
    conf: &[f32],
    lms: &[f32],
    anchors: &[[f32; 4]],
    size: usize,
    scale: f32,
    threshold: f32,
) -> Vec<Face> {
    const V0: f32 = 0.1;
    const V1: f32 = 0.2;
    let k = size as f32 / scale;
    let mut found: Vec<Face> = Vec::new();
    for (i, a) in anchors.iter().enumerate() {
        let Some(score) = conf.get(i * 2 + 1).copied() else {
            break;
        };
        if score < threshold {
            continue;
        }
        let l = &loc[i * 4..i * 4 + 4];
        let cx = a[0] + l[0] * V0 * a[2];
        let cy = a[1] + l[1] * V0 * a[3];
        let w = a[2] * (l[2] * V1).exp();
        let h = a[3] * (l[3] * V1).exp();
        let mut landmarks = [[0.0; 2]; 5];
        for (j, m) in landmarks.iter_mut().enumerate() {
            let o = i * 10 + j * 2;
            *m = [
                (a[0] + lms[o] * V0 * a[2]) * k,
                (a[1] + lms[o + 1] * V0 * a[3]) * k,
            ];
        }
        found.push(Face {
            bbox: [
                (cx - w / 2.0) * k,
                (cy - h / 2.0) * k,
                (cx + w / 2.0) * k,
                (cy + h / 2.0) * k,
            ],
            score,
            landmarks,
        });
    }
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Face> = Vec::new();
    for f in found {
        if kept.iter().all(|k| iou(&k.bbox, &f.bbox) < 0.4) {
            kept.push(f);
        }
        if kept.len() >= 50 {
            break;
        }
    }
    kept
}

/// The similarity (rotation, scale, shift) that best moves `from` onto
/// `to`, by least squares: `(a, b, tx, ty)` maps (x, y) to
/// (a x - b y + tx, b x + a y + ty).
pub fn similarity(from: &[[f32; 2]], to: &[[f32; 2]]) -> (f32, f32, f32, f32) {
    let n = from.len().min(to.len()) as f32;
    let mean = |v: &[[f32; 2]]| {
        let (sx, sy) = v.iter().fold((0.0, 0.0), |(x, y), p| (x + p[0], y + p[1]));
        (sx / n, sy / n)
    };
    let (fx, fy) = mean(from);
    let (tx, ty) = mean(to);
    let (mut re, mut im, mut norm) = (0.0f32, 0.0f32, 0.0f32);
    for (f, t) in from.iter().zip(to) {
        let (sx, sy) = (f[0] - fx, f[1] - fy);
        let (dx, dy) = (t[0] - tx, t[1] - ty);
        // conj(s) * d, as complex numbers.
        re += sx * dx + sy * dy;
        im += sx * dy - sy * dx;
        norm += sx * sx + sy * sy;
    }
    let (a, b) = if norm > 0.0 {
        (re / norm, im / norm)
    } else {
        (1.0, 0.0)
    };
    (a, b, tx - (a * fx - b * fy), ty - (b * fx + a * fy))
}

/// The face cut out of `p` and lined up on [`TEMPLATE`]: [`CROP`] x
/// [`CROP`] RGB.
pub fn align(p: &Picture, face: &Face) -> Vec<u8> {
    let (a, b, tx, ty) = similarity(&face.landmarks, &TEMPLATE);
    // Inverse: from crop (u, v) back to the picture.
    let d = (a * a + b * b).max(1e-9);
    let mut out = vec![0u8; CROP * CROP * 3];
    for v in 0..CROP {
        for u in 0..CROP {
            let (qx, qy) = (u as f32 - tx, v as f32 - ty);
            let x = (a * qx + b * qy) / d;
            let y = (-b * qx + a * qy) / d;
            let c = sample(p, x, y);
            let i = (v * CROP + u) * 3;
            for k in 0..3 {
                out[i + k] = c[k].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// How sharp a lined-up crop is: the variance of its Laplacian (on grey).
/// Below about 40, a crop is too blurry to learn from.
pub fn sharpness(crop: &[u8]) -> f32 {
    let g = |x: usize, y: usize| {
        let i = (y * CROP + x) * 3;
        0.299 * crop[i] as f32 + 0.587 * crop[i + 1] as f32 + 0.114 * crop[i + 2] as f32
    };
    let (mut sum, mut sq, mut n) = (0.0f64, 0.0f64, 0.0f64);
    for y in 1..CROP - 1 {
        for x in 1..CROP - 1 {
            let l = (g(x - 1, y) + g(x + 1, y) + g(x, y - 1) + g(x, y + 1) - 4.0 * g(x, y)) as f64;
            sum += l;
            sq += l * l;
            n += 1.0;
        }
    }
    let m = sum / n;
    (sq / n - m * m) as f32
}

/// Mean brightness of a crop, 0..255.
pub fn brightness(crop: &[u8]) -> f32 {
    crop.iter().map(|&v| v as f32).sum::<f32>() / crop.len().max(1) as f32
}

/// Cosine similarity of two L2-normalised fingerprints.
pub fn similarity_of(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Scales `v` to length 1.
pub fn normalise(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
}

/// The face detector.
pub struct FaceDetector {
    session: Session,
    anchors: Vec<[f32; 4]>,
    /// Faces less sure than this are dropped.
    pub threshold: f32,
    input: Vec<f32>,
}

impl FaceDetector {
    pub fn open(path: &Path, device: Device) -> Result<Self, ModelError> {
        let session = open_session(path, device)?;
        let names =
            |v: &[ort::value::Outlet]| v.iter().map(|o| o.name().to_owned()).collect::<Vec<_>>();
        let (i, o) = (names(session.inputs()), names(session.outputs()));
        if i.len() != 1 {
            return Err(ModelError::Shape("inputs", format!("{i:?}")));
        }
        for want in ["loc", "conf", "landmarks"] {
            if !o.iter().any(|n| n == want) {
                return Err(ModelError::Shape("outputs", format!("{o:?}")));
            }
        }
        Ok(Self {
            session,
            anchors: anchors(DETECT_SIZE, DETECT_SIZE),
            threshold: 0.6,
            input: Vec::new(),
        })
    }

    /// The faces in one picture, best first.
    pub fn detect(&mut self, p: &Picture) -> Result<Vec<Face>, ModelError> {
        if p.width == 0 || p.height == 0 {
            return Ok(Vec::new());
        }
        let s = DETECT_SIZE;
        self.input.resize(3 * s * s, 0.0);
        let scale = letterbox(p, s, &mut self.input);
        let name = self.session.inputs()[0].name().to_owned();
        let tensor = Tensor::from_array((
            [1i64, 3, s as i64, s as i64],
            std::mem::take(&mut self.input),
        ))?;
        let out = self.session.run(ort::inputs![name => tensor])?;
        let (_, loc) = out["loc"].try_extract_tensor::<f32>()?;
        let (_, conf) = out["conf"].try_extract_tensor::<f32>()?;
        let (_, lms) = out["landmarks"].try_extract_tensor::<f32>()?;
        if loc.len() != self.anchors.len() * 4 {
            return Err(ModelError::Shape("loc", format!("{} values", loc.len())));
        }
        Ok(decode_faces(
            loc,
            conf,
            lms,
            &self.anchors,
            s,
            scale,
            self.threshold,
        ))
    }
}

/// The fingerprint model.
pub struct FaceEmbedder {
    session: Session,
    input_name: String,
    input: Vec<f32>,
}

impl FaceEmbedder {
    pub fn open(path: &Path, device: Device) -> Result<Self, ModelError> {
        let session = open_session(path, device)?;
        let i: Vec<String> = session
            .inputs()
            .iter()
            .map(|o| o.name().to_owned())
            .collect();
        if i.len() != 1 || session.outputs().len() != 1 {
            return Err(ModelError::Shape("inputs", format!("{i:?}")));
        }
        Ok(Self {
            input_name: i[0].clone(),
            session,
            input: Vec::new(),
        })
    }

    /// Fingerprints of lined-up crops (from [`align`]), L2-normalised.
    pub fn embed(&mut self, crops: &[&[u8]]) -> Result<Vec<Vec<f32>>, ModelError> {
        let mut out = Vec::with_capacity(crops.len());
        // One at a time: some exports fix the batch at 1.
        for crop in crops {
            let plane = CROP * CROP;
            self.input.resize(3 * plane, 0.0);
            for (i, px) in crop.chunks_exact(3).enumerate() {
                for (c, &v) in px.iter().enumerate() {
                    self.input[c * plane + i] = (v as f32 - 127.5) / 127.5;
                }
            }
            let tensor = Tensor::from_array((
                [1i64, 3, CROP as i64, CROP as i64],
                std::mem::take(&mut self.input),
            ))?;
            let r = self
                .session
                .run(ort::inputs![self.input_name.as_str() => tensor])?;
            let (_, v) = r[0].try_extract_tensor::<f32>()?;
            if v.len() != EMBEDDING {
                return Err(ModelError::Shape("output", format!("{} values", v.len())));
            }
            let mut v = v.to_vec();
            normalise(&mut v);
            out.push(v);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(lm: [[f32; 2]; 5]) -> Face {
        Face {
            bbox: [0.0, 0.0, 100.0, 100.0],
            score: 0.9,
            landmarks: lm,
        }
    }

    #[test]
    fn anchors_cover_the_three_levels() {
        // 80x80 + 40x40 + 20x20 cells, two sizes each.
        assert_eq!(anchors(640, 640).len(), 2 * (6400 + 1600 + 400));
        let a = anchors(640, 640)[0];
        assert_eq!(a, [4.0 / 640.0, 4.0 / 640.0, 16.0 / 640.0, 16.0 / 640.0]);
    }

    #[test]
    fn similarity_recovers_a_known_move() {
        // Rotate 30°, scale 2, shift (5, -3).
        let (c, s) = (
            30f32.to_radians().cos() * 2.0,
            30f32.to_radians().sin() * 2.0,
        );
        let to: Vec<[f32; 2]> = TEMPLATE
            .iter()
            .map(|p| [c * p[0] - s * p[1] + 5.0, s * p[0] + c * p[1] - 3.0])
            .collect();
        let (a, b, tx, ty) = similarity(&TEMPLATE, &to);
        assert!((a - c).abs() < 1e-4 && (b - s).abs() < 1e-4, "{a} {b}");
        assert!(
            (tx - 5.0).abs() < 1e-3 && (ty + 3.0).abs() < 1e-3,
            "{tx} {ty}"
        );
    }

    #[test]
    fn align_puts_the_landmarks_on_the_template() {
        // A picture with a bright dot at each landmark, the face at twice
        // the template's size and shifted.
        let (w, h) = (400u32, 300u32);
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        let lm: [[f32; 2]; 5] = TEMPLATE.map(|p| [p[0] * 2.0 + 100.0, p[1] * 2.0 + 40.0]);
        for p in lm {
            let (x, y) = (p[0].round() as u32, p[1].round() as u32);
            for dy in 0..4 {
                for dx in 0..4 {
                    let i = (((y + dy - 2) * w + x + dx - 2) * 3) as usize;
                    rgb[i..i + 3].copy_from_slice(&[255, 255, 255]);
                }
            }
        }
        let pic = Picture {
            width: w,
            height: h,
            rgb,
            wall_us: 0,
        };
        let crop = align(&pic, &face(lm));
        for t in TEMPLATE {
            let (x, y) = (t[0].round() as usize, t[1].round() as usize);
            assert!(crop[(y * CROP + x) * 3] > 100, "no dot at {t:?}");
        }
        assert!(crop[(5 * CROP + 5) * 3] == 0);
    }

    #[test]
    fn poses_from_landmarks() {
        let straight = face(TEMPLATE);
        assert_eq!(straight.pose(), Pose::Straight);
        let (yaw, pitch) = straight.turn();
        assert!(
            yaw.abs() < 0.05 && (0.45..0.65).contains(&pitch),
            "{yaw} {pitch}"
        );
        let mut left = TEMPLATE;
        left[2][0] -= 12.0;
        assert_eq!(face(left).pose(), Pose::Left);
        let mut right = TEMPLATE;
        right[2][0] += 12.0;
        assert_eq!(face(right).pose(), Pose::Right);
        let mut up = TEMPLATE;
        up[2][1] -= 10.0;
        assert_eq!(face(up).pose(), Pose::Up);
        let mut down = TEMPLATE;
        down[2][1] += 16.0;
        assert_eq!(face(down).pose(), Pose::Down);
        // A tilted head is still straight.
        let (c, s) = (20f32.to_radians().cos(), 20f32.to_radians().sin());
        let tilted = TEMPLATE.map(|p| [c * p[0] - s * p[1], s * p[0] + c * p[1]]);
        assert_eq!(face(tilted).pose(), Pose::Straight);
    }

    #[test]
    fn decoding_keeps_the_best_of_overlapping_faces() {
        let anchors = vec![
            [0.5, 0.5, 0.1, 0.1],
            [0.5, 0.5, 0.1, 0.1],
            [0.1, 0.1, 0.05, 0.05],
        ];
        let loc = vec![0.0; 12];
        let conf = vec![0.1, 0.9, 0.3, 0.7, 0.2, 0.8];
        let lms = vec![0.0; 30];
        // The picture was shrunk by half to fit.
        let f = decode_faces(&loc, &conf, &lms, &anchors, 640, 0.5, 0.6);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].score, 0.9);
        let b = f[0].bbox;
        assert!(
            (b[0] - 576.0).abs() < 1e-3 && (b[2] - 704.0).abs() < 1e-3,
            "{b:?}"
        );
        assert_eq!(f[0].landmarks[0], [640.0, 640.0]);
    }

    #[test]
    fn letterbox_pads_with_black() {
        let pic = Picture {
            width: 4,
            height: 2,
            rgb: vec![255; 4 * 2 * 3],
            wall_us: 0,
        };
        let mut out = vec![0.0; 3 * 8 * 8];
        let scale = letterbox(&pic, 8, &mut out);
        assert_eq!(scale, 2.0);
        // Top left is the picture (white), bottom rows are padding.
        assert_eq!(out[0], 255.0 - 104.0);
        assert_eq!(out[7 * 8], -104.0);
    }

    #[test]
    fn sharp_beats_flat() {
        let flat = vec![128u8; CROP * CROP * 3];
        let mut checks = flat.clone();
        for (i, px) in checks.chunks_exact_mut(3).enumerate() {
            let v = if (i % CROP + i / CROP) % 2 == 0 {
                0
            } else {
                255
            };
            px.fill(v);
        }
        assert_eq!(sharpness(&flat), 0.0);
        assert!(sharpness(&checks) > 1000.0);
    }
}
