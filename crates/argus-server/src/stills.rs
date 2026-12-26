//! Event stills: a few JPEGs of each event, for summaries and search
//! results, kept in `events/{id}/{n}.jpg` under the storage root and
//! deleted once the event's recording has left local disk.
//!
//! They come from the camera itself (Reolink's Snap API) at the start of
//! the event and a couple of seconds in. When a camera's Snap fails, which
//! some do for days while their video is fine, they come from the newest
//! keyframe of its video instead ([`VideoBacked`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use argus_store::Index;
use tracing::{debug, warn};

use crate::reolink;

/// When stills are taken, after the event starts.
pub const OFFSETS_MS: [u64; 3] = [0, 2_000, 5_000];

/// A JPEG shrunk to fit `edge` pixels on its longer side, or None if it
/// already fits.
pub fn shrink(jpeg: &[u8], edge: u32) -> Result<Option<Vec<u8>>> {
    use image::ImageDecoder;
    let dec = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(jpeg))?;
    let (w, h) = dec.dimensions();
    if w.max(h) <= edge {
        return Ok(None);
    }
    let img = image::DynamicImage::from_decoder(dec)?;
    let small = img.resize(edge, edge, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, MODEL_QUALITY)
        .encode_image(&small.to_rgb8())?;
    Ok(Some(out))
}

/// Something that can produce a still of one camera now.
pub trait StillSource: Send + Sync {
    fn grab(&self) -> argus_agent::BoxFuture<'_, Result<Vec<u8>>>;
}

/// Stills from a Reolink camera's Snap API (main stream resolution). Its
/// own API session, separate from event polling.
pub struct ReolinkSnaps {
    client: tokio::sync::Mutex<reolink::Client>,
}

impl ReolinkSnaps {
    pub fn new(client: reolink::Client) -> Self {
        ReolinkSnaps {
            client: tokio::sync::Mutex::new(client),
        }
    }
}

impl StillSource for ReolinkSnaps {
    fn grab(&self) -> argus_agent::BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(async move { self.client.lock().await.snap().await })
    }
}

/// How long a camera has to answer Snap before its video is used.
const SNAP_WAIT: Duration = Duration::from_secs(3);
/// After Snap fails, the video is used at once for this long before the
/// camera is asked again, so stills aren't late.
const SNAP_REST: Duration = Duration::from_secs(5 * 60);
/// ...and, once it has failed this many times running, for
/// [`SNAP_REST_LONG`]: a camera whose snapshots stay broken (the doorbell,
/// since 22 December) shouldn't cost every visit its first seconds.
const SNAP_FAILS_LONG: u32 = 3;
const SNAP_REST_LONG: Duration = Duration::from_secs(6 * 3600);
/// A keyframe older than this isn't a picture of the event (the camera has
/// dropped off).
const KEYFRAME_MAX_AGE_US: i64 = 15_000_000;
/// JPEG quality of stills made from video.
const VIDEO_QUALITY: u8 = 85;

/// Stills from `snaps`, or from the camera's video while that fails.
pub struct VideoBacked {
    camera: String,
    snaps: Arc<dyn StillSource>,
    live: Arc<crate::live::Live>,
    /// Until when Snap is left alone, having failed.
    resting: Mutex<Option<tokio::time::Instant>>,
    /// Snap failures in a row.
    fails: Mutex<u32>,
}

impl VideoBacked {
    pub fn new(camera: &str, snaps: Arc<dyn StillSource>, live: Arc<crate::live::Live>) -> Self {
        VideoBacked {
            camera: camera.to_owned(),
            snaps,
            live,
            resting: Mutex::new(None),
            fails: Mutex::new(0),
        }
    }

    /// The newest keyframes now, the main stream's first.
    fn keyframes(&self) -> Vec<(argus_media::VideoConfig, argus_media::Frame)> {
        let now = crate::recorder::now_us();
        ["main", "sub"]
            .iter()
            .filter_map(|s| self.live.get(&self.camera, s)?.last_keyframe())
            .filter(|(_, f)| now - f.wall_us <= KEYFRAME_MAX_AGE_US)
            .collect()
    }

