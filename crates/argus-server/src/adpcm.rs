//! IMA (DVI) ADPCM, the format Reolink speakers take: 4 bits a sample,
//! in blocks that each start with a 4-byte header (a sample as an i16,
//! the step index, a zero) and then two samples a byte, the first in the
//! **high** nibble (DVI-4, RFC 3551; what the Reolink app sends).
//!
//! The stream is continuous: each block's header holds the encoder's
//! running state (the last sample it reconstructed, and its step index),
//! and the block's codes carry on from there with the next input samples.
//! A decoder that trusts the header and one that carries its own state
//! both follow it without a jump. Re-seeding every block from the input
//! made the Video Doorbell PoE click 16 times a second, and low nibble
//! first played every pair of samples swapped (both found by others on
//! this model: reolink_aio PR 219, advanced-reolink-card issue 13).

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

const INDEX_STEP: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

#[derive(Default, Clone)]
pub struct Encoder {
    predictor: i32,
    index: i32,
}

impl Encoder {
    fn nibble(&mut self, sample: i16) -> u8 {
        let step = STEPS[self.index as usize];
        let mut diff = sample as i32 - self.predictor;
        let mut code = 0u8;
        if diff < 0 {
            code = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            code |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= step >> 1 {
            code |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= step >> 2 {
            code |= 1;
            delta += step >> 2;
        }
        self.predictor = if code & 8 != 0 {
            self.predictor - delta
        } else {
            self.predictor + delta
        }
        .clamp(-32768, 32767);
        self.index = (self.index + INDEX_STEP[code as usize]).clamp(0, 88);
        code
    }

    /// One block of `2 * bytes` new samples (shorter input is padded
    /// with silence). The header repeats the last sample reconstructed.
    pub fn block(&mut self, samples: &[i16], bytes: usize) -> Vec<u8> {
        let n = bytes * 2;
        let head = self.predictor.clamp(-32768, 32767) as i16;
        let mut out = Vec::with_capacity(4 + bytes);
        out.extend_from_slice(&head.to_le_bytes());
        out.push(self.index as u8);
        out.push(0);
        let rest = (0..n).map(|i| samples.get(i).copied().unwrap_or(0));
        let mut lo: Option<u8> = None;
        for s in rest {
            let c = self.nibble(s);
            match lo.take() {
                None => lo = Some(c),
                Some(hi) => out.push((hi << 4) | c),
            }
        }
        out
    }
}

/// Decodes one block (for tests and for checking what was sent).
pub fn decode_block(block: &[u8]) -> Vec<i16> {
    if block.len() < 4 {
        return Vec::new();
    }
    let mut pred = i16::from_le_bytes([block[0], block[1]]) as i32;
    let mut index = (block[2] as i32).clamp(0, 88);
    let mut out = vec![pred as i16];
    for &b in &block[4..] {
        for code in [b >> 4, b & 0x0f] {
            let step = STEPS[index as usize];
            let mut delta = step >> 3;
            if code & 4 != 0 {
                delta += step;
            }
            if code & 2 != 0 {
                delta += step >> 1;
            }
            if code & 1 != 0 {
                delta += step >> 2;
            }
            pred = if code & 8 != 0 {
                pred - delta
            } else {
                pred + delta
            }
            .clamp(-32768, 32767);
            index = (index + INDEX_STEP[code as usize]).clamp(0, 88);
            out.push(pred as i16);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_survives_the_round_trip() {
        let tone: Vec<i16> = (0..2048)
            .map(|i| ((i as f32 * 0.05).sin() * 10_000.0) as i16)
            .collect();
        let mut e = Encoder::default();
        // Warm the step size up, as a real stream would.
        e.block(&tone[..1024], 512);
        let b = e.block(&tone[1024..], 512);
        assert_eq!(b.len(), 516);
        let d = decode_block(&b);
        assert_eq!(d.len(), 1025);
        let err: f64 = tone[1024..]
            .iter()
            .zip(&d[1..])
            .map(|(a, b)| (*a as f64 - *b as f64).powi(2))
            .sum::<f64>()
            / 1024.0;
        assert!(err.sqrt() < 600.0, "rms error {}", err.sqrt());
    }

    #[test]
    fn the_first_sample_is_the_high_nibble() {
        // From silence: a big step up then a big step down.
        let mut e = Encoder::default();
        let b = e.block(&[30_000, -30_000], 1);
        assert_eq!(b.len(), 5);
        assert_eq!(
            b[4] >> 4 & 8,
            0,
            "the first code (up) is in the high nibble"
        );
        assert_eq!(b[4] & 8, 8, "the second code (down) is in the low nibble");
    }

    #[test]
    fn blocks_join_without_a_click() {
        // A 523 Hz tone through many blocks. Decoded as one stream (each
        // block's header sample is a repeat), it follows the tone across
        // every edge; and the header always holds where the last block
        // left off, so a decoder that trusts it doesn't jump either.
        let per = 1024;
        let tone: Vec<i16> = (0..per * 12)
            .map(|i| {
                ((i as f32 * 2.0 * std::f32::consts::PI * 523.0 / 16_000.0).sin() * 8_000.0) as i16
            })
            .collect();
        let mut e = Encoder::default();
        let mut out: Vec<i16> = Vec::new();
        let mut last: Option<i16> = None;
        for c in tone.chunks(per) {
            let b = e.block(c, 512);
            let d = decode_block(&b);
            assert_eq!(d.len(), per + 1);
            if let Some(l) = last {
                assert_eq!(d[0], l, "the header carries on from the last block");
            }
            last = d.last().copied();
            out.extend(&d[1..]);
        }
        let err: Vec<f64> = tone
            .iter()
            .zip(&out)
            .map(|(a, b)| (*a as f64 - *b as f64).abs())
            .collect();
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        let (mut edge, mut middle) = (Vec::new(), Vec::new());
        for (i, e) in err.iter().enumerate().skip(per) {
            if i % per < 8 {
                edge.push(*e)
            } else {
                middle.push(*e)
            }
        }
        assert!(
            mean(&edge) < mean(&middle) * 1.5,
            "edge {} vs middle {}",
            mean(&edge),
            mean(&middle)
        );
    }

    #[test]
    fn short_input_is_padded() {
        let mut e = Encoder::default();
        assert_eq!(e.block(&[100, 200], 8).len(), 12);
    }
}
