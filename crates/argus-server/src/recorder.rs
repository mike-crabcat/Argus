//! Glue between ingest and storage for one camera stream.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use argus_ingest::SourceEvent;
use argus_media::{AudioConfig, AudioFrame, Frame, VideoConfig, WallClock};
use argus_store::ChunkWriter;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

/// What every subscriber of a stream sees: storage now, live viewers and
/// analysis in later phases.
#[derive(Clone, Debug)]
pub enum StreamEvent {
    Config(VideoConfig),
    Frame(Frame),
    AudioConfig(AudioConfig),
    Audio(AudioFrame),
    /// The source reconnected; timestamps restart.
    Discontinuity,
}

pub fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// Audio whose timestamp, on the video's clock, lands further than this
/// from when it arrived is moved onto its arrival time (see
/// [`Timestamper`]).
pub const AUDIO_MAX_DRIFT_US: i64 = 2_000_000;

/// Assigns wall-clock times to raw frames. Audio uses the video's anchor,
/// since both come from the same camera clock, plus a shift for cameras
/// whose audio timestamps come up out of step with the video's (seen after
/// a reconnect: the doorbell's audio then landed so far ahead that none of
/// it was ever recorded, and the recorder buffered it until Argus ran out
/// of memory). When audio would land more than [`AUDIO_MAX_DRIFT_US`] from
/// its arrival, the shift is reset so it lands on its arrival instead.
#[derive(Default)]
pub struct Timestamper {
    clock: WallClock,
    audio_rate: Option<u32>,
    audio_shift_us: i64,
    /// The last re-sync not yet reported: how far audio moved, µs.
    audio_resynced: Option<i64>,
}

impl Timestamper {
    pub fn apply(&mut self, ev: SourceEvent, arrival_us: i64) -> StreamEvent {
        match ev {
            SourceEvent::Config(c) => StreamEvent::Config(c),
            SourceEvent::Frame(f) => StreamEvent::Frame(Frame {
                wall_us: self.clock.map(f.pts_90k, arrival_us),
                pts_90k: f.pts_90k,
                keyframe: f.keyframe,
                data: f.data,
            }),
            SourceEvent::AudioConfig(c) => {
                self.audio_rate = Some(c.sample_rate);
                StreamEvent::AudioConfig(c)
            }
            SourceEvent::Audio(a) => {
                let wall_us = match self.clock.estimate(a.pts_90k) {
                    Some(t) => {
                        let t = t + self.audio_shift_us;
                        let off = arrival_us - t;
                        if off.abs() > AUDIO_MAX_DRIFT_US {
                            self.audio_shift_us += off;
                            self.audio_resynced = Some(off);
                            arrival_us
                        } else {
                            t
                        }
                    }
                    None => self.clock.map(a.pts_90k, arrival_us),
                };
                let rate = i64::from(self.audio_rate.unwrap_or(90_000));
                StreamEvent::Audio(AudioFrame {
                    pts: a.pts_90k * rate / 90_000,
                    wall_us,
                    data: a.data,
                })
            }
        }
    }

    /// How far audio was last moved to line up with the video (µs, positive
    /// when it had been stamped too early), once per re-sync.
    pub fn take_audio_resync(&mut self) -> Option<i64> {
        self.audio_resynced.take()
    }
}

