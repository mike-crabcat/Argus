//! What counts as an event on each camera, set in the app.
//!
//! Per camera:
//!
//! * **Kinds**: which of people, animals and vehicles make events anywhere
//!   in its view (all three unless set). This works whichever detection
//!   makes the camera's events: the camera's own reports are filtered by it
//!   too, so a doorbell can ignore the street's cars.
//! * **Zones**: polygons drawn on its picture, each of which **only allows**
//!   or **blocks** the kinds ticked on it. A thing counts where it touches
//!   the ground (a person's feet, the bottom of a car's box). A block zone
//!   wins over everything; a kind with allow zones counts only inside one of
//!   them, ticked for the camera or not. An allow zone can ask that a thing
//!   *stops* there before it counts (a car pulling into the driveway, not
//!   one passing or a parked one leaving).
//! * **Limits**: per kind, the least confidence and the least height (as a
//!   fraction of the picture) a detection needs to count, which cuts small,
//!   distant and doubtful things.
//!
//! Zones and limits need to know where a thing is and how sure the model
//! is, which only Argus's own detection says (a camera's own detections
//! just say "vehicle"). So a camera with a zone that Argus's detection
//! watches has its events made by Argus at once, with no restart; removing
//! its last zone hands it back to the camera's own detection.
//!
//! Settings live in `<storage root>/zones.json`, polygons in picture
//! fractions (0..1 across and down), so they suit any stream size. A
//! `car-areas.json` from before (one driveway area per camera) becomes a
//! "Driveway" zone that only allows vehicles that stop there.
//!
//! * `GET /api/zones` (any token): `{"cameras": {camera: rules},
//!   "detecting": [camera, ...]}`, `detecting` being the cameras Argus's
//!   detection watches (the only ones zones and limits work on).
//! * `PUT /api/zones/{camera}` (main token): the camera's [`Rules`];
//!   an empty body object resets it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// A polygon in picture fractions.
pub type Area = Vec<[f32; 2]>;

/// Most corners a zone may have.
pub const MAX_POINTS: usize = 64;
/// Most zones a camera may have.
pub const MAX_ZONES: usize = 16;
/// The kinds of thing rules are about (the detector's labels).
pub const KINDS: [&str; 3] = ["person", "animal", "vehicle"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The ticked kinds count only inside this zone (or another allow zone).
    #[default]
    Allow,
    /// The ticked kinds never count inside this zone.
    Block,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Zone {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mode: Mode,
    pub kinds: BTreeSet<String>,
    /// Allow zones: a thing counts only once it has come in from outside
    /// and stood still here for a few seconds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub must_stop: bool,
    pub points: Area,
}

/// The least a detection of one kind needs to count. Zero: no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    /// The model's confidence, 0..1.
    #[serde(default)]
    pub min_score: f32,
    /// The box's height as a fraction of the picture's, 0..1.
    #[serde(default)]
    pub min_height: f32,
}

/// One camera's rules.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rules {
    /// Kinds that count anywhere in view; None: all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<Zone>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limits: BTreeMap<String, Limit>,
}

/// Whether a detection counts where and as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Yes,
    /// Inside an allow zone that wants it to stop first.
    IfItStops,
    No,
}

impl Rules {
    pub fn is_default(&self) -> bool {
        self == &Rules::default()
    }

    /// Whether `kind` counts anywhere in view (before zones).
    pub fn records(&self, kind: &str) -> bool {
        match &self.kinds {
            Some(k) => !KINDS.contains(&kind) || k.contains(kind),
            None => true,
        }
    }

    /// Whether a `kind` with `score`, standing at `at` (picture fractions)
    /// in a box `height` (fraction of the picture) tall, counts.
    pub fn judge(&self, kind: &str, score: f32, height: f32, at: [f32; 2]) -> Verdict {
        if let Some(l) = self.limits.get(kind)
            && (score < l.min_score || height < l.min_height)
        {
            return Verdict::No;
        }
        let about = |z: &&Zone| z.kinds.contains(kind);
        if self
            .zones
            .iter()
            .filter(about)
            .any(|z| z.mode == Mode::Block && contains(&z.points, at))
        {
            return Verdict::No;
        }
        let mut allows = self
            .zones
            .iter()
            .filter(about)
            .filter(|z| z.mode == Mode::Allow)
            .peekable();
        if allows.peek().is_none() {
            return if self.records(kind) {
                Verdict::Yes
            } else {
                Verdict::No
            };
        }
        let mut verdict = Verdict::No;
        for z in allows {
            if contains(&z.points, at) {
                if !z.must_stop {
                    return Verdict::Yes;
                }
                verdict = Verdict::IfItStops;
            }
        }
        verdict
    }

