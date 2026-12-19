//! Wake-word spotting ("Hi Argus") with a streaming model trained by
//! [livekit-wakeword](https://github.com/livekit/livekit-wakeword)
//! (Apache-2.0; this follows its `stream.rs`).
//!
//! The model takes one 80 ms frame at a time (`chunk`, 1280 samples of
//! 16 kHz mono, -1..1) plus its own state tensors, and gives back a `score`
//! (0..1) and the next state (`<name>_out` for each state input). State
//! starts at zeros and is warmed with 25 frames of silence.

use std::borrow::Cow;
use std::path::Path;

use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, TensorElementType, ValueType};

use crate::model::ModelError;

/// Samples per second the model expects.
pub const SAMPLE_RATE: usize = 16_000;
/// Samples in one model step (80 ms).
pub const FRAME: usize = 1280;
const WARMUP_FRAMES: usize = 25;
const CHUNK: &str = "chunk";
const SCORE: &str = "score";

/// Loads a model file into memory once; [`Spotter`]s are made from it.
pub fn open_bytes(path: &Path) -> Result<Vec<u8>, ModelError> {
    let bytes =
        std::fs::read(path).map_err(|e| ModelError::Ort(format!("{}: {e}", path.display())))?;
    // Fail now, not on the first listener, if it isn't a streaming model.
    Spotter::new(&bytes)?;
    Ok(bytes)
}

/// One listener's wake-word model and its running state.
pub struct Spotter {
    session: Session,
    /// The state inputs, in the model's input order (without `chunk`).
    names: Vec<String>,
    state: Vec<DynValue>,
    warm: Vec<DynValue>,
    pending: Vec<f32>,
}

fn zeros(ty: TensorElementType, dims: &[i64]) -> Option<DynValue> {
    let shape: Vec<i64> = dims.to_vec();
    let n: usize = dims.iter().map(|&d| d.max(0) as usize).product();
    match ty {
        TensorElementType::Float32 => Tensor::from_array((shape, vec![0f32; n]))
            .ok()
            .map(|t| t.into_dyn()),
        TensorElementType::Int64 => Tensor::from_array((shape, vec![0i64; n]))
            .ok()
            .map(|t| t.into_dyn()),
        _ => None,
    }
}

fn copy(v: &DynValue) -> Result<DynValue, ModelError> {
    if let Ok((shape, data)) = v.try_extract_tensor::<f32>() {
        let shape: Vec<i64> = shape.iter().copied().collect();
        return Ok(Tensor::from_array((shape, data.to_vec()))?.into_dyn());
    }
    let (shape, data) = v.try_extract_tensor::<i64>()?;
    let shape: Vec<i64> = shape.iter().copied().collect();
    Ok(Tensor::from_array((shape, data.to_vec()))?.into_dyn())
}

impl Spotter {
    /// A fresh listener from a model's bytes (see [`open_bytes`]).
    pub fn new(model: &[u8]) -> Result<Self, ModelError> {
        let env = crate::model::environment()?;
        let session = Session::builder(env)?
            .with_intra_threads(1)?
            .commit_from_memory(model)?;
        let not_streaming =
            || ModelError::Shape("inputs", "not a livekit-wakeword streaming model".into());
        if !session.inputs().iter().any(|i| i.name() == CHUNK) {
            return Err(not_streaming());
        }
        let mut names = Vec::new();
        let mut state = Vec::new();
        for input in session.inputs().iter().filter(|i| i.name() != CHUNK) {
            let ValueType::Tensor { ty, shape, .. } = input.dtype() else {
                return Err(not_streaming());
            };
            if shape.iter().any(|&d| d < 0) {
                return Err(not_streaming());
            }
            state.push(zeros(*ty, shape).ok_or_else(not_streaming)?);
            names.push(input.name().to_owned());
        }
        let outputs: Vec<String> = session
            .outputs()
            .iter()
            .map(|o| o.name().to_owned())
            .collect();
        if !outputs.iter().any(|o| o == SCORE)
            || !names
                .iter()
                .all(|n| outputs.iter().any(|o| *o == format!("{n}_out")))
        {
            return Err(not_streaming());
        }
        let mut s = Spotter {
            session,
            names,
            state,
            warm: Vec::new(),
            pending: Vec::new(),
        };
        let silence = [0f32; FRAME];
        for _ in 0..WARMUP_FRAMES {
            s.step(&silence)?;
        }
        s.warm = s.state.iter().map(copy).collect::<Result<_, _>>()?;
        Ok(s)
    }

    /// Back to just after warm-up (after a detection, so it doesn't fire
    /// twice on the same words).
    pub fn reset(&mut self) -> Result<(), ModelError> {
        self.state = self.warm.iter().map(copy).collect::<Result<_, _>>()?;
        self.pending.clear();
        Ok(())
    }

    /// Feeds 16 kHz mono PCM; returns the best score of the whole frames it
    /// completed, if any.
    pub fn feed(&mut self, pcm: &[i16]) -> Result<Option<f32>, ModelError> {
        self.pending.extend(pcm.iter().map(|&x| x as f32 / 32768.0));
        let mut best: Option<f32> = None;
        let mut at = 0;
        while at + FRAME <= self.pending.len() {
            let frame: [f32; FRAME] = self.pending[at..at + FRAME].try_into().expect("one frame");
            let s = self.step(&frame)?;
            best = Some(best.map_or(s, |b| b.max(s)));
            at += FRAME;
        }
        self.pending.drain(..at);
        Ok(best)
    }

    fn step(&mut self, frame: &[f32; FRAME]) -> Result<f32, ModelError> {
        let chunk = Tensor::from_array(([1i64, FRAME as i64], frame.to_vec()))?;
        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
            Vec::with_capacity(self.names.len() + 1);
        inputs.push((Cow::Borrowed(CHUNK), chunk.into()));
        for (name, value) in self.names.iter().zip(&self.state) {
            inputs.push((Cow::Borrowed(name.as_str()), value.into()));
        }
        let mut out = self.session.run(inputs)?;
        let score = out
            .get(SCORE)
            .ok_or_else(|| ModelError::Shape("outputs", "no score".into()))?
            .try_extract_tensor::<f32>()?
            .1
            .first()
            .copied()
            .unwrap_or(0.0);
        let mut next = Vec::with_capacity(self.names.len());
        for name in &self.names {
            let key = format!("{name}_out");
            next.push(
                out.remove(key.as_str())
                    .ok_or_else(|| ModelError::Shape("outputs", key.clone()))?,
            );
        }
        drop(out);
        self.state = next;
        Ok(score)
    }
}
