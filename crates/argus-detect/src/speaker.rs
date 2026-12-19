//! Telling voices apart: a "voiceprint" of a few seconds of speech.
//!
//! The model is CAM++ trained on VoxCeleb by
//! [3D-Speaker](https://github.com/modelscope/3D-Speaker) (Apache-2.0), as
//! exported to ONNX by sherpa-onnx. It takes Kaldi-style log mel
//! filterbanks (80 bins, 25 ms frames every 10 ms, mean removed over time)
//! and gives back 512 numbers; two clips of the same voice point the same
//! way (cosine similarity ~0.7 for 2 s of speech, under ~0.2 for someone
//! else).
//!
//! [`fbank`] is a plain port of Kaldi's `compute-fbank-feats` with its
//! defaults (and no dither), which is what the model was trained on.

use std::path::Path;

use ort::session::Session;
use ort::value::Tensor;

use crate::face::normalise;
use crate::model::{Device, ModelError, open_session};

/// Samples per second the model expects.
pub const SAMPLE_RATE: usize = 16_000;
/// Numbers in a voiceprint.
pub const EMBEDDING: usize = 512;
/// Mel bins per frame.
pub const MELS: usize = 80;
/// Samples per frame (25 ms) and between frames (10 ms).
const FRAME: usize = 400;
const SHIFT: usize = 160;
const FFT: usize = 512;
const PREEMPH: f64 = 0.97;
const LOW_HZ: f64 = 20.0;

fn mel(hz: f64) -> f64 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

/// Kaldi's triangular mel filters over the FFT bins (`MELS` x `FFT/2+1`).
fn mel_banks() -> Vec<Vec<f64>> {
    let (lo, hi) = (mel(LOW_HZ), mel(SAMPLE_RATE as f64 / 2.0));
    let step = (hi - lo) / (MELS + 1) as f64;
    let bins: Vec<f64> = (0..FFT / 2)
        .map(|i| mel(i as f64 * SAMPLE_RATE as f64 / FFT as f64))
        .collect();
    (0..MELS)
        .map(|m| {
            let (l, c, r) = (
                lo + m as f64 * step,
                lo + (m + 1) as f64 * step,
                lo + (m + 2) as f64 * step,
            );
            let mut row = vec![0.0; FFT / 2 + 1];
            for (i, &b) in bins.iter().enumerate() {
                let up = (b - l) / (c - l);
                let down = (r - b) / (r - c);
                row[i] = up.min(down).max(0.0);
            }
            row
        })
        .collect()
}

/// In-place radix-2 FFT of `re`/`im` (length a power of two).
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * std::f64::consts::PI / len as f64;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (s, c) = (ang * k as f64).sin_cos();
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

/// Log mel filterbanks of 16 kHz samples in -1..1, one row of [`MELS`]
/// per 10 ms (Kaldi's `snip_edges`: only whole frames). The mean over
/// time is not removed (see [`fbank`]).
pub fn log_mels(samples: &[f32]) -> Vec<[f32; MELS]> {
    if samples.len() < FRAME {
        return Vec::new();
    }
    let banks = mel_banks();
    let window: Vec<f64> = (0..FRAME)
        .map(|i| {
            let x = 2.0 * std::f64::consts::PI * i as f64 / (FRAME - 1) as f64;
            (0.5 - 0.5 * x.cos()).powf(0.85)
        })
        .collect();
    let n = 1 + (samples.len() - FRAME) / SHIFT;
    let mut out = Vec::with_capacity(n);
    let (mut re, mut im) = (vec![0.0; FFT], vec![0.0; FFT]);
    for f in 0..n {
        let frame = &samples[f * SHIFT..f * SHIFT + FRAME];
        let mean = frame.iter().map(|&x| x as f64).sum::<f64>() / FRAME as f64;
        re.iter_mut().for_each(|x| *x = 0.0);
        im.iter_mut().for_each(|x| *x = 0.0);
        for (i, &x) in frame.iter().enumerate() {
            re[i] = x as f64 - mean;
        }
        // Pre-emphasis, last sample first (Kaldi keeps x[0] - k*x[0]).
        for i in (1..FRAME).rev() {
            re[i] -= PREEMPH * re[i - 1];
        }
        re[0] -= PREEMPH * re[0];
        for (x, w) in re.iter_mut().zip(&window) {
            *x *= w;
        }
        fft(&mut re, &mut im);
        let power: Vec<f64> = (0..=FFT / 2)
            .map(|k| re[k] * re[k] + im[k] * im[k])
            .collect();
        let mut row = [0f32; MELS];
        for (m, bank) in banks.iter().enumerate() {
            let e: f64 = bank.iter().zip(&power).map(|(a, b)| a * b).sum();
            row[m] = e.max(f32::EPSILON as f64).ln() as f32;
        }
        out.push(row);
    }
    out
}

