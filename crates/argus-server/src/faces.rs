//! Knowing people by their face.
//!
//! Each person in the household can teach Argus their face on the fridge
//! or their phone: six pictures from the front camera, looking straight,
//! to each side, up and down. Argus keeps a fingerprint of each (see
//! [`argus_detect::face`]) and a small picture of the face.
//!
//! When something happens at one of the cameras chosen for recognition
//! (the doorbell camera unless Set up says otherwise), Argus takes a
//! picture from the camera once a second for a few seconds, finds the
//! faces, and compares them with everyone's. What it decides is kept with
//! the event (`events/{id}/who.json`, and the face in `face.jpg`), so it
//! goes when the event's stills go: Argus never keeps a stranger's face
//! longer than the event itself.
//!
//! A name is only given when Argus is sure: [`Level::Sure`] says "Sarah",
//! [`Level::Probably`] says "probably Sarah" and asks, anything less is
//! "someone". Confirming ("yes, that's Sarah") teaches Argus that face too.
//!
//! Nothing here leaves the house. The models are downloaded once from
//! GitHub into `<storage>/faces/` and run on the detection GPU (or the
//! CPU).
//!
//! HTTP:
//! * `GET /api/faces` (any token): on/off, cameras, models, who is enrolled.
//! * `PUT /api/faces/settings` (main token): `{enabled, cameras}`.
//! * `POST /api/faces/models/fetch` (main token): download the models.
//! * `POST /api/faces/enrol/{person}` (main token, the fridge, or the
//!   person's own phone): one JPEG from the front camera in; what Argus
//!   saw and what it still needs out.
//! * `POST /api/faces/enrol/{person}/save`, `DELETE /api/faces/enrol/{person}`.
//! * `DELETE /api/faces/people/{person}`: forget a face.
//! * `GET /api/faces/crops/{person}/{id}` (main token): a learned face.
//! * `POST /api/faces/events/{id}/confirm` (any token): `{person}` (or null
//!   for "not them").

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use argus_detect::decode::Picture;
use argus_detect::face::{self, Face, Pose};
use argus_detect::model::Device;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tracing::{debug, info, warn};

use crate::stills::StillSource;

/// Where the models come from.
pub const DETECTOR_URL: &str =
    "https://github.com/yakhyo/uniface/releases/download/weights/retinaface_mv2.onnx";
pub const FINGERPRINT_URL: &str =
    "https://github.com/yakhyo/auraface-onnx/releases/download/weights/auraface_r100.onnx";
const DETECTOR_FILE: &str = "detector.onnx";
const FINGERPRINT_FILE: &str = "fingerprint.onnx";

/// Fingerprints kept per person; the oldest confirmed ones go first.
const MAX_SAMPLES: usize = 30;
/// Pictures taken per event, one a second.
const PASS_FRAMES: u32 = 8;
const PASS_EVERY: Duration = Duration::from_secs(1);
/// How far back a pass looks first, and how often in that time (us).
const LOOK_BACK_US: i64 = 5_000_000;
const LOOK_BACK_EVERY_US: i64 = 250_000;

/// What a pass has seen so far.
#[derive(Default)]
struct PassState {
    frames: Vec<(Option<String>, f32)>,
    best: Option<(f32, Vec<f32>, Vec<u8>)>,
    written: Option<(Option<String>, Level)>,
    done: bool,
}
/// Smaller faces (eye to eye, in pixels) are too small to tell apart.
const MIN_EYES: f32 = 18.0;
/// At enrolment the face should fill more of the picture.
const ENROL_MIN_EYES: f32 = 40.0;
/// Blurrier crops are left out.
const MIN_SHARP: f32 = 20.0;
/// Darker crops are left out at enrolment.
const MIN_BRIGHT: f32 = 45.0;
/// The angles an enrolment collects, in order of asking.
const ENROL_POSES: [Pose; 6] = [
    Pose::Straight,
    Pose::Left,
    Pose::Right,
    Pose::Up,
    Pose::Down,
    Pose::Straight,
];
/// An enrolment nobody has touched for this long is dropped.
const ENROL_IDLE_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Cameras that look for faces; empty: the doorbell camera.
    #[serde(default)]
    pub cameras: Vec<String>,
    /// Similarity for a name (0..1).
    #[serde(default = "default_sure")]
    pub sure: f32,
    /// Similarity for "probably".
    #[serde(default = "default_probably")]
    pub probably: f32,
}