    async fn take(&self) -> Result<Vec<u8>> {
        // Kept from the moment asked: waiting for Snap to fail mustn't
        // make the still late.
        let keys = self.keyframes();
        let resting = *self.resting.lock().unwrap_or_else(|e| e.into_inner());
        let failed = match resting {
            Some(t) if tokio::time::Instant::now() < t => {
                anyhow::anyhow!("the camera's snapshots failed recently")
            }
            _ => {
                let r = match tokio::time::timeout(SNAP_WAIT, self.snaps.grab()).await {
                    Ok(r) => r,
                    Err(_) => Err(anyhow::anyhow!("no snapshot within {SNAP_WAIT:?}")),
                };
                let e = match r {
                    Ok(jpeg) => {
                        *self.resting.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        *self.fails.lock().unwrap_or_else(|e| e.into_inner()) = 0;
                        if resting.is_some() {
                            tracing::info!(camera = %self.camera, "camera snapshots work again");
                        }
                        return Ok(jpeg);
                    }
                    Err(e) => e,
                };
                let fails = {
                    let mut f = self.fails.lock().unwrap_or_else(|e| e.into_inner());
                    *f += 1;
                    *f
                };
                let rest = if fails >= SNAP_FAILS_LONG {
                    SNAP_REST_LONG
                } else {
                    SNAP_REST
                };
                *self.resting.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(tokio::time::Instant::now() + rest);
                if resting.is_none() {
                    warn!(camera = %self.camera, "camera snapshots fail; using its video: {e:#}");
                }
                e
            }
        };
        tokio::task::spawn_blocking(move || {
            for (cfg, frame) in &keys {
                match crate::camstill::jpeg(cfg, frame, None, VIDEO_QUALITY) {
                    Ok(jpeg) => return Ok(jpeg),
                    Err(e) => debug!("a still from video: {e:#}"),
                }
            }
            Err(failed.context("no picture from the video either"))
        })
        .await?
    }
}

impl StillSource for VideoBacked {
    fn grab(&self) -> argus_agent::BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(self.take())
    }
}

/// `events/{id}/{n}.jpg` under the storage root.
#[derive(Clone)]
pub struct StillStore {
    dir: PathBuf,
    /// Stills sent to a model are shrunk to fit this many pixels on their
    /// longer edge (0: as taken). The files on disk stay full size.
    pub model_edge: u32,
}

/// The default for [`StillStore::model_edge`].
pub const MODEL_EDGE: u32 = 1280;
/// JPEG quality of shrunk stills.
const MODEL_QUALITY: u8 = 80;

impl StillStore {
    pub fn new(root: &Path) -> Self {
        StillStore {
            dir: root.join("events"),
            model_edge: MODEL_EDGE,
        }
    }

    pub fn with_model_edge(mut self, edge: u32) -> Self {
        self.model_edge = edge;
        self
    }

    /// Still `n` of event `id` as a model should see it: shrunk to
    /// [`Self::model_edge`]. Falls back to the file as taken if it can't
    /// be decoded.
    pub async fn for_model(&self, id: i64, n: u32) -> Option<Vec<u8>> {
        let jpeg = self.read(id, n)?;
        let edge = self.model_edge;
        if edge == 0 {
            return Some(jpeg);
        }
        tokio::task::spawn_blocking(move || match shrink(&jpeg, edge) {
            Ok(Some(small)) => small,
            Ok(None) => jpeg,
            Err(e) => {
                debug!("shrinking a still: {e:#}");
                jpeg
            }
        })
        .await
        .ok()
    }

    /// The folder events' stills live in (`events/` under the storage
    /// root).
    pub fn root(&self) -> &Path {
        &self.dir
    }

    /// The media key of still `n` of event `id` (`/api/media/{key}`).
    pub fn key(id: i64, n: u32) -> String {
        format!("events/{id}/{n}.jpg")
    }

    pub fn save(&self, id: i64, n: u32, jpeg: &[u8]) -> Result<()> {
        anyhow::ensure!(jpeg.starts_with(&[0xFF, 0xD8]), "not a JPEG");
        let d = self.dir.join(id.to_string());
        std::fs::create_dir_all(&d)?;
        let tmp = d.join(format!("{n}.jpg.partial"));
        std::fs::write(&tmp, jpeg)?;
        std::fs::rename(&tmp, d.join(format!("{n}.jpg")))?;
        Ok(())
    }

