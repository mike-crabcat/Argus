//! What Argus stores and where (`GET /api/storage`): recordings per camera
//! and stream against `local_budget_gb`, the other files in the storage
//! root, the room left on its disk, and what has been copied to object
//! storage.
//!
//! Recordings are counted from the index, as eviction does; the object
//! storage figure is what Argus uploaded, not a listing of the bucket.

use std::path::Path;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};
use tracing::warn;

use crate::http::{AppState, Recordings, Role};

const DAY_MS: i64 = 86_400_000;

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
        "event_stills_bytes": stills,
        "other_bytes": other,
        "disk": disk(&rec.root),
        "cloud": {"connected": rec.remote.is_some(), "uploaded_bytes": uploaded},
        "now_ms": now_ms,
    }))
}

/// `GET /api/storage` (main token only).
pub async fn get_storage(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
) -> Response {
    let error = |code: StatusCode, e: String| (code, Json(json!({"error": e}))).into_response();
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