/// The model's input: [`log_mels`] with the mean over time removed.
pub fn fbank(samples: &[f32]) -> Vec<[f32; MELS]> {
    let mut rows = log_mels(samples);
    if rows.is_empty() {
        return rows;
    }
    let mut mean = [0f64; MELS];
    for r in &rows {
        for (m, v) in r.iter().enumerate() {
            mean[m] += *v as f64;
        }
    }
    let n = rows.len() as f64;
    for r in &mut rows {
        for (m, v) in r.iter_mut().enumerate() {
            *v -= (mean[m] / n) as f32;
        }
    }
    rows
}

/// 16-bit samples to -1..1.
pub fn from_s16(pcm: &[i16]) -> Vec<f32> {
    pcm.iter().map(|&s| s as f32 / 32768.0).collect()
}

/// The voiceprint model.
pub struct SpeakerModel {
    session: Session,
    input_name: String,
}

impl SpeakerModel {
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
        })
    }

    /// The voiceprint of 16 kHz samples (-1..1), L2-normalised. Needs at
    /// least a quarter of a second.
    pub fn embed(&mut self, samples: &[f32]) -> Result<Vec<f32>, ModelError> {
        let rows = fbank(samples);
        if rows.len() < 25 {
            return Err(ModelError::Shape("input", "under 0.25 s of audio".into()));
        }
        let flat: Vec<f32> = rows.iter().flat_map(|r| r.iter().copied()).collect();
        let tensor = Tensor::from_array(([1i64, rows.len() as i64, MELS as i64], flat))?;
        let r = self
            .session
            .run(ort::inputs![self.input_name.as_str() => tensor])?;
        let (_, v) = r[0].try_extract_tensor::<f32>()?;
        if v.len() != EMBEDDING {
            return Err(ModelError::Shape("output", format!("{} values", v.len())));
        }
        let mut v = v.to_vec();
        normalise(&mut v);
        Ok(v)
    }
}

/// Loudness of a stretch of samples (-1..1): root mean square.
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|x| x * x).sum::<f32>() / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tones(n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + 0.25 * (2.0 * std::f32::consts::PI * 1234.0 * t).sin()
            })
            .collect()
    }

    #[test]
    fn filterbanks_match_kaldi() {
        // From a NumPy port of Kaldi's fbank (checked against the model:
        // same voice 0.7-0.85, others under 0.2, on LibriSpeech clips).
        let rows = log_mels(&tones(1600));
        assert_eq!(rows.len(), 8);
        let want = [(0, -12.0024), (10, -4.5699), (40, -11.4682), (79, -15.9424)];
        for (m, v) in want {
            assert!(
                (rows[0][m] - v).abs() < 1e-3,
                "bin {m}: {} vs {v}",
                rows[0][m]
            );
        }
    }

    #[test]
    fn short_audio_gives_nothing_and_means_are_removed() {
        assert!(fbank(&tones(399)).is_empty());
        let rows = fbank(&tones(16_000));
        assert_eq!(rows.len(), 98);
        let mean: f32 = rows.iter().map(|r| r[5]).sum::<f32>() / rows.len() as f32;
        assert!(mean.abs() < 1e-4);
        assert!((rms(&[0.5, -0.5]) - 0.5).abs() < 1e-6);
    }
}
