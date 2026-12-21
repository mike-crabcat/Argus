//! The doorbell talk test: plays a phrase out of the doorbell while
//! recording its microphone, to see whether two-way talk works and how the
//! doorbell's mic behaves while its speaker plays (does it stay on, turn
//! down, or cancel echo itself; how loud the echo is and how late; how
//! well Argus's echo canceller removes it).
//!
//! `argus doorbell talk-test` runs it. Everything it records goes to the
//! folder it's given (normally `~/argus-captures/...`), never to the
//! repository.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use argus_ingest::SourceEvent;
use serde_json::json;
use tokio::sync::mpsc;

use crate::baichuan::Conn;
use crate::dooraudio::{
    self, AacDecoder, Canceller, EchoSettings, FRAME, Played, RATE, Resampler, SharedPlayed,
    Speaker, now_us,
};

/// A few beeps and a sweep: easy to find in the mic, and to time.
pub fn test_sound() -> Vec<f32> {
    let mut out = Vec::new();
    let sr = RATE as f32;
    for f in [600.0, 900.0, 1200.0] {
        for i in 0..(0.25 * sr) as usize {
            let env = (i as f32 / (0.01 * sr)).min(1.0);
            out.push((i as f32 * f * std::f32::consts::TAU / sr).sin() * 0.5 * env);
        }
        out.extend(std::iter::repeat_n(0.0, (0.25 * sr) as usize));
    }
    // A 1.5 s sweep from 300 Hz to 3 kHz.
    let n = (1.5 * sr) as usize;
    let mut phase = 0f32;
    for i in 0..n {
        let f = 300.0 + 2700.0 * i as f32 / n as f32;
        phase += f * std::f32::consts::TAU / sr;
        out.push(phase.sin() * 0.5);
    }
    out
}

/// Speech from OpenAI's text-to-speech, at 16 kHz.
pub async fn speech(api: &str, key: &str, voice: &str, text: &str) -> Result<Vec<f32>> {
    let resp = reqwest::Client::new()
        .post(format!("{}/audio/speech", api.trim_end_matches('/')))
        .bearer_auth(key)
        .header("content-type", "application/json")
        .body(
            json!({
                "model": "gpt-4o-mini-tts",
                "voice": voice,
                "input": text,
                "response_format": "pcm",
            })
            .to_string(),
        )
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("reaching OpenAI")?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    anyhow::ensure!(
        status.is_success(),
        "OpenAI's speech said {status}: {}",
        String::from_utf8_lossy(&bytes[..bytes.len().min(300)])
    );
    let pcm: Vec<f32> = bytes
        .chunks_exact(2)
        .map(|b| dooraudio::from_i16(i16::from_le_bytes([b[0], b[1]])))
        .collect();
    Ok(Resampler::new(24_000, RATE).process(&pcm))
}

/// Writes 16-bit mono WAV.
pub fn write_wav(path: &Path, rate: u32, samples: &[f32]) -> Result<()> {
    let data: Vec<u8> = samples
        .iter()
        .flat_map(|s| dooraudio::to_i16(*s).to_le_bytes())
        .collect();
    let mut w = Vec::with_capacity(44 + data.len());
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(data.len() as u32).to_le_bytes());
    w.extend_from_slice(&data);
    std::fs::write(path, w).with_context(|| format!("writing {}", path.display()))
}

/// The doorbell's mic as 16 kHz samples with the wall time each run
/// starts at. Runs until `rx` is dropped.
pub fn listen(url: String) -> mpsc::UnboundedReceiver<(i64, Vec<f32>)> {
    let (out, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (tx, mut events) = mpsc::channel(256);
        let src = tokio::spawn(async move { argus_ingest::run(&url, tx).await });
        let mut dec: Option<(AacDecoder, Option<Resampler>)> = None;
        // Wall time = when the first frame arrived + its pts since.
        let mut anchor: Option<(i64, i64)> = None;
        while let Some(ev) = events.recv().await {
            match ev {
                SourceEvent::AudioConfig(c) => match AacDecoder::new(&c) {
                    Ok(d) => {
                        let rs = (d.rate != RATE).then(|| Resampler::new(d.rate, RATE));
                        dec = Some((d, rs));
                        anchor = None;
                    }
                    Err(e) => tracing::warn!("doorbell mic: {e:#}"),
                },
                SourceEvent::Audio(a) => {
                    let Some((d, rs)) = &mut dec else { continue };
                    let Ok(mut s) = d.decode(&a.data) else {
                        continue;
                    };
                    if let Some(r) = rs {
                        s = r.process(&s);
                    }
                    let (t0, p0) = *anchor.get_or_insert((now_us(), a.pts_90k));
                    let at = t0 + (a.pts_90k - p0) * 1_000_000 / 90_000;
                    if out.send((at, s)).is_err() {
                        break;
                    }
                }
                _ => {}
            }
        }
        src.abort();
    });
    rx
}

pub struct TalkTest<'a> {
    pub host: &'a str,
    pub user: &'a str,
    pub password: &'a str,
    /// The camera's FLV (or RTSP) URL with audio.
    pub stream_url: String,
    pub sound: Vec<f32>,
    /// Folder for the recordings and the report.
    pub out: &'a Path,
}

