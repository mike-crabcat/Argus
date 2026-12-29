//! What Argus stores and where (`GET /api/storage`): recordings per camera
//! and stream against `local_budget_gb`, the other files in the storage
//! root, the room left on its disk, and what has been copied to object
//! storage.
//!
//! Recordings are counted from the index, as eviction does; the object
//! storage figure is what Argus uploaded, not a listing of the bucket.
//!
//! [`Keep`] is for how many days everything stays at full resolution; after
//! that only the parts with events do (see [`argus_store::upload::Thinner`]).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context;
use argus_store::upload::EVENT_PAD_MS;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::http::{AppState, Recordings, Role};

const DAY_MS: i64 = 86_400_000;
/// Daily figures are averaged over this long.
const RATE_DAYS: i64 = 7;
/// Days everything is kept at full resolution, unless set.
const DEFAULT_FULL_DAYS: u32 = 2;
const MAX_FULL_DAYS: u32 = 365;

/// What is in `storage.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Settings {
    /// None: full resolution is kept as long as everything else.
    full_days: Option<u32>,
}

/// For how long everything is kept at full resolution. Set in the app and
/// kept in `storage.json` in the storage root.
#[derive(Debug)]
pub struct Keep {
    path: PathBuf,
    now: Mutex<Settings>,
}

impl Keep {
    pub fn open(root: &Path) -> anyhow::Result<Self> {
        let path = root.join("storage.json");
        // A file that can't be read is an error, not the default: the
        // default deletes footage.
        let now = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| format!("{} is damaged", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings {
                full_days: Some(DEFAULT_FULL_DAYS),
            },
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            path,
            now: Mutex::new(now),
        })
    }

    pub fn full_days(&self) -> Option<u32> {
        self.now.lock().unwrap().full_days
    }

    pub fn set_full_days(&self, full_days: Option<u32>) -> anyhow::Result<()> {
        let mut now = self.now.lock().unwrap();
        let next = Settings { full_days };
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&next)?)?;
        std::fs::rename(&tmp, &self.path)?;
        *now = next;
        Ok(())
    }
}

/// What the cameras record a day, on average over the last week (or since
/// recording began). None with too little to go by.
fn daily(index: &Mutex<argus_store::Index>, cameras: &[String], now_ms: i64) -> Option<Value> {
    let mut sum = argus_store::index::Recorded::default();
    let from = now_ms - RATE_DAYS * DAY_MS;
    for c in cameras {
        let r = index
            .lock()
            .unwrap()
            .recorded_since(c, from, EVENT_PAD_MS)
            .inspect_err(|e| warn!("adding up recordings: {e:#}"))
            .ok()?;
        sum.full += r.full;
        sum.full_at_events += r.full_at_events;
        sum.low += r.low;
        sum.first_ms = sum.first_ms.into_iter().chain(r.first_ms).min();
    }
    let span = now_ms - sum.first_ms?;
    if span < DAY_MS / 24 {
        return None;
    }
    let a_day = |b: u64| (b as f64 * DAY_MS as f64 / span as f64) as u64;
    Some(json!({
        "full": a_day(sum.full),
        "full_at_events": a_day(sum.full_at_events),
        "low": a_day(sum.low),
    }))
}

/// Bytes of the files under `path`. Links aren't followed, and files that
/// go away meanwhile (stills expire) count as nothing.
fn size_of(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let Ok(dir) = path.read_dir() else {
        return 0;
    };
    dir.flatten().map(|e| size_of(&e.path())).sum()
}

/// (event pictures, everything else that isn't a recording), in bytes.
fn other_files(root: &Path) -> (u64, u64) {
    let (mut stills, mut other) = (0, 0);
    let Ok(dir) = root.read_dir() else {
        return (0, 0);
    };
    for e in dir.flatten() {
        match e.file_name().to_str() {
            Some("rec") => {}
            Some("events") => stills += size_of(&e.path()),
            _ => other += size_of(&e.path()),
        }
    }
    (stills, other)
}

/// The disk `root` is on: its size and what is free to Argus. None if the
/// system won't say.
fn disk(root: &Path) -> Option<Value> {
    match rustix::fs::statvfs(root) {
        Ok(v) => Some(json!({
            "total_bytes": v.f_blocks * v.f_frsize,
            "free_bytes": v.f_bavail * v.f_frsize,
        })),
        Err(e) => {
            warn!("asking for free disk space: {e}");
            None
        }
    }
}

