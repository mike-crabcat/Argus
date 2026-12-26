//! The last few seconds of a camera's video, kept encoded, so a face check
//! can look at the moments before an event started: someone stands at the
//! door facing the camera, and the camera reports a person only as they
//! turn away (the doorbell, 26 December: three seconds late).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use argus_detect::decode::{Decoder, Picture};
use argus_media::{Frame, VideoConfig};
use tokio::sync::broadcast::error::RecvError;

use crate::live::LiveStream;
use crate::recorder::StreamEvent;

/// How much video is kept: the look-back plus a keyframe interval or two,
/// so decoding can start at a keyframe before it.
const KEEP_US: i64 = 10_000_000;

#[derive(Default)]
struct Kept {
    cfg: Option<VideoConfig>,
    frames: VecDeque<Frame>,
}

pub struct RecentVideo {
    kept: Mutex<Kept>,
}

impl RecentVideo {
    /// Keeps `stream`'s last seconds for as long as Argus runs.
    pub fn spawn(stream: Arc<LiveStream>) -> Arc<Self> {
        let me = Arc::new(RecentVideo {
            kept: Mutex::new(Kept {
                cfg: stream.video_config(),
                frames: VecDeque::new(),
            }),
        });
        let mut rx = stream.subscribe();
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(RecvError::Lagged(_)) => {
                        // A gap: what's kept can't be decoded across it.
                        if let Some(me) = weak.upgrade() {
                            me.kept.lock().unwrap().frames.clear();
                        }
                        continue;
                    }
                    Err(RecvError::Closed) => return,
                };
                let Some(me) = weak.upgrade() else { return };
                let mut k = me.kept.lock().unwrap();
                match ev {
                    StreamEvent::Config(c) => {
                        k.cfg = Some(c);
                        k.frames.clear();
                    }
                    StreamEvent::Discontinuity => k.frames.clear(),
                    StreamEvent::Frame(f) => {
                        let now = f.wall_us;
                        k.frames.push_back(f);
                        while k.frames.front().is_some_and(|f| now - f.wall_us > KEEP_US) {
                            k.frames.pop_front();
                        }
                    }
                    _ => {}
                }
            }
        });
        me
    }

    /// Pictures from `since_us` on, one every `every_us`, decoded from the
    /// keyframe before. Blocking (it decodes): call it off the async
    /// threads.
    pub fn pictures(&self, since_us: i64, every_us: i64) -> Vec<Picture> {
        let (cfg, frames) = {
            let k = self.kept.lock().unwrap();
            let Some(cfg) = k.cfg.clone() else {
                return Vec::new();
            };
            // From the last keyframe at or before `since_us` (or the first
            // one kept).
            let start = k
                .frames
                .iter()
                .rposition(|f| f.keyframe && f.wall_us <= since_us)
                .or_else(|| k.frames.iter().position(|f| f.keyframe));
            let Some(start) = start else {
                return Vec::new();
            };
            (
                cfg,
                k.frames.iter().skip(start).cloned().collect::<Vec<_>>(),
            )
        };
        let Ok(mut dec) = Decoder::new() else {
            return Vec::new();
        };
        if dec.configure(&cfg).is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut next = since_us;
        for f in &frames {
            let want = f.wall_us >= next;
            match dec.decode(f, want) {
                Ok(Some(p)) if want => {
                    out.push(p);
                    next = f.wall_us + every_us;
                }
                Ok(_) => {}
                Err(_) => dec.reset(),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn looks_back_from_the_keyframe_before() {
        // 30 frames at 15 fps (2 s), a keyframe every 10.
        let (cfg, frames) = argus_detect::testing::encode(30, 10);
        let stream = Arc::new(LiveStream::new("door", "main", 64));
        stream.publish(StreamEvent::Config(cfg));
        let recent = RecentVideo::spawn(stream.clone());
        for f in &frames {
            stream.publish(StreamEvent::Frame(f.clone()));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        // From frame 15 (between keyframes 10 and 20), every 0.25 s.
        let since = frames[15].wall_us;
        let pics = tokio::task::spawn_blocking(move || recent.pictures(since, 250_000))
            .await
            .unwrap();
        // Frames 15..29 span 14/15 s: pictures at 0, 0.25, 0.5, 0.75 s on.
        assert_eq!(pics.len(), 4, "{}", pics.len());
        assert!(pics[0].wall_us >= since);
        assert!(
            pics.windows(2)
                .all(|w| w[1].wall_us - w[0].wall_us >= 250_000)
        );
    }
}