    /// Checks and tidies rules from the app.
    fn check(mut self) -> Result<Self> {
        let kind = |k: &String| -> Result<()> {
            if !KINDS.contains(&k.as_str()) {
                bail!("unknown kind {k:?} (person, animal or vehicle)");
            }
            Ok(())
        };
        if let Some(k) = &self.kinds {
            k.iter().try_for_each(kind)?;
        }
        if self.zones.len() > MAX_ZONES {
            bail!("a camera may have at most {MAX_ZONES} zones");
        }
        for z in &mut self.zones {
            z.kinds.iter().try_for_each(kind)?;
            if z.kinds.is_empty() {
                bail!("tick at least one kind on each zone");
            }
            if z.points.len() < 3 {
                bail!("a zone needs at least 3 corners");
            }
            if z.points.len() > MAX_POINTS {
                bail!("a zone may have at most {MAX_POINTS} corners");
            }
            if z.points
                .iter()
                .flatten()
                .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
            {
                bail!("corners must be fractions of the picture, 0 to 1");
            }
            z.name = z.name.trim().chars().take(40).collect();
            if z.mode == Mode::Block {
                z.must_stop = false;
            }
        }
        for (k, l) in &mut self.limits {
            kind(k)?;
            for v in [l.min_score, l.min_height] {
                if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                    bail!("limits are fractions, 0 to 1");
                }
            }
        }
        self.limits.retain(|_, l| *l != Limit::default());
        if self.kinds.as_ref().is_some_and(|k| k.len() == KINDS.len()) {
            self.kinds = None;
        }
        Ok(self)
    }
}

pub struct Zones {
    path: PathBuf,
    cameras: RwLock<BTreeMap<String, Rules>>,
    version: AtomicU64,
    /// Cameras Argus's own detection watches (with a model).
    detecting: RwLock<BTreeSet<String>>,
}