/// Plays the sound with the mic recording, then writes `sent.wav`,
/// `mic.wav`, `clean.wav` and `report.txt` to `out`. Returns the report.
pub async fn run(t: TalkTest<'_>) -> Result<String> {
    std::fs::create_dir_all(t.out)?;
    let mut mic_rx = listen(t.stream_url.clone());
    let played: SharedPlayed = Default::default();
    let canceller = Canceller::start(
        EchoSettings {
            enabled: true,
            delay_ms: None,
            noise_suppression: false,
        },
        played.clone(),
    )?;
    let mut mic: Vec<(i64, Vec<f32>)> = Vec::new();

    // Two seconds of the street first, for the noise floor.
    let quiet_until = now_us() + 2_000_000;
    let first = tokio::time::timeout(Duration::from_secs(10), mic_rx.recv())
        .await
        .context("no audio from the doorbell's stream")?
        .context("the doorbell's stream ended")?;
    mic.push(first);
    while now_us() < quiet_until {
        if let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(200), mic_rx.recv()).await {
            mic.push(m);
        }
    }
    let play_start = now_us();
    let conn = Conn::login(t.host, t.user, t.password).await?;
    let speaker = Speaker::open(conn, played.clone()).await?;
    let opened = now_us();
    speaker.say(t.sound.clone());
    let deadline = now_us() + (t.sound.len() as i64 * 1_000_000 / RATE as i64) + 3_000_000;
    while now_us() < deadline {
        if let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(200), mic_rx.recv()).await {
            mic.push(m);
        }
    }
    let state = speaker.state();
    speaker.close().await;
    drop(mic_rx);

    // Clean the whole recording, in order.
    let mut c = canceller;
    let mut frames = 0;
    for (at, s) in &mic {
        frames += s.len() / FRAME;
        c.push(*at, s.clone());
    }
    let mut cleaned = Vec::new();
    let mut levels = Vec::new();
    for _ in 0..frames {
        match tokio::time::timeout(Duration::from_secs(5), c.out.recv()).await {
            Ok(Some(x)) => {
                levels.push((x.at_us, x.mic_db, x.clean_db, x.played_db));
                cleaned.extend(x.samples);
            }
            _ => break,
        }
    }
    let delay = *c.delay_us.lock().unwrap();

    // The recordings.
    let raw: Vec<f32> = mic.iter().flat_map(|(_, s)| s.iter().copied()).collect();
    let mic_start = mic.first().map(|m| m.0).unwrap_or(play_start);
    let sent = played.lock().unwrap().get(mic_start, raw.len());
    write_wav(&t.out.join("mic.wav"), RATE, &raw)?;
    write_wav(&t.out.join("sent.wav"), RATE, &sent)?;
    write_wav(&t.out.join("clean.wav"), RATE, &cleaned)?;

    Ok(report(
        &levels,
        delay,
        play_start,
        opened,
        &state,
        &played.lock().unwrap(),
    ))
}

fn power_db(v: &[f32]) -> f32 {
    if v.is_empty() {
        return -120.0;
    }
    let p: f64 = v.iter().map(|d| 10f64.powf(*d as f64 / 10.0)).sum::<f64>() / v.len() as f64;
    (10.0 * p.log10()) as f32
}

/// What the levels say.
fn report(
    levels: &[(i64, f32, f32, f32)],
    delay: Option<i64>,
    play_start: i64,
    opened: i64,
    state: &dooraudio::SpeakerState,
    played: &Played,
) -> String {
    let d = delay.unwrap_or(0);
    let floor: Vec<f32> = levels
        .iter()
        .filter(|l| l.0 < play_start)
        .map(|l| l.1)
        .collect();
    // Frames where something loud was playing (lined up by the delay).
    let during: Vec<&(i64, f32, f32, f32)> = levels
        .iter()
        .filter(|l| l.0 > opened && played.active(l.0 - d, -35.0))
        .collect();
    let mic_during = power_db(&during.iter().map(|l| l.1).collect::<Vec<_>>());
    let clean_during = power_db(&during.iter().map(|l| l.2).collect::<Vec<_>>());
    let played_during = power_db(&during.iter().map(|l| l.3).collect::<Vec<_>>());
    let floor_db = power_db(&floor);
    let mut r = String::new();
    use std::fmt::Write;
    let _ = writeln!(r, "Doorbell talk test");
    let _ = writeln!(
        r,
        "speaker: opened in {} ms, {:.1} s of audio sent{}",
        (opened - play_start) / 1000,
        state.sent as f32 / RATE as f32,
        state
            .error
            .as_deref()
            .map(|e| format!(", error: {e}"))
            .unwrap_or_default()
    );
    let _ = writeln!(r, "mic before playing (street noise): {floor_db:.1} dB");
    let _ = writeln!(
        r,
        "while playing ({} frames): played {played_during:.1} dB, mic {mic_during:.1} dB, after echo cancelling {clean_during:.1} dB",
        during.len()
    );
    match delay {
        Some(d) => {
            let _ = writeln!(r, "echo delay (play to hear): {} ms", d / 1000);
        }
        None => {
            let _ = writeln!(r, "echo delay: not found (no echo heard?)");
        }
    }
    let verdict = if during.is_empty() {
        "nothing played loud enough to judge".to_owned()
    } else if delay.is_none() && mic_during < floor_db + 3.0 {
        "the mic heard nothing of the speaker: muted or turned down while talking, or the doorbell cancels its own echo".to_owned()
    } else {
        format!(
            "the mic stays on while talking; echo {:.1} dB over the street, {:.1} dB removed by Argus",
            mic_during - floor_db,
            mic_during - clean_during
        )
    };
    let _ = writeln!(r, "verdict: {verdict}");
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dooraudio::db;

    #[test]
    fn the_test_sound_is_short_and_loud() {
        let s = test_sound();
        assert!(s.len() > RATE as usize * 2 && s.len() < RATE as usize * 4);
        assert!(db(&s) > -12.0);
    }

    #[test]
    fn writes_a_wav() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.wav");
        write_wav(&p, RATE, &[0.0, 0.5, -0.5]).unwrap();
        let b = std::fs::read(&p).unwrap();
        assert_eq!(b.len(), 44 + 6);
        assert_eq!(&b[..4], b"RIFF");
    }
}
