//! Sound at the front door: the doorbell's microphone in, its speaker out,
//! and Argus's own voice taken back out of the microphone.
//!
//! * [`AacDecoder`] turns the doorbell's AAC (from its FLV stream) into
//!   samples.
//! * [`Resampler`] moves audio between 16 kHz (the doorbell) and 24 kHz
//!   (OpenAI's Realtime API).
//! * [`Speaker`] streams 16 kHz audio to the doorbell's speaker over
//!   [`crate::baichuan`], paced to real time so the doorbell never has more
//!   than [`LEAD`] queued, and reports every sample it played, with when,
//!   so the echo canceller has the exact reference.
//! * [`Canceller`] lines that reference up with the microphone (measuring
//!   the delay itself, see [`estimate_delay`]) and runs WebRTC's AEC3 echo
//!   canceller (the `aec3` crate) over it.
//! * [`Gate`] decides whether the visitor is really talking over Argus:
//!   sustained speech clearly louder than the echo left after cancelling.
//!
//! All audio here is mono f32 in -1..1 unless it says i16.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use argus_media::AudioConfig;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use crate::adpcm;
use crate::baichuan::{AudioFormat, Conn};

/// The doorbell's rate, and the rate the echo canceller runs at.
pub const RATE: u32 = 16_000;
/// Samples in 10 ms at [`RATE`]: AEC3's frame.
pub const FRAME: usize = (RATE / 100) as usize;
/// How far ahead of real time the speaker is fed.
pub const LEAD: Duration = Duration::from_millis(160);
/// Mid-reply, how low the doorbell's buffer may run while Argus waits for
/// more audio before it sends what it has.
const FLOOR_US: i64 = 30_000;
/// How long a reply's audio may sit waiting to fill a block, or to build
/// up at the start of a reply.
const HOLD_US: i64 = 150_000;
/// Blocks to have in hand before a reply starts playing, so OpenAI's
/// uneven delivery doesn't leave holes in the speech.
const PREBUFFER_BLOCKS: usize = 3;

/// What the speaker sends next, when a block is due.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// A whole block of audio.
    Audio,
    /// What's queued (less than a block), padded with silence: the end of
    /// a reply.
    Padded,
    /// A block of silence: idle, or building up the start of a reply.
    Silence,
    /// Nothing yet: more of the reply is probably on its way, and the
    /// doorbell has enough to play meanwhile.
    Wait,
}

/// `queued`: samples in hand; `speaking`: the last block was audio;
/// `ahead_us`: how much the doorbell still has to play; `since_us`: how
/// long since audio last arrived.
fn next(queued: usize, per_block: usize, speaking: bool, ahead_us: i64, since_us: i64) -> Next {
    let can_wait = ahead_us > FLOOR_US && since_us < HOLD_US;
    if speaking {
        if queued >= per_block {
            Next::Audio
        } else if can_wait {
            Next::Wait
        } else if queued > 0 {
            Next::Padded
        } else {
            Next::Silence
        }
    } else if queued == 0 {
        Next::Silence
    } else if queued >= per_block * PREBUFFER_BLOCKS || since_us >= HOLD_US {
        if queued >= per_block {
            Next::Audio
        } else {
            Next::Padded
        }
    } else {
        // Starting a reply: keep the doorbell fed with silence meanwhile.
        Next::Silence
    }
}

pub fn now_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

// ---------------------------------------------------------------- AAC in

/// AAC-LC frames to samples, mixed down to mono.
pub struct AacDecoder {
    dec: symphonia::default::codecs::AacDecoder,
    pub rate: u32,
}

/// An AudioSpecificConfig for AAC-LC.
fn asc(rate: u32, channels: u16) -> Vec<u8> {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let idx = RATES.iter().position(|r| *r == rate).unwrap_or(8) as u16;
    let v: u16 = (2 << 11) | (idx << 7) | ((channels & 0xf) << 3);
    v.to_be_bytes().to_vec()
}