    /// The stills an event has, in order.
    pub fn list(&self, id: i64) -> Vec<u32> {
        let Ok(rd) = std::fs::read_dir(self.dir.join(id.to_string())) else {
            return Vec::new();
        };
        let mut v: Vec<u32> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".jpg")?.parse().ok())
            .collect();
        v.sort();
        v
    }

    pub fn read(&self, id: i64, n: u32) -> Option<Vec<u8>> {
        std::fs::read(self.dir.join(id.to_string()).join(format!("{n}.jpg"))).ok()
    }

    /// Events that have stills.
    pub fn events(&self) -> Vec<i64> {
        std::fs::read_dir(&self.dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn remove(&self, id: i64) -> Result<()> {
        std::fs::remove_dir_all(self.dir.join(id.to_string()))
            .with_context(|| format!("removing stills of event {id}"))
    }

    /// Deletes stills of events whose recording is no longer on local disk
    /// (older than the camera's oldest local chunk), and of events that are
    /// gone. Returns how many events lost their stills.
    ///
    /// The index is locked once, briefly, to decide; folders are removed
    /// after it is released, so recorders and the web UI aren't held up.
    /// Each camera's oldest local chunk is looked up once, not per event.
    pub fn expire(&self, index: &Mutex<Index>) -> Result<usize> {
        let ids = self.events();
        if ids.is_empty() {
            return Ok(0);
        }
        let stale = {
            let index = index.lock().unwrap_or_else(|e| e.into_inner());
            let mut oldest = std::collections::HashMap::<String, Option<i64>>::new();
            let mut stale = Vec::new();
            for id in ids {
                let gone = match index.event(id)? {
                    None => true,
                    Some(e) => {
                        let o = match oldest.get(&e.camera) {
                            Some(o) => *o,
                            None => {
                                let o = index.oldest_local_ms(&e.camera)?;
                                oldest.insert(e.camera.clone(), o);
                                o
                            }
                        };
                        o.is_some_and(|o| e.end_ms < o)
                    }
                };
                if gone {
                    stale.push(id);
                }
            }
            stale
        };
        for &id in &stale {
            self.remove(id)?;
        }
        Ok(stale.len())
    }
}

/// Takes an event's stills at [`OFFSETS_MS`] after now (the event's
/// start). Failures are logged; whatever was taken is kept.
pub async fn capture(
    store: StillStore,
    source: Arc<dyn StillSource>,
    camera: String,
    id: i64,
    offsets: &[u64],
) -> usize {
    let t0 = tokio::time::Instant::now();
    let mut saved = 0;
    for (n, &off) in offsets.iter().enumerate() {
        tokio::time::sleep_until(t0 + Duration::from_millis(off)).await;
        match source.grab().await {
            Ok(jpeg) => match store.save(id, n as u32, &jpeg) {
                Ok(()) => saved += 1,
                Err(e) => warn!(%camera, event = id, "saving a still: {e:#}"),
            },
            Err(e) => debug!(%camera, event = id, "no still: {e:#}"),
        }
    }
    if saved == 0 {
        warn!(%camera, event = id, "no stills for this event");
    }
    saved
}

/// Per-camera still sources, for the event watchers to start captures.
#[derive(Clone, Default)]
pub struct Stills {
    pub sources: Arc<Mutex<std::collections::HashMap<String, Arc<dyn StillSource>>>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Fake {
        n: AtomicU32,
        fail_second: bool,
    }

    impl StillSource for Fake {
        fn grab(&self) -> argus_agent::BoxFuture<'_, Result<Vec<u8>>> {
            Box::pin(async move {
                let n = self.n.fetch_add(1, Ordering::SeqCst);
                if self.fail_second && n == 1 {
                    anyhow::bail!("camera busy");
                }
                Ok(vec![0xFF, 0xD8, n as u8, 0xFF, 0xD9])
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn captures_at_the_offsets_and_keeps_what_it_got() {
        let dir = tempfile::tempdir().unwrap();
        let store = StillStore::new(dir.path());
        let src = Arc::new(Fake {
            n: AtomicU32::new(0),
            fail_second: true,
        });
        let t0 = tokio::time::Instant::now();
        let saved = capture(store.clone(), src, "door".into(), 7, &OFFSETS_MS).await;
        assert_eq!(saved, 2);
        assert_eq!(t0.elapsed(), Duration::from_millis(5_000));
        assert_eq!(store.list(7), vec![0, 2]);
        assert_eq!(store.read(7, 2).unwrap()[2], 2);
        assert!(store.save(7, 9, b"GIF89a").is_err());
        assert_eq!(StillStore::key(7, 2), "events/7/2.jpg");
    }

    /// Fails or never answers, counting the times it was asked.
    struct Broken {
        asked: AtomicU32,
        hang: bool,
        mended: std::sync::atomic::AtomicBool,
    }

    impl StillSource for Broken {
        fn grab(&self) -> argus_agent::BoxFuture<'_, Result<Vec<u8>>> {
            Box::pin(async move {
                self.asked.fetch_add(1, Ordering::SeqCst);
                if self.mended.load(Ordering::SeqCst) {
                    return Ok(vec![0xFF, 0xD8, 7]);
                }
                if self.hang {
                    std::future::pending::<()>().await;
                }
                anyhow::bail!("rspCode -104")
            })
        }
    }

    fn door_with_video(wall_us: Option<i64>) -> Arc<crate::live::Live> {
        use crate::recorder::StreamEvent;
        let mut live = crate::live::Live::default();
        let s = live.add(crate::live::LiveStream::new("door", "main", 64));
        if let Some(t) = wall_us {
            let (cfg, frames) = argus_detect::testing::encode(1, 1);
            let mut f = frames[0].clone();
            f.wall_us = t;
            s.publish(StreamEvent::Config(cfg));
            s.publish(StreamEvent::Frame(f));
        }
        Arc::new(live)
    }

    #[tokio::test(start_paused = true)]
    async fn stills_come_from_the_video_while_snapshots_fail() {
        for hang in [false, true] {
            let snaps = Arc::new(Broken {
                asked: AtomicU32::new(0),
                hang,
                mended: false.into(),
            });
            let live = door_with_video(Some(crate::recorder::now_us()));
            let src = VideoBacked::new("door", snaps.clone(), live);
            for _ in 0..3 {
                let img = image::load_from_memory(&src.grab().await.unwrap()).unwrap();
                assert_eq!(
                    (img.width() as usize, img.height() as usize),
                    (argus_detect::testing::W, argus_detect::testing::H),
                    "full size"
                );
            }
            assert_eq!(snaps.asked.load(Ordering::SeqCst), 1, "then left to rest");
            // Asked again later, and used once it works.
            snaps.mended.store(true, Ordering::SeqCst);
            tokio::time::advance(SNAP_REST + Duration::from_secs(1)).await;
            assert_eq!(src.grab().await.unwrap(), [0xFF, 0xD8, 7]);
            assert_eq!(src.grab().await.unwrap(), [0xFF, 0xD8, 7]);
            assert_eq!(snaps.asked.load(Ordering::SeqCst), 3);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_still_from_old_or_missing_video() {
        for at in [None, Some(crate::recorder::now_us() - 60_000_000)] {
            let snaps = Arc::new(Broken {
                asked: AtomicU32::new(0),
                hang: false,
                mended: false.into(),
            });
            let e = VideoBacked::new("door", snaps, door_with_video(at))
                .grab()
                .await
                .unwrap_err();
            assert!(format!("{e:#}").contains("-104"), "{e:#}");
        }
    }

    #[test]
    fn expire_follows_local_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let store = StillStore::new(dir.path());
        let index = Index::open_in_memory().unwrap();
        let old = index
            .add_event("door", 1_000, 2_000, "reolink", "person")
            .unwrap();
        let new = index
            .add_event("door", 50_000, 51_000, "reolink", "person")
            .unwrap();
        let other = index
            .add_event("back", 1_000, 2_000, "reolink", "animal")
            .unwrap();
        for id in [old, new, other, 999] {
            store.save(id, 0, &[0xFF, 0xD8, 0xFF, 0xD9]).unwrap();
        }
        // "door" keeps recordings from 10 s on; "back" has none locally.
        let cfg = argus_media::VideoConfig::from_avcc(&[1, 0x4d, 0, 0x1f, 0xff, 0xe0, 0], 640, 360)
            .unwrap();
        let init = index
            .upsert_init("door", "main", 1, "init/door/main/1.mp4", &cfg, None)
            .unwrap();
        index
            .insert_chunk(&argus_store::ChunkRecord {
                camera: "door".into(),
                stream: "main".into(),
                start_ms: 10_000,
                end_ms: 20_000,
                object_key: "rec/door/main/x.m4s".into(),
                bytes: 10,
                init_id: init,
                gops: vec![],
            })
            .unwrap();
        assert_eq!(
            store.expire(&Mutex::new(index)).unwrap(),
            2,
            "old door event and the unknown 999"
        );
        let mut left = store.events();
        left.sort();
        assert_eq!(left, vec![new, other].into_iter().collect::<Vec<_>>());
    }
}
