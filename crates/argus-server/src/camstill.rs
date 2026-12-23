//! A recent still of each camera, for the app to show while its video
//! starts. Made from the newest keyframe the camera has already sent (at
//! most a keyframe interval old while it is connected), so it never waits
//! for the camera: some Reolinks refuse or time out on their own snapshot
//! API. Nothing is decoded until someone asks.

use anyhow::{Context, Result};
use argus_detect::decode::decode_keyframe;
use argus_media::{Frame, VideoConfig};
use bytes::Bytes;

use crate::live::LiveStream;

/// Stills are shrunk to fit this many pixels on their longer edge: enough
/// for a grid tile, and small enough to beat the video's first keyframe.
pub const EDGE: u32 = 640;
const QUALITY: u8 = 72;

#[derive(Clone)]
pub struct CamStill {
    pub jpeg: Bytes,
    /// When the camera's frame was taken (µs since the Unix epoch).
    pub wall_us: i64,
}

/// The newest still of `stream`; None before its first keyframe. Callers
/// asking at once share one decode.
pub async fn latest(stream: &LiveStream) -> Result<Option<CamStill>> {
    let mut held = stream.still.lock().await;
    let Some((cfg, frame)) = stream.last_keyframe() else {
        return Ok(None);
    };
    if let Some(s) = held.as_ref().filter(|s| s.wall_us == frame.wall_us) {
        return Ok(Some(s.clone()));
    }
    let made = tokio::task::spawn_blocking(move || make(&cfg, &frame)).await??;
    *held = Some(made.clone());
    Ok(Some(made))
}

fn make(cfg: &VideoConfig, frame: &Frame) -> Result<CamStill> {
    Ok(CamStill {
        jpeg: jpeg(cfg, frame, Some(EDGE), QUALITY)?.into(),
        wall_us: frame.wall_us,
    })
}

/// A keyframe as a JPEG, shrunk to fit `edge` pixels on its longer side if
/// given. Decodes: call it off the async threads.
pub fn jpeg(cfg: &VideoConfig, frame: &Frame, edge: Option<u32>, quality: u8) -> Result<Vec<u8>> {
    let p = decode_keyframe(cfg, frame)?.context("no picture in the keyframe")?;
    let img = image::RgbImage::from_raw(p.width, p.height, p.rgb).context("picture size")?;
    let img = image::DynamicImage::ImageRgb8(img);
    let img = match edge {
        Some(e) if p.width.max(p.height) > e => {
            img.resize(e, e, image::imageops::FilterType::Triangle)
        }
        _ => img,
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(&img.to_rgb8())?;
    Ok(out)
}

pub mod http {
    use axum::extract::{Path, State};
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Response};

    use crate::http::AppState;

    /// How old the still is, in ms by this server's clock (the viewer's
    /// may be wrong).
    pub const AGE_HEADER: &str = "x-argus-age-ms";

    /// `GET /api/cameras/{camera}/still`: a small JPEG of the camera's
    /// newest keyframe, from the stream a grid tile shows.
    pub async fn still(State(st): State<AppState>, Path(camera): Path<String>) -> Response {
        let stream = st
            .live
            .get(&camera, "sub")
            .or_else(|| st.live.all().find(|s| s.camera == camera).cloned());
        let Some(stream) = stream else {
            return (StatusCode::NOT_FOUND, "no such camera").into_response();
        };
        match super::latest(&stream).await {
            Ok(Some(s)) => {
                let age_ms = ((crate::recorder::now_us() - s.wall_us) / 1000).max(0);
                (
                    [
                        (header::CONTENT_TYPE.as_str(), "image/jpeg".to_owned()),
                        (header::CACHE_CONTROL.as_str(), "no-store".to_owned()),
                        (AGE_HEADER, age_ms.to_string()),
                    ],
                    s.jpeg,
                )
                    .into_response()
            }
            Ok(None) => (StatusCode::NOT_FOUND, "no picture yet").into_response(),
            Err(e) => {
                tracing::debug!(%camera, "no still: {e:#}");
                (StatusCode::NOT_FOUND, "no still for that camera").into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::StreamEvent;

    #[tokio::test]
    async fn follows_the_newest_keyframe() {
        let s = LiveStream::new("door", "sub", 64);
        assert!(latest(&s).await.unwrap().is_none());
        let (cfg, frames) = argus_detect::testing::encode(8, 4);
        s.publish(StreamEvent::Config(cfg));
        for f in &frames[..3] {
            s.publish(StreamEvent::Frame(f.clone()));
        }
        let a = latest(&s).await.unwrap().unwrap();
        assert_eq!(a.wall_us, frames[0].wall_us);
        let img = image::load_from_memory(&a.jpeg).unwrap();
        assert_eq!(
            (img.width() as usize, img.height() as usize),
            (argus_detect::testing::W, argus_detect::testing::H)
        );
        for f in &frames[3..] {
            s.publish(StreamEvent::Frame(f.clone()));
        }
        // Still there after the camera drops off, with its real time.
        s.publish(StreamEvent::Discontinuity);
        let b = latest(&s).await.unwrap().unwrap();
        assert_eq!(b.wall_us, frames[4].wall_us);
        assert_ne!(a.jpeg, b.jpeg);
    }
}