impl AacDecoder {
    pub fn new(cfg: &AudioConfig) -> Result<Self> {
        use symphonia::core::audio::Channels;
        use symphonia::core::codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder, DecoderOptions};
        let mut p = CodecParameters::new();
        let chans = if cfg.channels >= 2 {
            Channels::FRONT_LEFT | Channels::FRONT_RIGHT
        } else {
            Channels::FRONT_LEFT
        };
        p.for_codec(CODEC_TYPE_AAC)
            .with_sample_rate(cfg.sample_rate)
            .with_channels(chans)
            .with_extra_data(asc(cfg.sample_rate, cfg.channels).into_boxed_slice());
        let dec = symphonia::default::codecs::AacDecoder::try_new(&p, &DecoderOptions::default())
            .context("starting the AAC decoder")?;
        Ok(AacDecoder {
            dec,
            rate: cfg.sample_rate,
        })
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<f32>> {
        use symphonia::core::audio::{AudioBufferRef, Signal};
        use symphonia::core::codecs::Decoder;
        use symphonia::core::formats::Packet;
        let pkt = Packet::new_from_slice(0, 0, 0, data);
        let buf = self.dec.decode(&pkt).context("decoding AAC")?;
        let AudioBufferRef::F32(b) = buf else {
            anyhow::bail!("the AAC decoder gave an unexpected sample format");
        };
        let chans = b.spec().channels.count().max(1);
        let n = b.frames();
        let mut out = vec![0f32; n];
        for c in 0..chans {
            for (o, s) in out.iter_mut().zip(b.chan(c)) {
                *o += s / chans as f32;
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- resampling

/// A streaming resampler: a low-pass when going down (so 24 kHz speech
/// doesn't fold over at 16 kHz), then linear interpolation. Plenty for
/// speech.
pub struct Resampler {
    step: f64,
    pos: f64,
    prev: f32,
    taps: Vec<f32>,
    hist: VecDeque<f32>,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        let taps = if to < from {
            lowpass(0.45 * to as f32 / from as f32, 31)
        } else {
            vec![1.0]
        };
        Resampler {
            step: from as f64 / to as f64,
            pos: 0.0,
            prev: 0.0,
            hist: VecDeque::from(vec![0.0; taps.len()]),
            taps,
        }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity((input.len() as f64 / self.step) as usize + 2);
        for &x in input {
            self.hist.pop_front();
            self.hist.push_back(x);
            let y: f32 = self.hist.iter().zip(&self.taps).map(|(h, t)| h * t).sum();
            // Output samples between prev (at -1) and y (at 0).
            while self.pos < 1.0 {
                out.push(self.prev + (y - self.prev) * self.pos as f32);
                self.pos += self.step;
            }
            self.pos -= 1.0;
            self.prev = y;
        }
        out
    }
}

/// A windowed-sinc low-pass; `cutoff` is a fraction of the sample rate.
fn lowpass(cutoff: f32, n: usize) -> Vec<f32> {
    let m = (n - 1) as f32 / 2.0;
    let mut t: Vec<f32> = (0..n)
        .map(|i| {
            let x = i as f32 - m;
            let sinc = if x == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * std::f32::consts::PI * cutoff * x).sin() / (std::f32::consts::PI * x)
            };
            let w = 0.54 - 0.46 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos();
            sinc * w
        })
        .collect();
    let sum: f32 = t.iter().sum();
    t.iter_mut().for_each(|v| *v /= sum);
    t
}

pub fn to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0) as i16
}

pub fn from_i16(x: i16) -> f32 {
    x as f32 / 32768.0
}

/// Power in dB (full scale = 0) of a block of samples.
pub fn db(x: &[f32]) -> f32 {
    if x.is_empty() {
        return -120.0;
    }
    let p = x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32;
    10.0 * (p + 1e-12).log10()
}

// ---------------------------------------------------------------- what was played

/// Everything the speaker played in the last little while, on the wall
/// clock: the echo canceller's reference.
#[derive(Default)]
pub struct Played {
    /// Wall time (µs) of `samples[0]`; None before anything was played.
    start_us: Option<i64>,
    samples: VecDeque<f32>,
}

/// How much reference to keep: longer than any echo delay.
const KEEP_US: i64 = 6_000_000;

impl Played {
    /// Adds `samples` that start playing at `at_us`. A gap since the last
    /// ones is silence.
    pub fn push(&mut self, at_us: i64, samples: &[f32]) {
        let start = *self.start_us.get_or_insert(at_us);
        let end = start + self.samples.len() as i64 * 1_000_000 / RATE as i64;
        if at_us > end {
            let gap = ((at_us - end) * RATE as i64 / 1_000_000) as usize;
            self.samples.extend(std::iter::repeat_n(0.0, gap));
        }
        self.samples.extend(samples.iter().copied());
        // Forget the old.
        let max = (KEEP_US * RATE as i64 / 1_000_000) as usize;
        if self.samples.len() > max {
            let drop = self.samples.len() - max;
            self.samples.drain(..drop);
            self.start_us = Some(start + drop as i64 * 1_000_000 / RATE as i64);
        }
    }

