//! Where cars count: per camera, an area drawn on its picture (the
//! driveway). On a camera with one, a car only becomes an event when it
//! drives into that area from outside it and stops there; cars passing on
//! the street, and parked cars leaving, are still tracked but raise no
//! event. Cameras without an area keep every moving car.
//!
//! Only Argus's own detection can do this: a camera's own detections say
//! "vehicle" without saying where. So drawing an area on a camera that
//! Argus's detection watches hands that camera's events (people and animals
//! too) over to Argus at once, with no restart; clearing it hands them back.
//!
//! Areas live in `<storage root>/car-areas.json`, as polygons in picture
//! fractions (0..1 across and down), so they suit any stream size.
//!
//! * `GET /api/car-areas` (any token): `{"areas": {camera: [[x, y], ...]},
//!   "detecting": [camera, ...]}`, the cameras Argus's detection watches
//!   (the only ones an area works on).
//! * `PUT /api/car-areas/{camera}` (main token): `{"points": [[x, y], ...]}`;
//!   no points clears the camera's area.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

/// A polygon in picture fractions.
pub type Area = Vec<[f32; 2]>;

/// Most corners an area may have.
pub const MAX_POINTS: usize = 64;

pub struct CarAreas {
    path: PathBuf,
    areas: RwLock<BTreeMap<String, Area>>,
    version: AtomicU64,
    /// Cameras Argus's own detection watches (with a model).
    detecting: RwLock<BTreeSet<String>>,
}

impl CarAreas {
    /// Loads `car-areas.json` from `root`, or starts with none.
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join("car-areas.json");
        let areas = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("reading {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            path,
            areas: RwLock::new(areas),
            version: AtomicU64::new(1),
            detecting: RwLock::new(BTreeSet::new()),
        })
    }

    /// Bumped on every change.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Says which cameras Argus's own detection watches.
    pub fn set_detecting(&self, cameras: impl IntoIterator<Item = String>) {
        *self.detecting.write().unwrap() = cameras.into_iter().collect();
    }

    pub fn detecting(&self) -> BTreeSet<String> {
        self.detecting.read().unwrap().clone()
    }

    /// Whether Argus makes `camera`'s events now (it has an area and
    /// Argus's detection watches it), so the camera's own are ignored.
    pub fn takes_over(&self, camera: &str) -> bool {
        self.detecting.read().unwrap().contains(camera)
            && self.areas.read().unwrap().contains_key(camera)
    }

    pub fn all(&self) -> BTreeMap<String, Area> {
        self.areas.read().unwrap().clone()
    }

    pub fn get(&self, camera: &str) -> Option<Area> {
        self.areas.read().unwrap().get(camera).cloned()
    }

    /// Sets `camera`'s area; no points clears it.
    pub fn set(&self, camera: &str, points: Area) -> Result<()> {
        if !points.is_empty() {
            if points.len() < 3 {
                bail!("an area needs at least 3 corners");
            }
            if points.len() > MAX_POINTS {
                bail!("an area may have at most {MAX_POINTS} corners");
            }
            if points
                .iter()
                .flatten()
                .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
            {
                bail!("corners must be fractions of the picture, 0 to 1");
            }
        }
        let mut areas = self.areas.write().unwrap();
        if points.is_empty() {
            areas.remove(camera);
        } else {
            areas.insert(camera.to_owned(), points);
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&*areas)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("writing {}", self.path.display()))?;
        self.version.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

/// Whether `p` is inside `area` (even-odd rule).
pub fn contains(area: &[[f32; 2]], p: [f32; 2]) -> bool {
    let mut inside = false;
    let n = area.len();
    for i in 0..n {
        let a = area[i];
        let b = area[(i + n - 1) % n];
        if (a[1] > p[1]) != (b[1] > p[1])
            && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0]
        {
            inside = !inside;
        }
    }
    inside
}

pub mod http {
    //! The car area routes (see the module docs).

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;

    use super::Area;
    use crate::http::{AppState, Role};

    pub async fn list(State(st): State<AppState>) -> Response {
        match &st.car_areas {
            Some(a) => {
                Json(json!({ "areas": a.all(), "detecting": a.detecting() })).into_response()
            }
            None => (StatusCode::NOT_FOUND, "car areas are not enabled").into_response(),
        }
    }

    #[derive(serde::Deserialize)]
    pub struct Body {
        #[serde(default)]
        pub points: Area,
    }

    pub async fn put(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(camera): Path<String>,
        Json(b): Json<Body>,
    ) -> Response {
        if role != Role::Admin {
            return (
                StatusCode::FORBIDDEN,
                "only the main token can change where cars count",
            )
                .into_response();
        }
        let Some(areas) = &st.car_areas else {
            return (StatusCode::NOT_FOUND, "car areas are not enabled").into_response();
        };
        if !st.live.all().any(|s| s.camera == camera) {
            return (StatusCode::NOT_FOUND, "no such camera").into_response();
        }
        match areas.set(&camera, b.points) {
            Ok(()) => Json(json!({ "areas": areas.all(), "detecting": areas.detecting() }))
                .into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: [[f32; 2]; 4] = [[0.2, 0.5], [0.8, 0.5], [0.8, 1.0], [0.2, 1.0]];

    #[test]
    fn inside_and_outside() {
        assert!(contains(&SQUARE, [0.5, 0.75]));
        assert!(!contains(&SQUARE, [0.5, 0.3]), "above it: the street");
        assert!(!contains(&SQUARE, [0.1, 0.75]));
        assert!(!contains(&[], [0.5, 0.5]));
    }

    #[test]
    fn saves_clears_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let a = CarAreas::open(dir.path()).unwrap();
        let v = a.version();
        a.set("driveway", SQUARE.to_vec()).unwrap();
        assert!(a.version() > v);
        assert_eq!(
            CarAreas::open(dir.path()).unwrap().get("driveway"),
            Some(SQUARE.to_vec())
        );
        assert!(!a.takes_over("driveway"), "not watched by detection");
        a.set_detecting(["driveway".to_string()]);
        assert!(a.takes_over("driveway"));
        a.set("driveway", vec![]).unwrap();
        assert!(
            !a.takes_over("driveway"),
            "cleared: back to the camera's own"
        );
        assert_eq!(CarAreas::open(dir.path()).unwrap().get("driveway"), None);
    }

    #[test]
    fn refuses_bad_areas() {
        let dir = tempfile::tempdir().unwrap();
        let a = CarAreas::open(dir.path()).unwrap();
        assert!(a.set("d", vec![[0.1, 0.1], [0.2, 0.2]]).is_err());
        assert!(
            a.set("d", vec![[0.1, 0.1], [0.2, 0.2], [1.5, 0.2]])
                .is_err()
        );
        assert!(
            a.set("d", vec![[0.1, 0.1], [0.2, 0.2], [f32::NAN, 0.2]])
                .is_err()
        );
        assert_eq!(a.get("d"), None);
    }
}