/// Keeps one camera stream connected forever, with capped exponential
/// backoff, publishing everything it receives on `out`.
pub async fn supervise(
    camera: String,
    stream: String,
    source: String,
    out: std::sync::Arc<crate::live::LiveStream>,
) {
    let mut backoff = Duration::from_secs(1);
    let redacted = argus_ingest::redact(&source);
    loop {
        info!(%camera, %stream, "connecting to {redacted}");
        let (tx, mut rx) = mpsc::channel(256);
        let src = source.clone();
        let conn = tokio::spawn(async move { argus_ingest::run(&src, tx).await });
        let mut ts = Timestamper::default();
        let mut got_frames = false;
        let mut resyncs = 0u64;
        while let Some(ev) = rx.recv().await {
            got_frames |= matches!(ev, SourceEvent::Frame(_));
            out.publish(ts.apply(ev, now_us()));
            if let Some(off) = ts.take_audio_resync() {
                resyncs += 1;
                if resyncs.is_power_of_two() {
                    warn!(%camera, %stream, moved_ms = off / 1000, resyncs,
                          "audio timestamps out of step with the video; re-synced audio");
                }
            }
        }
        match conn.await {
            Ok(Ok(())) => return, // receiver closed: shutting down
            Ok(Err(e)) => warn!(%camera, %stream, "stream error: {e:#}"),
            Err(e) => warn!(%camera, %stream, "ingest task failed: {e}"),
        }
        out.publish(StreamEvent::Discontinuity);
        if got_frames {
            backoff = Duration::from_secs(1);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// Drains a stream into a chunk writer. Runs on a blocking thread because
/// it does synchronous file and SQLite I/O.
pub fn record(mut rx: broadcast::Receiver<StreamEvent>, mut writer: ChunkWriter) -> Result<()> {
    loop {
        let res = match rx.blocking_recv() {
            Ok(StreamEvent::Config(c)) => writer.on_config(&c),
            Ok(StreamEvent::Frame(f)) => writer.on_frame(f),
            Ok(StreamEvent::AudioConfig(c)) => writer.on_audio_config(&c),
            Ok(StreamEvent::Audio(a)) => writer.on_audio(a),
            Ok(StreamEvent::Discontinuity) => writer.on_discontinuity(),
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!("recorder fell behind, skipped {n} events");
                writer.on_discontinuity()
            }
            Err(broadcast::error::RecvError::Closed) => return writer.finish(),
        };
        if let Err(e) = res {
            warn!("recording error: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argus_ingest::RawAudio;
    use bytes::Bytes;

    fn video(pts_90k: i64) -> SourceEvent {
        SourceEvent::Frame(argus_ingest::RawFrame {
            pts_90k,
            keyframe: true,
            data: Bytes::from_static(&[0]),
        })
    }

    fn audio(pts_90k: i64) -> SourceEvent {
        SourceEvent::Audio(RawAudio {
            pts_90k,
            data: Bytes::from_static(&[0]),
        })
    }

    fn wall(ev: StreamEvent) -> i64 {
        match ev {
            StreamEvent::Frame(f) => f.wall_us,
            StreamEvent::Audio(a) => a.wall_us,
            _ => panic!("not a frame"),
        }
    }

    const T0: i64 = 1_700_000_000_000_000;

    #[test]
    fn audio_in_step_follows_the_video_clock() {
        let mut ts = Timestamper::default();
        assert_eq!(wall(ts.apply(video(0), T0)), T0);
        // 500 ms of audio pts, arriving 30 ms late: stamped by its pts.
        assert_eq!(wall(ts.apply(audio(45_000), T0 + 530_000)), T0 + 500_000);
        assert_eq!(ts.take_audio_resync(), None);
    }

    #[test]
    fn audio_far_off_the_video_is_resynced_to_arrival() {
        let mut ts = Timestamper::default();
        ts.apply(video(0), T0);
        // Audio pts an hour ahead of the video's: it lands on its arrival.
        let hour = 3600 * 90_000;
        assert_eq!(wall(ts.apply(audio(hour), T0 + 100_000)), T0 + 100_000);
        assert!(ts.take_audio_resync().is_some());
        assert_eq!(ts.take_audio_resync(), None);
        // And stays in step after that, without re-syncing again.
        assert_eq!(
            wall(ts.apply(audio(hour + 5760), T0 + 170_000)),
            T0 + 164_000
        );
        assert_eq!(ts.take_audio_resync(), None);
        // Video is untouched.
        assert_eq!(wall(ts.apply(video(18_000), T0 + 200_000)), T0 + 200_000);
    }
}