    /// `n` samples from `at_us` on (silence where nothing was playing).
    pub fn get(&self, at_us: i64, n: usize) -> Vec<f32> {
        let Some(start) = self.start_us else {
            return vec![0.0; n];
        };
        let first = (at_us - start) * RATE as i64 / 1_000_000;
        (0..n as i64)
            .map(|i| {
                let k = first + i;
                if k < 0 {
                    0.0
                } else {
                    self.samples.get(k as usize).copied().unwrap_or(0.0)
                }
            })
            .collect()
    }

    /// Whether anything louder than `floor_db` played around `at_us`
    /// (± 20 ms).
    pub fn active(&self, at_us: i64, floor_db: f32) -> bool {
        db(&self.get(at_us - 20_000, FRAME * 4)) > floor_db
    }
}

pub type SharedPlayed = Arc<Mutex<Played>>;

// ---------------------------------------------------------------- speaker

enum SpeakerCmd {
    Audio(Vec<f32>),
    /// Throw away everything not yet sent.
    Stop,
}

/// What the speaker is doing, for whoever needs to know.
#[derive(Clone, Debug, Default)]
pub struct SpeakerState {
    /// Samples queued and not yet sent.
    pub queued: usize,
    /// Samples handed to the doorbell since the start.
    pub sent: u64,
    /// Of those, samples of real audio (not the silence that keeps the
    /// doorbell fed between and inside replies).
    pub audio_sent: u64,
    /// When the last of those ends, wall µs.
    pub sent_until_us: i64,
    pub error: Option<String>,
}

/// The doorbell's speaker, open for the length of a call.
pub struct Speaker {
    tx: mpsc::UnboundedSender<SpeakerCmd>,
    state: watch::Receiver<SpeakerState>,
    task: tokio::task::JoinHandle<()>,
}

impl Speaker {
    /// Opens the speaker on an already logged-in connection. Silence is
    /// sent when there's nothing to say, so the stream (and the echo
    /// reference) never has holes.
    pub async fn open(mut conn: Conn, played: SharedPlayed) -> Result<Speaker> {
        let format = conn.talk_ability().await?;
        anyhow::ensure!(
            format.audio_type == "adpcm" && format.sample_rate == RATE,
            "the doorbell wants {} at {} Hz, which Argus can't make",
            format.audio_type,
            format.sample_rate
        );
        conn.talk_start(&format).await?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(SpeakerState {
            sent_until_us: now_us(),
            ..Default::default()
        });
        let task = tokio::spawn(async move {
            let r = run_speaker(&mut conn, &format, &mut rx, &state_tx, played).await;
            if let Err(e) = &r {
                warn!("doorbell speaker: {e:#}");
                state_tx.send_modify(|s| s.error = Some(format!("{e:#}")));
            }
            if let Err(e) = conn.talk_stop().await {
                debug!("doorbell speaker: closing: {e:#}");
            }
        });
        Ok(Speaker { tx, state, task })
    }

    /// Queues 16 kHz audio.
    pub fn say(&self, samples: Vec<f32>) {
        let _ = self.tx.send(SpeakerCmd::Audio(samples));
    }

    /// Drops what's queued; the doorbell stops within [`LEAD`].
    pub fn stop(&self) {
        let _ = self.tx.send(SpeakerCmd::Stop);
    }

    pub fn state(&self) -> SpeakerState {
        self.state.borrow().clone()
    }

    /// Whether anything is still queued or playing.
    pub fn busy(&self) -> bool {
        let s = self.state();
        s.queued > 0 || s.sent_until_us > now_us()
    }