fn yes() -> bool {
    true
}
fn default_sure() -> f32 {
    0.5
}
fn default_probably() -> f32 {
    0.35
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: true,
            cameras: Vec::new(),
            sure: default_sure(),
            probably: default_probably(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SettingsEdit {
    pub enabled: Option<bool>,
    pub cameras: Option<Vec<String>>,
}

/// Fingerprints as base64 of little-endian f32s, to keep the files small.
mod b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[f32], s: S) -> Result<S::Ok, S::Error> {
        let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<f32>, D::Error> {
        let s = String::deserialize(d)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(s)
            .map_err(serde::de::Error::custom)?;
        Ok(bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Taught at enrolment.
    Enrol,
    /// From an event someone confirmed.
    Confirmed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub id: String,
    #[serde(with = "b64")]
    pub emb: Vec<f32>,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pose: Option<String>,
    /// The event it came from, if confirmed from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<i64>,
    pub created_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Library {
    #[serde(default)]
    people: BTreeMap<String, Vec<Sample>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Sure,
    Probably,
    Unknown,
}

/// Who Argus thinks an event's person is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Who {
    pub person: Option<String>,
    pub level: Level,
    /// Best similarity to that person.
    pub score: f32,
    /// Pictures with a usable face.
    pub frames: u32,
    /// Someone said who it is (or that it isn't who Argus thought).
    #[serde(default)]
    pub confirmed: bool,
    /// The person's name when this was written (names can change later).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The best face's fingerprint, for confirming later.
    #[serde(with = "b64", default)]
    pub emb: Vec<f32>,
}

/// A face found in a picture, ready to compare.
#[derive(Clone, Debug)]
pub struct Found {
    pub face: Face,
    /// Lined up, [`face::CROP`] square RGB.
    pub crop: Vec<u8>,
    pub emb: Vec<f32>,
    pub sharp: f32,
    pub bright: f32,
}

/// Something that finds and fingerprints faces: the models, or a fake in
/// tests.
pub trait Analyzer: Send {
    fn analyze(&mut self, p: &Picture) -> Result<Vec<Found>>;
}

struct Models {
    detector: face::FaceDetector,
    fingerprint: face::FaceEmbedder,
}

impl Analyzer for Models {
    fn analyze(&mut self, p: &Picture) -> Result<Vec<Found>> {
        let mut faces = self.detector.detect(p)?;
        // The three biggest faces are plenty.
        faces.sort_by(|a, b| b.eye_distance().total_cmp(&a.eye_distance()));
        faces.truncate(3);
        let crops: Vec<Vec<u8>> = faces.iter().map(|f| face::align(p, f)).collect();
        let embs = self
            .fingerprint
            .embed(&crops.iter().map(Vec::as_slice).collect::<Vec<_>>())?;
        Ok(faces
            .into_iter()
            .zip(crops)
            .zip(embs)
            .map(|((face, crop), emb)| Found {
                sharp: face::sharpness(&crop),
                bright: face::brightness(&crop),
                face,
                crop,
                emb,
            })
            .collect())
    }
}

type Job = (Picture, oneshot::Sender<Result<Vec<Found>>>);
type Factory = Box<dyn Fn() -> Result<Box<dyn Analyzer>> + Send + Sync>;

/// What one enrolment picture showed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EnrolStep {
    /// "ok" (kept), "hold" (fine, but that angle is done), "no_face",
    /// "two_faces", "closer", "dark", "blurry", "someone_else", "straight"
    /// (look at the camera first).
    pub hint: &'static str,
    /// The face's angle, if one was seen.
    pub pose: Option<&'static str>,
    /// Angles still wanted, in order.
    pub need: Vec<&'static str>,
    /// Pictures kept so far.
    pub have: usize,
    pub done: bool,
    /// Where the face was (0..1 of the picture), for drawing.
    pub bbox: Option<[f32; 4]>,
}

struct Enrol {
    last_ms: i64,
    kept: Vec<(Pose, Vec<f32>, Vec<u8>)>,
    /// The person's own nose height looking straight (see
    /// [`Face::turn`]).
    base_pitch: Option<f32>,
}

impl Enrol {
    fn need(&self) -> Vec<Pose> {
        let mut left: Vec<Pose> = ENROL_POSES.to_vec();
        for (p, ..) in &self.kept {
            if let Some(i) = left.iter().position(|x| x == p) {
                left.remove(i);
            }
        }
        left
    }
}

/// The pose relative to the person's own straight-ahead.
fn relative_pose(f: &Face, base_pitch: Option<f32>) -> Pose {
    let (yaw, pitch) = f.turn();
    if yaw <= -0.18 {
        return Pose::Left;
    }
    if yaw >= 0.18 {
        return Pose::Right;
    }
    match base_pitch {
        Some(b) if pitch - b <= -0.10 => Pose::Up,
        Some(b) if pitch - b >= 0.12 => Pose::Down,
        Some(_) => Pose::Straight,
        None => f.pose(),
    }
}

/// Decides who a run of pictures shows, from each picture's best match.
pub fn decide(frames: &[(Option<String>, f32)], s: &Settings) -> (Option<String>, Level, f32) {
    let mut by: HashMap<&str, Vec<f32>> = HashMap::new();
    for (p, score) in frames {
        if let Some(p) = p {
            by.entry(p.as_str()).or_default().push(*score);
        }
    }
    let best = by
        .iter()
        .map(|(p, v)| (*p, v.iter().cloned().fold(f32::MIN, f32::max), v))
        .max_by(|a, b| a.1.total_cmp(&b.1));
    let Some((person, top, scores)) = best else {
        return (None, Level::Unknown, 0.0);
    };
    let agree = scores.iter().filter(|&&x| x >= s.probably).count();
    if top >= s.sure && (agree >= 2 || top >= s.sure + 0.1) {
        (Some(person.to_owned()), Level::Sure, top)
    } else if top >= s.probably {
        (Some(person.to_owned()), Level::Probably, top)
    } else {
        (None, Level::Unknown, top)
    }
}

/// Decodes a JPEG into a picture.
pub fn picture(jpeg: &[u8]) -> Result<Picture> {
    let img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .context("not a JPEG Argus can read")?
        .to_rgb8();
    Ok(Picture {
        width: img.width(),
        height: img.height(),
        rgb: img.into_raw(),
        wall_us: 0,
    })
}

fn jpeg(rgb: image::RgbImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&rgb)?;
    Ok(out)
}

/// A lined-up crop as a JPEG.
fn crop_jpeg(crop: &[u8]) -> Result<Vec<u8>> {
    let img = image::RgbImage::from_raw(face::CROP as u32, face::CROP as u32, crop.to_vec())
        .context("crop size")?;
    jpeg(img)
}

/// The face with some room around it, 160 pixels square, for showing.
fn face_jpeg(p: &Picture, f: &Face) -> Result<Vec<u8>> {
    let [l, t, r, b] = f.bbox;
    let side = ((r - l).max(b - t) * 1.6).max(8.0);
    let (cx, cy) = ((l + r) / 2.0, (t + b) / 2.0);
    let x0 = (cx - side / 2.0).clamp(0.0, (p.width as f32 - 1.0).max(0.0)) as u32;
    let y0 = (cy - side / 2.0).clamp(0.0, (p.height as f32 - 1.0).max(0.0)) as u32;
    let w = (side as u32).min(p.width - x0).max(1);
    let h = (side as u32).min(p.height - y0).max(1);
    let img = image::RgbImage::from_raw(p.width, p.height, p.rgb.clone()).context("size")?;
    let cut = image::imageops::crop_imm(&img, x0, y0, w, h).to_image();
    jpeg(image::imageops::resize(
        &cut,
        160,
        160,
        image::imageops::FilterType::Triangle,
    ))
}

fn random_id() -> String {
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).unwrap_or_default();
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub struct Faces {
    dir: PathBuf,
    events: PathBuf,
    device: Device,
    settings: Mutex<Settings>,
    library: Mutex<Library>,
    factory: Factory,
    worker: Mutex<Option<std::sync::mpsc::SyncSender<Job>>>,
    load_error: Mutex<Option<String>>,
    fetching: Mutex<Option<String>>,
    enrols: Mutex<HashMap<String, Enrol>>,
    /// Per camera, the events the running pass is for.
    passes: Mutex<HashMap<String, Vec<i64>>>,
    results: Mutex<HashMap<i64, Who>>,
    changed: Notify,
    sources: Mutex<HashMap<String, Arc<dyn StillSource>>>,
    /// Cameras' last seconds of video, for looking back.
    recent: Mutex<HashMap<String, Arc<crate::recent::RecentVideo>>>,
    home: OnceLock<Arc<crate::home::Home>>,
    http: reqwest::Client,
    /// Time between pictures in a pass ([`PASS_EVERY`]; shorter in tests).
    every: Mutex<Duration>,
}

impl Faces {
    /// Opens (or starts) the face library under `root`, running the models
    /// on `device` once they are downloaded.
    pub fn open(root: &Path, device: Device) -> Result<Arc<Self>> {
        let dir = root.join("faces");
        let (d, f) = (dir.join(DETECTOR_FILE), dir.join(FINGERPRINT_FILE));
        let factory: Factory = Box::new(move || {
            Ok(Box::new(Models {
                detector: face::FaceDetector::open(&d, device)?,
                fingerprint: face::FaceEmbedder::open(&f, device)?,
            }) as Box<dyn Analyzer>)
        });
        Self::with_factory(root, device, factory)
    }

    /// As [`Self::open`], with models made by `factory` (tests).
    pub fn with_factory(root: &Path, device: Device, factory: Factory) -> Result<Arc<Self>> {
        let dir = root.join("faces");
        std::fs::create_dir_all(dir.join("crops"))
            .with_context(|| format!("making {}", dir.display()))?;
        let read = |name: &str| -> Result<Option<Vec<u8>>> {
            match std::fs::read(dir.join(name)) {
                Ok(b) => Ok(Some(b)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("reading {name}")),
            }
        };
        let settings = match read("settings.json")? {
            Some(b) => serde_json::from_slice(&b).context("reading faces/settings.json")?,
            None => Settings::default(),
        };
        let library = match read("library.json")? {
            Some(b) => serde_json::from_slice(&b).context("reading faces/library.json")?,
            None => Library::default(),
        };
        Ok(Arc::new(Faces {
            events: root.join("events"),
            dir,
            device,
            settings: Mutex::new(settings),
            library: Mutex::new(library),
            factory,
            worker: Mutex::new(None),
            load_error: Mutex::new(None),
            fetching: Mutex::new(None),
            enrols: Mutex::new(HashMap::new()),
            passes: Mutex::new(HashMap::new()),
            results: Mutex::new(HashMap::new()),
            changed: Notify::new(),
            sources: Mutex::new(HashMap::new()),
            recent: Mutex::new(HashMap::new()),
            home: OnceLock::new(),
            every: Mutex::new(PASS_EVERY),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(600))
                .user_agent("argus")
                .build()?,
        }))
    }

    /// The household (for the doorbell camera and who exists).
    pub fn set_home(&self, home: Arc<crate::home::Home>) {
        let _ = self.home.set(home);
    }

    /// Where pictures of `camera` come from.
    pub fn add_source(&self, camera: &str, source: Arc<dyn StillSource>) {
        self.sources
            .lock()
            .unwrap()
            .insert(camera.to_owned(), source);
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let tmp = self.dir.join(format!("{name}.tmp"));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, self.dir.join(name))?;
        Ok(())
    }

    fn save_library(&self, lib: &Library) -> Result<()> {
        self.write("library.json", &serde_json::to_vec(lib)?)
    }

    pub fn edit(&self, e: &SettingsEdit) -> Result<Settings> {
        let mut cur = self.settings.lock().unwrap();
        let mut next = cur.clone();
        if let Some(on) = e.enabled {
            next.enabled = on;
        }
        if let Some(c) = &e.cameras {
            if let Some(h) = self.home.get() {
                for cam in c {
                    anyhow::ensure!(h.cameras().contains(cam), "there's no camera called {cam}");
                }
            }
            next.cameras = c.clone();
        }
        self.write("settings.json", &serde_json::to_vec_pretty(&next)?)?;
        *cur = next.clone();
        Ok(next)
    }

    /// The cameras that look for faces now.
    pub fn cameras(&self) -> Vec<String> {
        let s = self.settings();
        if !s.cameras.is_empty() {
            return s.cameras;
        }
        self.home
            .get()
            .and_then(|h| h.settings().doorbell)
            .into_iter()
            .collect()
    }

    fn models_present(&self) -> (bool, bool) {
        (
            self.dir.join(DETECTOR_FILE).is_file(),
            self.dir.join(FINGERPRINT_FILE).is_file(),
        )
    }

    /// Whether faces can be looked for now.
    pub fn ready(&self) -> bool {
        let (d, f) = self.models_present();
        d && f && self.load_error.lock().unwrap().is_none()
    }

    pub fn status(&self, admin: bool) -> Value {
        let s = self.settings();
        let (d, f) = self.models_present();
        let lib = self.library.lock().unwrap();
        let people: serde_json::Map<String, Value> = lib
            .people
            .iter()
            .map(|(p, v)| {
                let enrolled = v
                    .iter()
                    .filter(|s| s.source == Source::Enrol)
                    .map(|s| s.created_ms)
                    .max();
                let mut o = json!({
                    "samples": v.len(),
                    "enrolled_ms": enrolled,
                    "confirmed": v.iter().filter(|s| s.source == Source::Confirmed).count(),
                });
                if admin {
                    o["crops"] = json!(v.iter().map(|s| &s.id).collect::<Vec<_>>());
                }
                (p.clone(), o)
            })
            .collect();
        json!({
            "enabled": s.enabled,
            "cameras": s.cameras,
            "watching": self.cameras(),
            "sure": s.sure,
            "probably": s.probably,
            "models": {"detector": d, "fingerprint": f},
            "ready": self.ready(),
            "fetching": *self.fetching.lock().unwrap(),
            "error": *self.load_error.lock().unwrap(),
            "device": match self.device { Device::Cpu => "cpu".to_owned(), Device::Cuda(n) => format!("cuda:{n}") },
            "people": people,
        })
    }

    /// The worker thread, started on first use.
    fn worker(&self) -> Result<std::sync::mpsc::SyncSender<Job>> {
        let mut w = self.worker.lock().unwrap();
        if let Some(tx) = w.as_ref() {
            return Ok(tx.clone());
        }
        let (d, f) = self.models_present();
        if !(d && f) {
            bail!("the face models aren't downloaded yet");
        }
        let mut analyzer = match (self.factory)() {
            Ok(a) => a,
            Err(e) => {
                let msg = format!("{e:#}");
                *self.load_error.lock().unwrap() = Some(msg.clone());
                bail!(msg);
            }
        };
        info!(device = ?self.device, "faces: models loaded");
        let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(8);
        std::thread::Builder::new()
            .name("faces".into())
            .spawn(move || {
                for (p, reply) in rx {
                    let _ = reply.send(analyzer.analyze(&p));
                }
            })?;
        *w = Some(tx.clone());
        Ok(tx)
    }

    /// Finds and fingerprints the faces in `p`.
    pub async fn analyze(&self, p: Picture) -> Result<Vec<Found>> {
        let tx = self.worker()?;
        let (reply, rx) = oneshot::channel();
        tx.try_send((p, reply))
            .map_err(|_| anyhow::anyhow!("face recognition is busy"))?;
        rx.await.context("the face worker stopped")?
    }

    /// The person whose face is most like `emb`, and how alike.
    pub fn identify(&self, emb: &[f32]) -> Option<(String, f32)> {
        let lib = self.library.lock().unwrap();
        lib.people
            .iter()
            .filter_map(|(p, v)| {
                v.iter()
                    .map(|s| face::similarity_of(&s.emb, emb))
                    .max_by(f32::total_cmp)
                    .map(|best| (p.clone(), best))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }

    fn person_exists(&self, person: &str) -> bool {
        match self.home.get() {
            Some(h) => h.person(person).is_some(),
            None => valid_id(person),
        }
    }

    // --- Enrolment ---

    /// Looks at one enrolment picture of `person`.
    pub async fn enrol_frame(&self, person: &str, jpeg: Vec<u8>, now_ms: i64) -> Result<EnrolStep> {
        anyhow::ensure!(self.person_exists(person), "there's no such person");
        let p = tokio::task::spawn_blocking(move || picture(&jpeg)).await??;
        let (w, h) = (p.width as f32, p.height as f32);
        let found = self.analyze(p).await?;
        let mut enrols = self.enrols.lock().unwrap();
        enrols.retain(|_, e| now_ms - e.last_ms < ENROL_IDLE_MS);
        let e = enrols.entry(person.to_owned()).or_insert_with(|| Enrol {
            last_ms: now_ms,
            kept: Vec::new(),
            base_pitch: None,
        });
        e.last_ms = now_ms;
        let step = |e: &Enrol, hint, pose: Option<Pose>, f: Option<&Face>| EnrolStep {
            hint,
            pose: pose.map(Pose::name),
            need: e.need().into_iter().map(Pose::name).collect(),
            have: e.kept.len(),
            done: e.need().is_empty(),
            bbox: f.map(|f| [f.bbox[0] / w, f.bbox[1] / h, f.bbox[2] / w, f.bbox[3] / h]),
        };
        let Some(first) = found.first() else {
            return Ok(step(e, "no_face", None, None));
        };
        let f = &first.face;
        if found
            .get(1)
            .is_some_and(|o| o.face.eye_distance() > f.eye_distance() * 0.6)
        {
            return Ok(step(e, "two_faces", None, Some(f)));
        }
        let pose = relative_pose(f, e.base_pitch);
        if f.eye_distance() < ENROL_MIN_EYES {
            return Ok(step(e, "closer", Some(pose), Some(f)));
        }
        if first.bright < MIN_BRIGHT {
            return Ok(step(e, "dark", Some(pose), Some(f)));
        }
        if first.sharp < MIN_SHARP {
            return Ok(step(e, "blurry", Some(pose), Some(f)));
        }
        if let Some((_, first_emb, _)) = e.kept.first()
            && face::similarity_of(first_emb, &first.emb) < 0.3
        {
            return Ok(step(e, "someone_else", Some(pose), Some(f)));
        }
        if e.base_pitch.is_none() {
            // Start looking straight at the camera.
            if pose != Pose::Straight || f.turn().0.abs() > 0.12 {
                return Ok(step(e, "straight", Some(pose), Some(f)));
            }
            e.base_pitch = Some(f.turn().1);
        }
        if e.need().contains(&pose) {
            // A second straight one only after the others, so the two
            // aren't the same moment.
            let later_straight = pose == Pose::Straight && !e.kept.is_empty();
            if !later_straight || e.need().len() == 1 {
                e.kept.push((pose, first.emb.clone(), first.crop.clone()));
                return Ok(step(e, "ok", Some(pose), Some(f)));
            }
        }
        Ok(step(e, "hold", Some(pose), Some(f)))
    }

    pub fn enrol_cancel(&self, person: &str) {
        self.enrols.lock().unwrap().remove(person);
    }

    /// Keeps a finished enrolment as `person`'s face, in place of any
    /// earlier one.
    pub fn enrol_save(&self, person: &str, now_ms: i64) -> Result<usize> {
        let e = {
            let mut enrols = self.enrols.lock().unwrap();
            match enrols.get(person) {
                Some(e) if e.need().is_empty() => enrols.remove(person).expect("present"),
                Some(_) => bail!("Argus needs a few more angles first"),
                None => bail!("nothing to save; start again"),
            }
        };
        let dir = self.dir.join("crops").join(person);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let mut samples = Vec::new();
        for (pose, emb, crop) in e.kept {
            let id = random_id();
            std::fs::write(dir.join(format!("{id}.jpg")), crop_jpeg(&crop)?)?;
            samples.push(Sample {
                id,
                emb,
                source: Source::Enrol,
                pose: Some(pose.name().to_owned()),
                event: None,
                created_ms: now_ms,
            });
        }
        let n = samples.len();
        let mut lib = self.library.lock().unwrap();
        lib.people.insert(person.to_owned(), samples);
        self.save_library(&lib)?;
        info!(person, samples = n, "faces: enrolled");
        Ok(n)
    }

    /// Forgets `person`'s face entirely. True if there was one.
    pub fn forget(&self, person: &str) -> Result<bool> {
        self.enrol_cancel(person);
        let _ = std::fs::remove_dir_all(self.dir.join("crops").join(person));
        let mut lib = self.library.lock().unwrap();
        let had = lib.people.remove(person).is_some();
        if had {
            self.save_library(&lib)?;
            info!(person, "faces: forgotten");
        }
        Ok(had)
    }

    /// A learned face of `person`, as a JPEG.
    pub fn crop(&self, person: &str, id: &str) -> Option<Vec<u8>> {
        if !valid_id(person) || !valid_id(id) {
            return None;
        }
        std::fs::read(
            self.dir
                .join("crops")
                .join(person)
                .join(format!("{id}.jpg")),
        )
        .ok()
    }

    // --- Events ---

    fn event_dir(&self, id: i64) -> PathBuf {
        self.events.join(id.to_string())
    }

    /// Who an event shows, if Argus has looked.
    pub fn who(&self, id: i64) -> Option<Who> {
        if let Some(w) = self.results.lock().unwrap().get(&id) {
            return Some(w.clone());
        }
        read_who(&self.events, id)
    }

    fn put_who(&self, id: i64, who: &Who, face: Option<&[u8]>) -> Result<()> {
        let mut who = who.clone();
        who.name = match (&who.person, self.home.get()) {
            (Some(p), Some(h)) => h.person(p).map(|p| p.name),
            _ => None,
        };
        let who = &who;
        let d = self.event_dir(id);
        std::fs::create_dir_all(&d)?;
        if let Some(j) = face {
            std::fs::write(d.join("face.jpg"), j)?;
        }
        let tmp = d.join("who.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(who)?)?;
        std::fs::rename(&tmp, d.join("who.json"))?;
        let mut r = self.results.lock().unwrap();
        r.insert(id, who.clone());
        // Only recent ones stay in memory.
        if r.len() > 256 {
            let mut ids: Vec<i64> = r.keys().copied().collect();
            ids.sort();
            for old in &ids[..ids.len() - 128] {
                r.remove(old);
            }
        }
        drop(r);
        self.changed.notify_waiters();
        Ok(())
    }

    /// Waits up to `timeout` for Argus to put a name to event `id`; returns
    /// what it knows then.
    pub async fn wait(&self, id: i64, timeout: Duration) -> Option<Who> {
        let end = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            let now = self.who(id);
            let running = self
                .passes
                .lock()
                .unwrap()
                .values()
                .any(|v| v.contains(&id));
            if now.as_ref().is_some_and(|w| w.level == Level::Sure) || !running && now.is_some() {
                return now;
            }
            if tokio::time::timeout_at(end, notified).await.is_err() {
                return self.who(id);
            }
        }
    }

    /// An event started on `camera`: look for faces, if that camera does.
    pub fn on_event(self: &Arc<Self>, camera: &str, id: i64) {
        if !self.settings().enabled || !self.cameras().iter().any(|c| c == camera) {
            return;
        }
        if !self.ready() || self.library.lock().unwrap().people.is_empty() {
            return;
        }
        let Some(source) = self.sources.lock().unwrap().get(camera).cloned() else {
            return;
        };
        {
            let mut passes = self.passes.lock().unwrap();
            if let Some(v) = passes.get_mut(camera) {
                v.push(id);
                return;
            }
            passes.insert(camera.to_owned(), vec![id]);
        }
        let me = self.clone();
        let camera = camera.to_owned();
        tokio::spawn(async move {
            if let Err(e) = me.pass(&camera, source).await {
                debug!(%camera, "faces: {e:#}");
            }
            me.passes.lock().unwrap().remove(&camera);
            me.changed.notify_waiters();
        });
    }

    async fn pass(&self, camera: &str, source: Arc<dyn StillSource>) -> Result<()> {
        let t0 = tokio::time::Instant::now();
        let every = *self.every.lock().unwrap();
        let mut st = PassState::default();
        // First the seconds before the event: cameras report a person late,
        // often as they turn away.
        let recent = self.recent.lock().unwrap().get(camera).cloned();
        if let Some(r) = recent {
            let since = crate::recorder::now_us() - LOOK_BACK_US;
            let pics =
                tokio::task::spawn_blocking(move || r.pictures(since, LOOK_BACK_EVERY_US)).await?;
            debug!(camera, pictures = pics.len(), "faces: looking back");
            for p in pics {
                if self.consider(camera, p, &mut st, false).await? {
                    break;
                }
            }
        }
        if !st.done {
            for n in 0..PASS_FRAMES {
                tokio::time::sleep_until(t0 + every * n).await;
                let shot = match source.grab().await {
                    Ok(j) => j,
                    Err(e) => {
                        debug!(camera, "faces: no picture: {e:#}");
                        continue;
                    }
                };
                let p = tokio::task::spawn_blocking(move || picture(&shot)).await??;
                if self
                    .consider(camera, p, &mut st, n + 1 == PASS_FRAMES)
                    .await?
                {
                    break;
                }
            }
        }
        if let Some((who, level)) = &st.written {
            info!(
                camera,
                who = who.as_deref().unwrap_or("someone"),
                ?level,
                looks = st.frames.len(),
                "faces: seen"
            );
        }
        Ok(())
    }

    /// One picture of a pass: its best face, scored, and the event's
    /// `who.json` updated when the answer changes. True to stop.
    async fn consider(
        &self,
        camera: &str,
        p: Picture,
        st: &mut PassState,
        last: bool,
    ) -> Result<bool> {
        let found = match self.analyze(p.clone()).await {
            Ok(f) => f,
            Err(e) => {
                warn!(camera, "faces: {e:#}");
                st.done = true;
                return Ok(true);
            }
        };
        let Some(f) = found
            .iter()
            .find(|f| f.face.eye_distance() >= MIN_EYES && f.sharp >= MIN_SHARP)
        else {
            return Ok(false);
        };
        let (person, score) = match self.identify(&f.emb) {
            Some((p, s)) => (Some(p), s),
            None => (None, 0.0),
        };
        st.frames.push((person, score));
        // The face shown is the best match's (or the biggest).
        let size = f.face.eye_distance();
        let rank = score.max(0.0) * 100.0 + size / 1000.0;
        if st.best.as_ref().is_none_or(|b| rank > b.0) {
            let face_jpeg = face_jpeg(&p, &f.face)?;
            st.best = Some((rank, f.emb.clone(), face_jpeg));
        }
        let (who, level, top) = decide(&st.frames, &self.settings());
        let now = (who.clone(), level);
        if st.written.as_ref() != Some(&now) || last {
            let w = Who {
                person: who,
                level,
                score: top,
                frames: st.frames.len() as u32,
                confirmed: false,
                name: None,
                emb: st.best.as_ref().map(|b| b.1.clone()).unwrap_or_default(),
            };
            let ids = self
                .passes
                .lock()
                .unwrap()
                .get(camera)
                .cloned()
                .unwrap_or_default();
            for id in ids {
                self.put_who(id, &w, st.best.as_ref().map(|b| b.2.as_slice()))?;
            }
            st.written = Some(now);
        }
        if level == Level::Sure && st.frames.len() >= 3 {
            st.done = true;
            return Ok(true);
        }
        Ok(false)
    }

    /// Where `camera`'s last seconds of video are kept, for looking back.
    pub fn add_recent(&self, camera: &str, recent: Arc<crate::recent::RecentVideo>) {
        self.recent
            .lock()
            .unwrap()
            .insert(camera.to_owned(), recent);
    }

    /// Someone says event `id` shows `person` (or, with None, not who Argus
    /// thought). A yes teaches Argus that face.
    pub fn confirm(&self, id: i64, person: Option<&str>, now_ms: i64) -> Result<Who> {
        let Some(mut who) = self.who(id) else {
            bail!("Argus didn't see a face in that event");
        };
        let mut lib = self.library.lock().unwrap();
        // Anything learned from this event before is taken back first.
        for v in lib.people.values_mut() {
            v.retain(|s| s.event != Some(id));
        }
        match person {
            Some(p) => {
                anyhow::ensure!(self.person_exists(p), "there's no such person");
                anyhow::ensure!(!who.emb.is_empty(), "that face can't be used");
                let v = lib.people.entry(p.to_owned()).or_default();
                v.push(Sample {
                    id: random_id(),
                    emb: who.emb.clone(),
                    source: Source::Confirmed,
                    pose: None,
                    event: Some(id),
                    created_ms: now_ms,
                });
                while v.len() > MAX_SAMPLES {
                    match v.iter().position(|s| s.source == Source::Confirmed) {
                        Some(i) => {
                            v.remove(i);
                        }
                        None => break,
                    }
                }
                who.person = Some(p.to_owned());
                who.level = Level::Sure;
            }
            None => {
                who.person = None;
                who.level = Level::Unknown;
            }
        }
        who.confirmed = true;
        self.save_library(&lib)?;
        drop(lib);
        self.put_who(id, &who, None)?;
        Ok(who)
    }

    // --- Models ---

    /// Downloads the models (in the background).
    pub fn fetch_models(self: &Arc<Self>) -> Result<()> {
        {
            let mut f = self.fetching.lock().unwrap();
            if f.as_deref() == Some("downloading") {
                return Ok(());
            }
            *f = Some("downloading".into());
        }
        let me = self.clone();
        tokio::spawn(async move {
            let r = async {
                me.download(DETECTOR_URL, DETECTOR_FILE).await?;
                me.download(FINGERPRINT_URL, FINGERPRINT_FILE).await
            }
            .await;
            match r {
                Ok(()) => {
                    *me.load_error.lock().unwrap() = None;
                    *me.worker.lock().unwrap() = None;
                    *me.fetching.lock().unwrap() = None;
                    info!("faces: models downloaded");
                }
                Err(e) => {
                    warn!("faces: downloading the models: {e:#}");
                    *me.fetching.lock().unwrap() = Some(format!("{e:#}"));
                }
            }
        });
        Ok(())
    }

    async fn download(&self, url: &str, name: &str) -> Result<()> {
        let path = self.dir.join(name);
        if path.is_file() {
            return Ok(());
        }
        let mut resp = self.http.get(url).send().await?.error_for_status()?;
        let tmp = self.dir.join(format!("{name}.partial"));
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut n = 0usize;
        use tokio::io::AsyncWriteExt;
        while let Some(chunk) = resp.chunk().await? {
            n += chunk.len();
            anyhow::ensure!(n < 512 << 20, "{name} is far bigger than expected");
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&tmp, &path).await?;
        info!(name, bytes = n, "faces: downloaded a model");
        Ok(())
    }
}

/// Who event `id` shows, from its folder under `events`.
pub fn read_who(events: &Path, id: i64) -> Option<Who> {
    let b = std::fs::read(events.join(id.to_string()).join("who.json")).ok()?;
    serde_json::from_slice(&b).ok()
}

/// The short form of [`Who`] the app shows with an event.
pub fn who_json(events: &Path, id: i64) -> Value {
    match read_who(events, id) {
        Some(w) => json!({
            "person": w.person,
            "name": w.name,
            "level": w.level,
            "confirmed": w.confirmed,
            "face": events.join(id.to_string()).join("face.jpg").is_file()
                .then(|| format!("events/{id}/face.jpg")),
        }),
        None => Value::Null,
    }
}

pub mod http {
    use axum::Json;
    use axum::body::Bytes;
    use axum::extract::{Path, State};
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Response};

    use super::*;
    use crate::devices::DeviceKind;
    use crate::http::{AppState, DeviceId, Role};

    type Fail = (StatusCode, String);

    fn faces(st: &AppState) -> Result<&Arc<Faces>, Fail> {
        st.faces.as_ref().ok_or((
            StatusCode::NOT_FOUND,
            "face recognition isn't running".into(),
        ))
    }

    fn admin(role: &Role) -> Result<(), Fail> {
        if *role == Role::Admin {
            Ok(())
        } else {
            Err((
                StatusCode::FORBIDDEN,
                "only the main sign-in can do that".into(),
            ))
        }
    }

    /// The main sign-in, the fridge, or the person's own phone.
    pub(crate) fn for_person(
        st: &AppState,
        role: &Role,
        device: &Option<axum::Extension<DeviceId>>,
        person: &str,
    ) -> Result<(), Fail> {
        if *role == Role::Admin {
            return Ok(());
        }
        let d = device
            .as_ref()
            .and_then(|d| st.devices.as_ref()?.get(&d.0.0));
        match d {
            Some(d) if d.kind == DeviceKind::Fridge || d.person.as_deref() == Some(person) => {
                Ok(())
            }
            _ => Err((
                StatusCode::FORBIDDEN,
                "only the fridge, their own phone or the main sign-in can do that".into(),
            )),
        }
    }

    fn bad(e: anyhow::Error) -> Fail {
        (StatusCode::BAD_REQUEST, format!("{e:#}"))
    }

    pub async fn status(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        match faces(&st) {
            Ok(f) => Json(f.status(role == Role::Admin)).into_response(),
            Err(e) => e.into_response(),
        }
    }

    pub async fn put_settings(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(edit): Json<SettingsEdit>,
    ) -> Response {
        let r = (|| {
            let f = faces(&st)?;
            admin(&role)?;
            f.edit(&edit).map_err(bad)?;
            Ok::<_, Fail>(f.status(true))
        })();
        match r {
            Ok(v) => Json(v).into_response(),
            Err(e) => e.into_response(),
        }
    }

    pub async fn fetch_models(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        let r = (|| {
            let f = faces(&st)?;
            admin(&role)?;
            f.fetch_models().map_err(bad)?;
            Ok::<_, Fail>(f.status(true))
        })();
        match r {
            Ok(v) => Json(v).into_response(),
            Err(e) => e.into_response(),
        }
    }

    pub async fn enrol_frame(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
        Path(person): Path<String>,
        body: Bytes,
    ) -> Response {
        let f = match faces(&st).and_then(|f| for_person(&st, &role, &device, &person).map(|_| f)) {
            Ok(f) => f.clone(),
            Err(e) => return e.into_response(),
        };
        match f.enrol_frame(&person, body.to_vec(), crate::now_ms()).await {
            Ok(step) => Json(step).into_response(),
            Err(e) => bad(e).into_response(),
        }
    }

    pub async fn enrol_save(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
        Path(person): Path<String>,
    ) -> Response {
        let f = match faces(&st).and_then(|f| for_person(&st, &role, &device, &person).map(|_| f)) {
            Ok(f) => f.clone(),
            Err(e) => return e.into_response(),
        };
        let p = person.clone();
        match tokio::task::spawn_blocking(move || f.enrol_save(&p, crate::now_ms())).await {
            Ok(Ok(n)) => Json(json!({"person": person, "samples": n})).into_response(),
            Ok(Err(e)) => bad(e).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    pub async fn enrol_cancel(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
        Path(person): Path<String>,
    ) -> Response {
        match faces(&st).and_then(|f| for_person(&st, &role, &device, &person).map(|_| f)) {
            Ok(f) => {
                f.enrol_cancel(&person);
                StatusCode::NO_CONTENT.into_response()
            }
            Err(e) => e.into_response(),
        }
    }

    pub async fn forget(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
        Path(person): Path<String>,
    ) -> Response {
        let f = match faces(&st).and_then(|f| for_person(&st, &role, &device, &person).map(|_| f)) {
            Ok(f) => f.clone(),
            Err(e) => return e.into_response(),
        };
        match tokio::task::spawn_blocking(move || f.forget(&person)).await {
            Ok(Ok(_)) => StatusCode::NO_CONTENT.into_response(),
            Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    pub async fn crop(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path((person, id)): Path<(String, String)>,
    ) -> Response {
        let f = match faces(&st).and_then(|f| admin(&role).map(|_| f)) {
            Ok(f) => f,
            Err(e) => return e.into_response(),
        };
        match f.crop(&person, &id) {
            Some(j) => (
                [
                    (header::CONTENT_TYPE, "image/jpeg"),
                    (header::CACHE_CONTROL, "private, max-age=86400"),
                ],
                j,
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    #[derive(serde::Deserialize)]
    pub struct ConfirmBody {
        person: Option<String>,
    }

    pub async fn confirm(
        State(st): State<AppState>,
        Path(id): Path<i64>,
        Json(b): Json<ConfirmBody>,
    ) -> Response {
        let f = match faces(&st) {
            Ok(f) => f.clone(),
            Err(e) => return e.into_response(),
        };
        let r = tokio::task::spawn_blocking(move || {
            f.confirm(id, b.person.as_deref(), crate::now_ms())
        })
        .await;
        match r {
            Ok(Ok(w)) => Json(json!({"person": w.person, "level": w.level})).into_response(),
            Ok(Err(e)) => bad(e).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fake analyzer: each picture's first pixel's red value picks a
    /// scripted face (none for 0).
    struct Script(Vec<Found>);

    impl Analyzer for Script {
        fn analyze(&mut self, p: &Picture) -> Result<Vec<Found>> {
            let i = p.rgb[0] as usize;
            Ok(match i {
                0 => Vec::new(),
                i => vec![self.0[i - 1].clone()],
            })
        }
    }

    fn unit(dir: usize) -> Vec<f32> {
        let mut v = vec![0.0; face::EMBEDDING];
        v[dir] = 1.0;
        v
    }

    fn mix(a: usize, b: usize, t: f32) -> Vec<f32> {
        let mut v = vec![0.0; face::EMBEDDING];
        v[a] = t;
        v[b] = (1.0 - t * t).sqrt();
        v
    }

    /// A face with landmarks for `pose`, eyes `eyes` apart.
    fn found(pose: Pose, eyes: f32, emb: Vec<f32>) -> Found {
        let s = eyes / 35.0;
        let mut lm = face::TEMPLATE.map(|p| [p[0] * s + 50.0, p[1] * s + 50.0]);
        match pose {
            Pose::Left => lm[2][0] -= 12.0 * s,
            Pose::Right => lm[2][0] += 12.0 * s,
            Pose::Up => lm[2][1] -= 8.0 * s,
            Pose::Down => lm[2][1] += 8.0 * s,
            Pose::Straight => {}
        }
        Found {
            face: Face {
                bbox: [50.0, 50.0, 50.0 + 112.0 * s, 50.0 + 112.0 * s],
                score: 0.99,
                landmarks: lm,
            },
            crop: vec![128; face::CROP * face::CROP * 3],
            emb,
            sharp: 200.0,
            bright: 120.0,
        }
    }

    /// A JPEG whose first pixel's red is `n`.
    fn shot(n: u8) -> Vec<u8> {
        let mut img = image::RgbImage::new(64, 48);
        img.pixels_mut().for_each(|p| *p = image::Rgb([n, n, n]));
        jpeg(img).unwrap()
    }

    fn faces(dir: &Path, script: Vec<Found>) -> Arc<Faces> {
        let script = Arc::new(script);
        let f = Faces::with_factory(
            dir,
            Device::Cpu,
            Box::new(move || Ok(Box::new(Script((*script).clone())) as Box<dyn Analyzer>)),
        )
        .unwrap();
        *f.every.lock().unwrap() = Duration::from_millis(5);
        std::fs::write(dir.join("faces").join(DETECTOR_FILE), b"x").unwrap();
        std::fs::write(dir.join("faces").join(FINGERPRINT_FILE), b"x").unwrap();
        f
    }

    #[test]
    fn deciding() {
        let s = Settings::default();
        let p = |n: &str, x: f32| (Some(n.to_owned()), x);
        assert_eq!(decide(&[], &s), (None, Level::Unknown, 0.0));
        // One good look is only "probably", two make it sure.
        assert_eq!(decide(&[p("sarah", 0.55)], &s).1, Level::Probably);
        assert_eq!(
            decide(&[p("sarah", 0.55), p("sarah", 0.4)], &s).1,
            Level::Sure
        );
        // A very good look is enough on its own.
        assert_eq!(decide(&[p("sarah", 0.7)], &s).1, Level::Sure);
        // The best match wins.
        let d = decide(&[p("mike", 0.38), p("sarah", 0.62), p("sarah", 0.5)], &s);
        assert_eq!((d.0.as_deref(), d.1), (Some("sarah"), Level::Sure));
        assert_eq!(decide(&[p("mike", 0.2)], &s), (None, Level::Unknown, 0.2));
    }

    #[tokio::test]
    async fn enrolment_collects_every_angle_then_recognises() {
        let dir = tempfile::tempdir().unwrap();
        let me = unit(0);
        let script = vec![
            found(Pose::Straight, 60.0, me.clone()),
            found(Pose::Left, 60.0, me.clone()),
            found(Pose::Right, 60.0, me.clone()),
            found(Pose::Up, 60.0, me.clone()),
            found(Pose::Down, 60.0, me.clone()),
            found(Pose::Straight, 20.0, me.clone()),
            found(Pose::Straight, 60.0, unit(1)),
        ];
        let f = faces(dir.path(), script);
        let step = |n| {
            let f = f.clone();
            async move { f.enrol_frame("sarah", shot(n), 1_000).await.unwrap() }
        };
        assert_eq!(step(0).await.hint, "no_face");
        // Turned before looking straight: look straight first.
        assert_eq!(step(2).await.hint, "straight");
        assert_eq!(step(6).await.hint, "closer");
        let s = step(1).await;
        assert_eq!((s.hint, s.pose, s.have), ("ok", Some("straight"), 1));
        // The second straight one waits for the others.
        assert_eq!(step(1).await.hint, "hold");
        assert_eq!(step(7).await.hint, "someone_else");
        for n in [2, 3, 4, 5] {
            assert_eq!(step(n).await.hint, "ok", "pose {n}");
        }
        assert!(f.enrol_save("sarah", 2_000).is_err(), "not done yet");
        let s = step(1).await;
        assert!(s.done && s.have == 6, "{s:?}");
        assert_eq!(f.enrol_save("sarah", 2_000).unwrap(), 6);
        let st = f.status(true);
        assert_eq!(st["people"]["sarah"]["samples"], 6);
        let crop = st["people"]["sarah"]["crops"][0]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(f.crop("sarah", &crop).unwrap().starts_with(&[0xFF, 0xD8]));
        assert!(f.crop("sarah", "../x").is_none());
        // Kept across a restart.
        let again = faces(dir.path(), Vec::new());
        let (who, score) = again.identify(&mix(0, 1, 0.8)).unwrap();
        assert_eq!(who, "sarah");
        assert!((score - 0.8).abs() < 1e-4);
        assert!(again.forget("sarah").unwrap());
        assert!(again.identify(&me).is_none());
        assert!(again.crop("sarah", &crop).is_none());
    }

    struct Snaps {
        shots: Vec<u8>,
        n: AtomicUsize,
    }

    impl StillSource for Snaps {
        fn grab(&self) -> argus_agent::BoxFuture<'_, Result<Vec<u8>>> {
            Box::pin(async move {
                let i = self.n.fetch_add(1, Ordering::SeqCst);
                Ok(shot(*self.shots.get(i).unwrap_or(&0)))
            })
        }
    }

    #[tokio::test]
    async fn events_get_a_name_and_confirming_teaches() {
        let dir = tempfile::tempdir().unwrap();
        let sarah = unit(0);
        let script = vec![
            found(Pose::Straight, 30.0, mix(0, 1, 0.62)),
            found(Pose::Straight, 30.0, mix(0, 1, 0.55)),
            found(Pose::Straight, 30.0, unit(5)),
        ];
        let f = faces(dir.path(), script);
        {
            let mut lib = f.library.lock().unwrap();
            lib.people.insert(
                "sarah".into(),
                vec![Sample {
                    id: "a".into(),
                    emb: sarah,
                    source: Source::Enrol,
                    pose: None,
                    event: None,
                    created_ms: 0,
                }],
            );
        }
        f.edit(&SettingsEdit {
            cameras: Some(vec!["door".into()]),
            ..Default::default()
        })
        .unwrap();
        f.add_source(
            "door",
            Arc::new(Snaps {
                shots: vec![0, 1, 0, 2, 2],
                n: AtomicUsize::new(0),
            }),
        );
        // Not a face camera.
        f.on_event("drive", 7);
        f.on_event("door", 8);
        // A second event while looking joins in.
        f.on_event("door", 9);
        let who = f.wait(8, Duration::from_secs(20)).await.unwrap();
        assert_eq!(who.person.as_deref(), Some("sarah"));
        assert_eq!(who.level, Level::Sure);
        assert_eq!(f.who(9).unwrap().person.as_deref(), Some("sarah"));
        assert!(f.who(7).is_none());
        let j = who_json(&dir.path().join("events"), 8);
        assert_eq!(j["person"], "sarah");
        assert_eq!(j["face"], "events/8/face.jpg");
        // A stranger, once that look is over.
        while !f.passes.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        f.add_source(
            "door",
            Arc::new(Snaps {
                shots: vec![3, 3, 3],
                n: AtomicUsize::new(0),
            }),
        );
        f.on_event("door", 10);
        let who = f.wait(10, Duration::from_secs(20)).await.unwrap();
        assert_eq!((who.person, who.level), (None, Level::Unknown));
        // "That's Sarah": now Argus knows that face too.
        f.confirm(10, Some("sarah"), 5).unwrap();
        assert_eq!(f.who(10).unwrap().level, Level::Sure);
        assert_eq!(f.identify(&unit(5)).unwrap().1, 1.0);
        // "No it isn't": taken back.
        f.confirm(10, None, 6).unwrap();
        assert!(f.identify(&unit(5)).unwrap().1 < 0.1);
        assert_eq!(f.who(10).unwrap().level, Level::Unknown);
        assert!(f.confirm(77, Some("sarah"), 7).is_err());
    }
}