impl Zones {
    /// Loads `zones.json` from `root` (or a `car-areas.json` from before),
    /// or starts with none.
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join("zones.json");
        let cameras = match read::<BTreeMap<String, Rules>>(&path)? {
            Some(c) => c,
            None => match read::<BTreeMap<String, Area>>(&root.join("car-areas.json"))? {
                Some(areas) => {
                    let c = areas
                        .into_iter()
                        .map(|(cam, points)| {
                            let zone = Zone {
                                name: "Driveway".into(),
                                mode: Mode::Allow,
                                kinds: BTreeSet::from(["vehicle".to_string()]),
                                must_stop: true,
                                points,
                            };
                            (
                                cam,
                                Rules {
                                    zones: vec![zone],
                                    ..Rules::default()
                                },
                            )
                        })
                        .collect();
                    write(&path, &c)?;
                    c
                }
                None => BTreeMap::new(),
            },
        };
        Ok(Self {
            path,
            cameras: RwLock::new(cameras),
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

    /// Whether Argus makes `camera`'s events now (it has a zone and
    /// Argus's detection watches it), so the camera's own are ignored.
    pub fn takes_over(&self, camera: &str) -> bool {
        self.detecting.read().unwrap().contains(camera)
            && self
                .cameras
                .read()
                .unwrap()
                .get(camera)
                .is_some_and(|r| !r.zones.is_empty())
    }

    /// Whether the camera's own `label` detections make events.
    pub fn records(&self, camera: &str, label: &str) -> bool {
        self.cameras
            .read()
            .unwrap()
            .get(camera)
            .is_none_or(|r| r.records(label))
    }

    pub fn all(&self) -> BTreeMap<String, Rules> {
        self.cameras.read().unwrap().clone()
    }

    pub fn get(&self, camera: &str) -> Rules {
        self.cameras
            .read()
            .unwrap()
            .get(camera)
            .cloned()
            .unwrap_or_default()
    }

    /// Sets `camera`'s rules; the defaults clear them.
    pub fn set(&self, camera: &str, rules: Rules) -> Result<Rules> {
        let rules = rules.check()?;
        let mut cameras = self.cameras.write().unwrap();
        if rules.is_default() {
            cameras.remove(camera);
        } else {
            cameras.insert(camera.to_owned(), rules.clone());
        }
        write(&self.path, &cameras)?;
        self.version.fetch_add(1, Ordering::AcqRel);
        Ok(rules)
    }
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)
            .with_context(|| format!("reading {}", path.display()))
            .map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write(path: &Path, cameras: &BTreeMap<String, Rules>) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(cameras)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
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
    //! The zone routes (see the module docs).

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;

    use super::Rules;
    use crate::http::{AppState, Role};

    fn body(z: &super::Zones) -> Response {
        Json(json!({ "cameras": z.all(), "detecting": z.detecting() })).into_response()
    }

    pub async fn list(State(st): State<AppState>) -> Response {
        match &st.zones {
            Some(z) => body(z),
            None => (StatusCode::NOT_FOUND, "zones are not enabled").into_response(),
        }
    }

    pub async fn put(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(camera): Path<String>,
        Json(rules): Json<Rules>,
    ) -> Response {
        if role != Role::Admin {
            return (
                StatusCode::FORBIDDEN,
                "only the main token can change what counts",
            )
                .into_response();
        }
        let Some(zones) = &st.zones else {
            return (StatusCode::NOT_FOUND, "zones are not enabled").into_response();
        };
        if !st.live.all().any(|s| s.camera == camera) {
            return (StatusCode::NOT_FOUND, "no such camera").into_response();
        }
        match zones.set(&camera, rules) {
            Ok(_) => body(zones),
            Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: [[f32; 2]; 4] = [[0.2, 0.5], [0.8, 0.5], [0.8, 1.0], [0.2, 1.0]];
    const TOP: [[f32; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 0.3], [0.0, 0.3]];

    fn kinds(k: &[&str]) -> BTreeSet<String> {
        k.iter().map(|s| s.to_string()).collect()
    }

    fn zone(mode: Mode, k: &[&str], must_stop: bool, points: &[[f32; 2]]) -> Zone {
        Zone {
            name: String::new(),
            mode,
            kinds: kinds(k),
            must_stop,
            points: points.to_vec(),
        }
    }

    #[test]
    fn inside_and_outside() {
        assert!(contains(&SQUARE, [0.5, 0.75]));
        assert!(!contains(&SQUARE, [0.5, 0.3]), "above it: the street");
        assert!(!contains(&SQUARE, [0.1, 0.75]));
        assert!(!contains(&[], [0.5, 0.5]));
    }

    #[test]
    fn kinds_zones_and_limits() {
        let street = [0.5, 0.2];
        let drive = [0.5, 0.75];
        // No rules: everything counts.
        let r = Rules::default();
        assert_eq!(r.judge("vehicle", 0.9, 0.1, street), Verdict::Yes);

        // A doorbell: people and animals only.
        let r = Rules {
            kinds: Some(kinds(&["person", "animal"])),
            ..Rules::default()
        };
        assert!(!r.records("vehicle") && r.records("person"));
        assert!(r.records("motion"), "labels rules don't know pass");
        assert_eq!(r.judge("vehicle", 0.9, 0.1, drive), Verdict::No);
        assert_eq!(r.judge("person", 0.9, 0.1, street), Verdict::Yes);

        // A driveway: cars only when they stop in it; people anywhere but
        // the footpath; small people don't count.
        let r = Rules {
            kinds: Some(kinds(&["person", "animal"])),
            zones: vec![
                zone(Mode::Allow, &["vehicle"], true, &SQUARE),
                zone(Mode::Block, &["person"], false, &TOP),
            ],
            limits: BTreeMap::from([(
                "person".to_string(),
                Limit {
                    min_score: 0.6,
                    min_height: 0.1,
                },
            )]),
        };
        assert_eq!(r.judge("vehicle", 0.9, 0.2, street), Verdict::No);
        assert_eq!(r.judge("vehicle", 0.9, 0.2, drive), Verdict::IfItStops);
        assert_eq!(r.judge("person", 0.9, 0.2, drive), Verdict::Yes);
        assert_eq!(r.judge("person", 0.9, 0.2, street), Verdict::No, "blocked");
        assert_eq!(r.judge("person", 0.5, 0.2, drive), Verdict::No, "unsure");
        assert_eq!(r.judge("person", 0.9, 0.05, drive), Verdict::No, "small");

        // An allow zone without stopping lets a kind in, ticked or not;
        // a block zone over it wins.
        let r = Rules {
            kinds: Some(kinds(&[])),
            zones: vec![
                zone(Mode::Allow, &["animal"], false, &SQUARE),
                zone(
                    Mode::Block,
                    &["animal"],
                    false,
                    &[[0.4, 0.6], [0.6, 0.6], [0.5, 0.9]],
                ),
            ],
            ..Rules::default()
        };
        assert_eq!(r.judge("animal", 0.9, 0.1, [0.25, 0.9]), Verdict::Yes);
        assert_eq!(r.judge("animal", 0.9, 0.1, [0.5, 0.7]), Verdict::No);
        assert_eq!(r.judge("person", 0.9, 0.1, [0.25, 0.9]), Verdict::No);
    }

    #[test]
    fn saves_clears_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let z = Zones::open(dir.path()).unwrap();
        let v = z.version();
        let rules = Rules {
            zones: vec![zone(Mode::Allow, &["vehicle"], true, &SQUARE)],
            ..Rules::default()
        };
        z.set("driveway", rules.clone()).unwrap();
        assert!(z.version() > v);
        assert_eq!(Zones::open(dir.path()).unwrap().get("driveway"), rules);
        assert!(!z.takes_over("driveway"), "not watched by detection");
        z.set_detecting(["driveway".to_string(), "doorbell".to_string()]);
        assert!(z.takes_over("driveway"));

        // Kinds alone don't hand a camera over.
        let door = Rules {
            kinds: Some(kinds(&["person", "animal"])),
            ..Rules::default()
        };
        z.set("doorbell", door).unwrap();
        assert!(!z.takes_over("doorbell"));
        assert!(!z.records("doorbell", "vehicle"));
        assert!(z.records("garage", "vehicle"));

        z.set("driveway", Rules::default()).unwrap();
        assert!(
            !z.takes_over("driveway"),
            "cleared: back to the camera's own"
        );
        let again = Zones::open(dir.path()).unwrap();
        assert_eq!(again.get("driveway"), Rules::default());
        assert!(!again.all().contains_key("driveway"));
    }

    #[test]
    fn a_driveway_area_from_before_becomes_a_zone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("car-areas.json"),
            serde_json::to_vec(&BTreeMap::from([("driveway", SQUARE.to_vec())])).unwrap(),
        )
        .unwrap();
        let z = Zones::open(dir.path()).unwrap();
        let r = z.get("driveway");
        assert_eq!(r.kinds, None);
        assert_eq!(r.zones.len(), 1);
        assert_eq!(r.zones[0].name, "Driveway");
        assert!(r.zones[0].must_stop);
        assert_eq!(r.zones[0].points, SQUARE.to_vec());
        assert!(dir.path().join("zones.json").exists());
        // From then on zones.json is what counts.
        z.set("driveway", Rules::default()).unwrap();
        assert!(Zones::open(dir.path()).unwrap().all().is_empty());
    }