pub fn usage(rec: &Recordings, now_ms: i64) -> anyhow::Result<Value> {
    // The lock is held for the index only, not while walking files.
    let (streams, uploaded) = {
        let index = rec.index.lock().unwrap();
        (
            index.stream_usage(now_ms - DAY_MS)?,
            index.uploaded_bytes()?,
        )
    };
    let mut cameras: Vec<String> = streams.iter().map(|s| s.camera.clone()).collect();
    cameras.dedup();
    let daily = daily(&rec.index, &cameras, now_ms);
    let (stills, other) = other_files(&rec.root);
    Ok(json!({
        "recordings": {
            "bytes": streams.iter().map(|s| s.bytes).sum::<u64>(),
            "budget_bytes": rec.local_budget,
            "oldest_ms": streams.iter().map(|s| s.oldest_ms).min(),
            "last_day_bytes": streams.iter().map(|s| s.recorded_since).sum::<u64>(),
            "streams": streams.iter().map(|s| json!({
                "camera": s.camera, "stream": s.stream, "bytes": s.bytes,
                "oldest_ms": s.oldest_ms,
            })).collect::<Vec<_>>(),
        },
        "full_days": rec.keep.as_ref().and_then(|k| k.full_days()),
        "daily_bytes": daily,
        "event_stills_bytes": stills,
        "other_bytes": other,
        "disk": disk(&rec.root),
        "cloud": {"connected": rec.remote.is_some(), "uploaded_bytes": uploaded},
        "now_ms": now_ms,
    }))
}

fn error(code: StatusCode, e: String) -> Response {
    (code, Json(json!({"error": e}))).into_response()
}

/// `PUT /api/storage` (`{full_days: 1-365 or null}`, main token only).
pub async fn put_storage(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Json(body): Json<Value>,
) -> Response {
    if role != Role::Admin {
        return error(
            StatusCode::FORBIDDEN,
            "only the main token can change storage".into(),
        );
    }
    let Some(keep) = st.recordings.as_ref().and_then(|r| r.keep.clone()) else {
        return error(StatusCode::NOT_FOUND, "nothing is recorded".into());
    };
    let days = match body.get("full_days") {
        Some(Value::Null) => None,
        Some(v) => match v.as_u64().and_then(|d| u32::try_from(d).ok()) {
            Some(d) if (1..=MAX_FULL_DAYS).contains(&d) => Some(d),
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!("full_days must be 1 to {MAX_FULL_DAYS}, or null to keep everything"),
                );
            }
        },
        None => return error(StatusCode::BAD_REQUEST, "full_days is required".into()),
    };
    if let Err(e) = keep.set_full_days(days) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    }
    info!(?days, "days kept at full resolution changed");
    get_storage(State(st), axum::Extension(role)).await
}

/// `GET /api/storage` (main token only).
pub async fn get_storage(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
) -> Response {
    if role != Role::Admin {
        return error(
            StatusCode::FORBIDDEN,
            "only the main token can see storage".into(),
        );
    }
    let Some(rec) = st.recordings.clone() else {
        return error(StatusCode::NOT_FOUND, "nothing is recorded".into());
    };
    let now = crate::spend::now_ms();
    match tokio::task::spawn_blocking(move || usage(&rec, now)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_kept_and_a_damaged_file_is_not_the_default() {
        let d = tempfile::tempdir().unwrap();
        let k = Keep::open(d.path()).unwrap();
        assert_eq!(k.full_days(), Some(DEFAULT_FULL_DAYS));
        k.set_full_days(None).unwrap();
        assert_eq!(Keep::open(d.path()).unwrap().full_days(), None);
        k.set_full_days(Some(5)).unwrap();
        assert_eq!(Keep::open(d.path()).unwrap().full_days(), Some(5));
        std::fs::write(d.path().join("storage.json"), "{").unwrap();
        assert!(Keep::open(d.path()).is_err());
    }

    #[test]
    fn other_files_leave_recordings_out() {
        let d = tempfile::tempdir().unwrap();
        let put = |p: &str, n: usize| {
            let p = d.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0; n]).unwrap();
        };
        put("rec/door/main/a.m4s", 1000);
        put("events/1/a.jpg", 30);
        put("events/2/b.jpg", 12);
        put("index.sqlite", 5);
        put("faces/x/y.bin", 2);
        assert_eq!(other_files(d.path()), (42, 7));
        assert_eq!(other_files(&d.path().join("missing")), (0, 0));
        assert!(disk(d.path()).unwrap()["total_bytes"].as_u64().unwrap() > 0);
    }
}