    /// Waits until everything queued has played (or `max` passes).
    pub async fn drain(&self, max: Duration) {
        let end = tokio::time::Instant::now() + max;
        while self.busy() && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Closes the speaker (after what's queued has been sent).
    pub async fn close(self) {
        drop(self.tx);
        let _ = tokio::time::timeout(Duration::from_secs(30), self.task).await;
    }
}

async fn run_speaker(
    conn: &mut Conn,
    format: &AudioFormat,
    rx: &mut mpsc::UnboundedReceiver<SpeakerCmd>,
    state: &watch::Sender<SpeakerState>,
    played: SharedPlayed,
) -> Result<()> {
    let per_block = format.block_samples();
    let block_us = per_block as i64 * 1_000_000 / RATE as i64;
    let mut enc = adpcm::Encoder::default();
    let mut queue: VecDeque<f32> = VecDeque::new();
    let mut open = true;
    let mut speaking = false;
    let mut audio_at = now_us();
    // When the audio sent so far finishes playing.
    let mut until = now_us();
    loop {
        // Take whatever has arrived.
        loop {
            match rx.try_recv() {
                Ok(SpeakerCmd::Audio(s)) => {
                    queue.extend(s);
                    audio_at = now_us();
                }
                Ok(SpeakerCmd::Stop) => {
                    queue.clear();
                    speaking = false;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    open = false;
                    break;
                }
            }
        }
        let now = now_us();
        if !open && queue.is_empty() {
            // Let the last of it play before the talk session closes.
            let left = (until - now).max(0) as u64;
            tokio::time::sleep(Duration::from_micros(left) + Duration::from_millis(100)).await;
            return Ok(());
        }
        if until < now {
            until = now; // fell behind (or was idle): start from now
        }
        let mut wait_us = (until - now - LEAD.as_micros() as i64).max(1000);
        if until - now < LEAD.as_micros() as i64 {
            let what = if open {
                next(
                    queue.len(),
                    per_block,
                    speaking,
                    until - now,
                    now - audio_at,
                )
            } else if queue.is_empty() {
                Next::Silence
            } else {
                Next::Padded // closing: play out what's left
            };
            let n = match what {
                Next::Audio => per_block,
                Next::Padded => queue.len().min(per_block),
                Next::Silence => 0,
                Next::Wait => usize::MAX,
            };
            if n != usize::MAX {
                speaking = n > 0;
                let mut block: Vec<f32> = queue.drain(..n).collect();
                block.resize(per_block, 0.0);
                let pcm: Vec<i16> = block.iter().map(|s| to_i16(*s)).collect();
                let bytes = enc.block(&pcm, format.block_bytes());
                conn.talk_send(&[bytes]).await?;
                played.lock().unwrap().push(until, &block);
                until += block_us;
                state.send_modify(|s| {
                    s.sent += per_block as u64;
                    s.audio_sent += n as u64;
                    s.sent_until_us = until;
                    s.queued = queue.len();
                });
                continue;
            }
            // Waiting for more of the reply: look again shortly.
            wait_us = 5_000;
        }
        state.send_modify(|s| s.queued = queue.len());
        // Sleep until the next block is due, or new audio arrives.
        tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(SpeakerCmd::Audio(s)) => {
                    queue.extend(s);
                    audio_at = now_us();
                }
                Some(SpeakerCmd::Stop) => {
                    queue.clear();
                    speaking = false;
                }
                None => open = false,
            },
            _ = tokio::time::sleep(Duration::from_micros(wait_us as u64)) => {}
        }
    }
}

// ---------------------------------------------------------------- delay

/// The delay (µs) from playing to hearing it in the mic, found by matching
/// 10 ms loudness envelopes of what was played against what was heard.
/// `mic` is a run of mic samples starting at `mic_start_us`. Searches
/// `0..max_us`; None when nothing loud enough was played or nothing
/// matches well.
pub fn estimate_delay(played: &Played, mic: &[f32], mic_start_us: i64, max_us: i64) -> Option<i64> {
    let frames = mic.len() / FRAME;
    if frames < 50 {
        return None;
    }
    let env = |x: &[f32]| -> Vec<f32> { x.chunks(FRAME).map(|c| db(c).max(-80.0)).collect() };
    let m = env(&mic[..frames * FRAME]);
    let max_lag = (max_us / 10_000) as usize;
    let mut best: Option<(f32, usize)> = None;
    for lag in 0..=max_lag {
        let r = played.get(mic_start_us - lag as i64 * 10_000, frames * FRAME);
        let p = env(&r);
        if p.iter().filter(|v| **v > -50.0).count() < 20 {
            continue;
        }
        let c = correlation(&p, &m);
        // A later lag has to be clearly better: echoes come early.
        if best.is_none_or(|(b, _)| c > b + 0.02) {
            best = Some((c, lag));
        }
    }
    let (c, lag) = best?;
    (c > 0.5).then_some(lag as i64 * 10_000)
}

fn correlation(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len()) as f32;
    let (ma, mb) = (a.iter().sum::<f32>() / n, b.iter().sum::<f32>() / n);
    let (mut num, mut da, mut dbb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        num += (x - ma) * (y - mb);
        da += (x - ma) * (x - ma);
        dbb += (y - mb) * (y - mb);
    }
    if da == 0.0 || dbb == 0.0 {
        return 0.0;
    }
    num / (da * dbb).sqrt()
}