    #[test]
    fn refuses_bad_rules() {
        let dir = tempfile::tempdir().unwrap();
        let z = Zones::open(dir.path()).unwrap();
        let with = |zone: Zone| Rules {
            zones: vec![zone],
            ..Rules::default()
        };
        let tri = [[0.1, 0.1], [0.2, 0.2], [0.1, 0.3]];
        assert!(
            z.set("d", with(zone(Mode::Allow, &["vehicle"], false, &tri[..2])))
                .is_err()
        );
        assert!(
            z.set(
                "d",
                with(zone(
                    Mode::Allow,
                    &["vehicle"],
                    false,
                    &[[0.1, 0.1], [0.2, 0.2], [1.5, 0.2]]
                ))
            )
            .is_err()
        );
        assert!(
            z.set("d", with(zone(Mode::Allow, &[], false, &tri)))
                .is_err()
        );
        assert!(
            z.set("d", with(zone(Mode::Allow, &["boat"], false, &tri)))
                .is_err()
        );
        let bad_limit = Rules {
            limits: BTreeMap::from([(
                "person".to_string(),
                Limit {
                    min_score: 2.0,
                    min_height: 0.0,
                },
            )]),
            ..Rules::default()
        };
        assert!(z.set("d", bad_limit).is_err());
        assert!(z.all().is_empty());
        // All kinds ticked is the same as not set; zero limits are dropped.
        let r = z
            .set(
                "d",
                Rules {
                    kinds: Some(kinds(&KINDS)),
                    limits: BTreeMap::from([("person".to_string(), Limit::default())]),
                    ..Rules::default()
                },
            )
            .unwrap();
        assert!(r.is_default());
        assert!(z.all().is_empty());
    }
}