// ---------------------------------------------------------------- echo canceller

/// How the echo canceller is set up (from the greeter's settings).
#[derive(Clone, Debug)]
pub struct EchoSettings {
    /// Run AEC3 at all.
    pub enabled: bool,
    /// The play-to-hear delay, if set by hand (ms); None to measure it.
    pub delay_ms: Option<u32>,
    /// Noise suppression on the cleaned audio.
    pub noise_suppression: bool,
}

/// The mic, cleaned. Runs on its own thread (AEC3's graph isn't `Send`).
pub struct Canceller {
    tx: std::sync::mpsc::Sender<(i64, Vec<f32>)>,
    pub out: mpsc::UnboundedReceiver<Cleaned>,
    pub delay_us: Arc<Mutex<Option<i64>>>,
}

/// 10 ms of cleaned mic.
#[derive(Clone, Debug)]
pub struct Cleaned {
    pub at_us: i64,
    pub samples: Vec<f32>,
    /// dB of the mic before cancelling, of the cleaned audio, and of what
    /// was playing at the time (lined up).
    pub mic_db: f32,
    pub clean_db: f32,
    pub played_db: f32,
}

impl Canceller {
    pub fn start(settings: EchoSettings, played: SharedPlayed) -> Result<Canceller> {
        let (tx, rx) = std::sync::mpsc::channel::<(i64, Vec<f32>)>();
        let (out_tx, out) = mpsc::unbounded_channel();
        let delay_us = Arc::new(Mutex::new(settings.delay_ms.map(|ms| ms as i64 * 1000)));
        let d = delay_us.clone();
        std::thread::Builder::new()
            .name("door-echo".into())
            .spawn(move || {
                if let Err(e) = run_canceller(settings, played, rx, out_tx, d) {
                    warn!("doorbell echo canceller: {e:#}");
                }
            })?;
        Ok(Canceller { tx, out, delay_us })
    }

    pub(crate) fn tx_clone(&self) -> std::sync::mpsc::Sender<(i64, Vec<f32>)> {
        self.tx.clone()
    }

    /// Mic samples (16 kHz) that were heard starting at `at_us`.
    pub fn push(&self, at_us: i64, samples: Vec<f32>) {
        let _ = self.tx.send((at_us, samples));
    }
}

fn run_canceller(
    settings: EchoSettings,
    played: SharedPlayed,
    rx: std::sync::mpsc::Receiver<(i64, Vec<f32>)>,
    out: mpsc::UnboundedSender<Cleaned>,
    delay_us: Arc<Mutex<Option<i64>>>,
) -> Result<()> {
    use aec3::nodes::audio::AudioFormat as AecFormat;
    let fmt = AecFormat::ten_ms(RATE, 1);
    let mut aec = if settings.enabled {
        Some(
            aec3::pipelines::linear::builder(fmt, fmt)
                .enable_noise_suppression(settings.noise_suppression)
                .enable_gain_controller2(false)
                .initial_delay_ms(0)
                .build()
                .map_err(|e| anyhow::anyhow!("starting the echo canceller: {e:?}"))?,
        )
    } else {
        None
    };
    let mut pending: Vec<f32> = Vec::new();
    let mut pending_at = 0i64;
    // Recent mic, to measure the delay from.
    let mut recent: VecDeque<f32> = VecDeque::new();
    let mut recent_at = 0i64;
    let mut measured_at = 0i64;
    let mut out_buf = vec![0f32; FRAME];
    while let Ok((at, samples)) = rx.recv() {
        if pending.is_empty() {
            pending_at = at;
        }
        pending.extend(samples);
        while pending.len() >= FRAME {
            let frame: Vec<f32> = pending.drain(..FRAME).collect();
            let at_us = pending_at;
            pending_at += 10_000;

            // Keep 4 s of mic for measuring the delay.
            if recent.is_empty() {
                recent_at = at_us;
            }
            recent.extend(frame.iter().copied());
            while recent.len() > 4 * RATE as usize {
                recent.drain(..FRAME);
                recent_at += 10_000;
            }
            if settings.delay_ms.is_none() && at_us - measured_at > 1_000_000 {
                measured_at = at_us;
                let mic: Vec<f32> = recent.iter().copied().collect();
                let est = estimate_delay(&played.lock().unwrap(), &mic, recent_at, 2_000_000);
                if let Some(d) = est {
                    let mut cur = delay_us.lock().unwrap();
                    // A jump in the reference throws AEC3 off: start it
                    // afresh. Small drift it follows by itself.
                    if cur.is_none_or(|c| (c - d).abs() > 30_000) {
                        debug!(delay_ms = d / 1000, "doorbell: echo delay");
                        *cur = Some(d);
                        if let Some(a) = &mut aec {
                            a.reset_aec3()
                                .map_err(|e| anyhow::anyhow!("echo canceller: {e:?}"))?;
                        }
                    }
                }
            }
            let delay = delay_us.lock().unwrap().unwrap_or(0);
            let reference = played.lock().unwrap().get(at_us - delay, FRAME);
            let mic_db = db(&frame);
            let played_db = db(&reference);
            let cleaned = match &mut aec {
                Some(a) => {
                    a.handle_render_frame(&reference)
                        .map_err(|e| anyhow::anyhow!("echo canceller: {e:?}"))?;
                    a.process_capture_frame(&frame, &mut out_buf)
                        .map_err(|e| anyhow::anyhow!("echo canceller: {e:?}"))?;
                    out_buf.clone()
                }
                None => frame,
            };
            let c = Cleaned {
                at_us,
                clean_db: db(&cleaned),
                samples: cleaned,
                mic_db,
                played_db,
            };
            if out.send(c).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- the gate

/// Deciding the visitor is talking over Argus.
#[derive(Clone, Debug)]
pub struct GateSettings {
    /// How much louder than the leftover echo speech must be (dB).
    pub margin_db: f32,
    /// For how long (ms).
    pub hold_ms: u32,
    /// Quieter than this is never speech (dB full scale).
    pub floor_db: f32,
}

/// Watches the cleaned mic while Argus talks, for the visitor talking
/// over it.
///
/// Leftover echo follows Argus's own words: loud when it says something
/// loud, quiet in its pauses (and louder still when a small speaker at
/// full volume distorts, which the canceller can't undo). So the gate
/// learns how far the cleaned mic sits from what was playing at the same
/// moment, and counts a moment as the visitor only when the mic is well
/// above what Argus's own voice explains. Until it has heard a second of
/// Argus talking, it never stops Argus.
pub struct Gate {
    s: GateSettings,
    /// clean_db - played_db while Argus played something audible, newest
    /// last.
    excess: VecDeque<f32>,
    loud_ms: u32,
    quiet_ms: u32,
    /// The last frame's threshold, for the logs.
    pub last_threshold_db: f32,
}

/// Frames of Argus talking before the gate may fire (1 s).
const GATE_WARMUP: usize = 100;
/// Frames of history it learns from (3 s).
const GATE_HISTORY: usize = 300;

impl Gate {
    pub fn new(s: GateSettings) -> Self {
        Gate {
            s,
            excess: VecDeque::new(),
            loud_ms: 0,
            quiet_ms: 0,
            last_threshold_db: f32::NAN,
        }
    }

    /// How far the leftover echo sits above what's playing (dB): a high
    /// percentile, so the loud bits of Argus's own echo don't count as
    /// the visitor. None while warming up.
    fn echo_excess(&self) -> Option<f32> {
        if self.excess.len() < GATE_WARMUP {
            return None;
        }
        let mut v: Vec<f32> = self.excess.iter().copied().collect();
        v.sort_by(f32::total_cmp);
        Some(v[v.len() * 8 / 10])
    }

    /// The leftover echo for Argus's typical loudness (dB), for status.
    pub fn residual_db(&self) -> f32 {
        self.echo_excess()
            .map_or(self.s.floor_db, |e| (-20.0 + e).max(self.s.floor_db))
    }

    /// Feeds 10 ms; true when the visitor has been talking over Argus long
    /// enough to stop it.
    pub fn feed(&mut self, c: &Cleaned, talking: bool) -> bool {
        if !talking {
            self.loud_ms = 0;
            self.quiet_ms = 0;
            return false;
        }
        if c.played_db > self.s.floor_db + 10.0 {
            self.excess.push_back(c.clean_db - c.played_db);
            if self.excess.len() > GATE_HISTORY {
                self.excess.pop_front();
            }
        }
        let Some(excess) = self.echo_excess() else {
            self.last_threshold_db = f32::NAN;
            return false;
        };
        let threshold = (c.played_db + excess).max(self.s.floor_db) + self.s.margin_db;
        self.last_threshold_db = threshold;
        if c.clean_db > threshold {
            self.loud_ms += 10;
            self.quiet_ms = 0;
        } else {
            self.quiet_ms += 10;
            // Gaps between syllables don't count against it.
            if self.quiet_ms > 150 {
                self.loud_ms = 0;
            }
        }
        self.loud_ms >= self.s.hold_ms
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn speaker_keeps_speech_whole() {
        use super::{Next, next};
        let b = 1025;
        // Idle: silence.
        assert_eq!(next(0, b, false, 100_000, 1_000_000), Next::Silence);
        // A reply starting: build up a few blocks first, with silence meanwhile.
        assert_eq!(next(b, b, false, 100_000, 10_000), Next::Silence);
        assert_eq!(next(3 * b, b, false, 100_000, 10_000), Next::Audio);
        // A short reply that never fills up still plays.
        assert_eq!(next(500, b, false, 100_000, 200_000), Next::Padded);
        // Mid-reply, short of a block: wait while the doorbell has some left.
        assert_eq!(next(500, b, true, 100_000, 20_000), Next::Wait);
        assert_eq!(next(0, b, true, 100_000, 20_000), Next::Wait);
        // ...but not past the floor, or once the reply has stopped coming.
        assert_eq!(next(500, b, true, 20_000, 20_000), Next::Padded);
        assert_eq!(next(500, b, true, 100_000, 200_000), Next::Padded);
        assert_eq!(next(0, b, true, 100_000, 200_000), Next::Silence);
        assert_eq!(next(2 * b, b, true, 100_000, 20_000), Next::Audio);
    }

    use super::*;

    fn tone(n: usize, f: f32, amp: f32) -> Vec<f32> {
        (0..n)
            .map(|i| (i as f32 * f * 2.0 * std::f32::consts::PI / RATE as f32).sin() * amp)
            .collect()
    }

    #[test]
    fn resamples_lengths() {
        let mut up = Resampler::new(16_000, 24_000);
        assert!((up.process(&vec![0.1; 1600]).len() as i32 - 2400).abs() <= 2);
        let mut down = Resampler::new(24_000, 16_000);
        let y = down.process(&tone(2400, 1000.0, 0.5));
        assert!((y.len() as i32 - 1600).abs() <= 2);
        // A 1 kHz tone keeps its level.
        assert!((db(&y[200..]) - db(&tone(1600, 1000.0, 0.5))).abs() < 1.5);
    }

    #[test]
    fn asc_for_16k_mono() {
        // AAC-LC, 16 kHz (index 8), mono: 0x14 0x08.
        assert_eq!(asc(16_000, 1), vec![0x14, 0x08]);
    }

    #[test]
    fn played_fills_gaps_and_forgets() {
        let mut p = Played::default();
        p.push(1_000_000, &[0.5; 160]);
        // 10 ms gap, then more.
        p.push(1_020_000, &[0.25; 160]);
        let g = p.get(1_000_000, 480);
        assert_eq!(g[0], 0.5);
        assert_eq!(g[200], 0.0);
        assert_eq!(g[400], 0.25);
        assert_eq!(p.get(0, 4), vec![0.0; 4]);
        p.push(20_000_000, &[0.1; 16]);
        assert!(p.samples.len() <= 6 * RATE as usize + 16);
        assert_eq!(p.get(20_000_000, 1), vec![0.1]);
    }

    #[test]
    fn finds_the_echo_delay() {
        // Bursts of noise played; heard 370 ms later, quieter.
        let mut p = Played::default();
        let mut sig = Vec::new();
        let mut seed = 1u32;
        for i in 0..(3 * RATE as usize) {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let noise = (seed >> 16) as f32 / 32768.0 - 1.0;
            let on = (i / 2400) % 3 != 0;
            sig.push(if on { noise * 0.3 } else { 0.0 });
        }
        p.push(10_000_000, &sig);
        let delay = 370_000i64;
        let start = 10_500_000i64;
        let mic: Vec<f32> = p
            .get(start - delay, 2 * RATE as usize)
            .iter()
            .map(|s| s * 0.2)
            .collect();
        let d = estimate_delay(&p, &mic, start, 1_000_000).unwrap();
        assert!((d - delay).abs() <= 10_000, "{d}");
        // Nothing played: no answer.
        assert_eq!(
            estimate_delay(&Played::default(), &mic, start, 1_000_000),
            None
        );
    }

    #[test]
    fn the_canceller_removes_a_delayed_echo() {
        let played: SharedPlayed = Arc::default();
        let mut sig = Vec::new();
        let mut seed = 7u32;
        for i in 0..(6 * RATE as usize) {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let noise = (seed >> 16) as f32 / 32768.0 - 1.0;
            // Bursts of uneven length, like speech.
            let on = ((i / 1600) as u32).wrapping_mul(2_654_435_761) >> 30 != 0;
            sig.push(if on { noise * 0.3 } else { 0.0 });
        }
        played.lock().unwrap().push(0, &sig);
        let delay = 250_000i64;
        let mut c = Canceller::start(
            EchoSettings {
                enabled: true,
                delay_ms: None,
                noise_suppression: false,
            },
            played.clone(),
        )
        .unwrap();
        // The mic hears the echo at a third of the level, from 0.25 s on.
        let start = delay;
        let mic: Vec<f32> = played
            .lock()
            .unwrap()
            .get(start - delay, 5 * RATE as usize)
            .iter()
            .map(|s| s * 0.33)
            .collect();
        for (i, ch) in mic.chunks(FRAME).enumerate() {
            c.push(start + i as i64 * 10_000, ch.to_vec());
        }
        // Power while the echo is there, over the last two seconds (after
        // it has adapted).
        let (mut before, mut after) = (0f64, 0f64);
        let frames = mic.len() / FRAME;
        for i in 0..frames {
            let x = c.out.blocking_recv().unwrap();
            if i >= frames - 200 && x.mic_db > -40.0 {
                before += 10f64.powf(x.mic_db as f64 / 10.0);
                after += 10f64.powf(x.clean_db as f64 / 10.0);
            }
        }
        let erle = 10.0 * (before / after).log10();
        assert!(erle > 15.0, "echo only {erle:.1} dB down");
        let d = c.delay_us.lock().unwrap().unwrap();
        assert!((d - delay).abs() <= 20_000, "{d}");
    }

    #[test]
    fn the_gate_needs_sustained_speech_over_the_echo() {
        let s = GateSettings {
            margin_db: 10.0,
            hold_ms: 400,
            floor_db: -60.0,
        };
        let mut g = Gate::new(s);
        // Argus's speech rises and falls; its leftover echo follows it,
        // 25 dB down, with a few dB of wobble.
        let played = |i: usize| -35.0 + 15.0 * ((i as f32) * 0.21).sin().abs();
        let frame = |i: usize, visitor: Option<f32>| {
            let echo = played(i) - 25.0 + (i % 4) as f32;
            let clean = match visitor {
                Some(v) => 10.0 * (10f32.powf(echo / 10.0) + 10f32.powf(v / 10.0)).log10(),
                None => echo,
            };
            Cleaned {
                at_us: 0,
                samples: vec![],
                mic_db: clean,
                clean_db: clean,
                played_db: played(i),
            }
        };
        // Warming up: even a loud start never fires.
        for i in 0..50 {
            assert!(!g.feed(&frame(i, Some(-20.0)), true));
        }
        // Three seconds of Argus alone, loud words and all: never.
        for i in 50..350 {
            assert!(!g.feed(&frame(i, None), true), "echo fired at {i}");
        }
        // A 200 ms cough: not enough.
        for i in 350..370 {
            assert!(!g.feed(&frame(i, Some(-25.0)), true));
        }
        for i in 370..400 {
            assert!(!g.feed(&frame(i, None), true));
        }
        // Real speech, with a short gap: stops Argus after 400 ms of it.
        let mut fired = None;
        for i in 400..460 {
            let v = if (425..430).contains(&i) {
                None
            } else {
                Some(-28.0)
            };
            if g.feed(&frame(i, v), true) {
                fired = Some(i - 400);
                break;
            }
        }
        // (A little later than 400 ms of speech: where Argus is loudest,
        // its echo hides the visitor for a frame or two.)
        assert!(matches!(fired, Some(44..=55)), "{fired:?}");
        // Not talking: never.
        assert!(!g.feed(&frame(0, Some(-10.0)), false));
    }

    #[test]
    fn distorted_echo_doesnt_count_as_the_visitor() {
        // At full volume the canceller leaves a lot: echo only 8 dB under
        // what's playing, jumping about with the words.
        let mut g = Gate::new(GateSettings {
            margin_db: 10.0,
            hold_ms: 400,
            floor_db: -60.0,
        });
        for i in 0..600usize {
            let played = -40.0 + 25.0 * ((i as f32) * 0.13).sin().abs();
            let clean = played - 8.0 + (i % 5) as f32;
            let c = Cleaned {
                at_us: 0,
                samples: vec![],
                mic_db: clean,
                clean_db: clean,
                played_db: played,
            };
            assert!(!g.feed(&c, true), "fired at {i}");
        }
    }
}
