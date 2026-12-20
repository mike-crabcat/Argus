//! Knowing people by their voice, so the fridge knows who is talking.
//!
//! Each person in the household can teach Argus their voice on the fridge
//! or their phone by reading three short sentences aloud. Argus keeps a
//! voiceprint of each (see [`argus_detect::speaker`]) and the recordings,
//! so it can learn them again if the model changes.
//!
//! The fridge streams its microphone to Argus for the wake word (see
//! [`crate::wake`]). While someone is talking to Argus (from the wake word
//! until the call ends), each stretch of speech in that stream is compared
//! with everyone's voiceprint, and what Argus decides goes back to the
//! fridge (`{"speaker": …}` on the same socket) and is remembered for a
//! couple of minutes. A voice tool asked from that device then knows who
//! "me" is: "remind me to call Nana" goes on Sarah's reminders. Nothing is
//! kept of what was said.
//!
//! A voice is not a password: Argus uses it to be helpful, never to let
//! someone do something they couldn't otherwise (the garage stays off for
//! voice).
//!
//! The model is downloaded once from GitHub into `<storage>/voices/` and
//! runs on the CPU (about 50 ms for five seconds of speech).
//!
//! HTTP:
//! * `GET /api/voices` (any token): on/off, the model, who is enrolled, the
//!   sentences to read.
//! * `PUT /api/voices/settings` (main token): `{enabled}`.
//! * `POST /api/voices/model/fetch` (main token): download the model.
//! * `POST /api/voices/enrol/{person}` (main token, the fridge, or the
//!   person's own phone): one sentence, 16 kHz mono s16le PCM, in; what
//!   Argus heard and what it still needs out.
//! * `POST /api/voices/enrol/{person}/save`, `DELETE /api/voices/enrol/{person}`.
//! * `DELETE /api/voices/people/{person}`: forget a voice.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use argus_detect::model::Device;
use argus_detect::speaker::{self, SAMPLE_RATE, SpeakerModel};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

pub use crate::faces::Level;

/// Where the model comes from (CAM++ VoxCeleb, Apache-2.0).
pub const MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx";
const MODEL_FILE: &str = "model.onnx";

/// What each person reads to teach Argus their voice.
pub const SENTENCES: [&str; 3] = [
    "Hi Argus, what's the weather going to be like this afternoon?",
    "Please add milk, bread and some bananas to the shopping list.",
    "Remind me to put the bins out on Thursday night at seven.",
];
/// Seconds of speech a sentence needs.
const MIN_SPEECH_S: f32 = 1.5;
/// Under this (loudest 30 ms, RMS) a sentence is too quiet.
const MIN_LOUD: f32 = 0.02;
/// More than this share of clipped samples is too loud.
const MAX_CLIPPED: f32 = 0.01;
/// A later sentence must sound at least this like the earlier ones.
const SAME_VOICE: f32 = 0.4;
/// An enrolment nobody has touched for this long is dropped.
const ENROL_IDLE_MS: i64 = 5 * 60 * 1000;
/// What a device heard is used for this long.
pub const HEARD_FOR_MS: i64 = 2 * 60 * 1000;
/// The best match must beat the next person by this much to be sure.
const MARGIN: f32 = 0.1;
/// Longest single upload: 20 s of audio.
pub const MAX_CLIP_BYTES: usize = 20 * SAMPLE_RATE * 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "default_sure")]
    pub sure: f32,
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
            sure: default_sure(),
            probably: default_probably(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SettingsEdit {
    pub enabled: Option<bool>,
}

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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub id: String,
    #[serde(with = "b64")]
    pub emb: Vec<f32>,
    pub created_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Library {
    #[serde(default)]
    people: BTreeMap<String, Vec<Sample>>,
}

/// Who a stretch of speech sounded like.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Heard {
    pub person: Option<String>,
    pub name: Option<String>,
    pub level: Level,
    pub score: f32,
    pub at_ms: i64,
}

/// Argus's answer to one enrolment sentence.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EnrolStep {
    /// "ok", "too_short", "too_quiet", "too_loud" or "someone_else".
    pub hint: &'static str,
    /// Sentences kept so far, and how many are needed.
    pub have: usize,
    pub need: usize,
    /// What to read next (None when done).
    pub sentence: Option<&'static str>,
    pub done: bool,
}

struct Enrol {
    clips: Vec<(Vec<f32>, Vec<i16>)>,
    touched_ms: i64,
}

/// Turns PCM into a voiceprint (the model, or a stand-in in tests).
pub type Embedder = Box<dyn FnMut(&[f32]) -> Result<Vec<f32>> + Send>;
pub type Factory = Box<dyn Fn() -> Result<Embedder> + Send + Sync>;

pub struct Voices {
    dir: PathBuf,
    settings: Mutex<Settings>,
    library: Mutex<Library>,
    factory: Factory,
    model: Arc<Mutex<Option<Embedder>>>,
    load_error: Mutex<Option<String>>,
    fetching: Mutex<Option<String>>,
    /// When the last download failed.
    failed_ms: Mutex<Option<i64>>,
    model_url: Mutex<String>,
    enrols: Mutex<HashMap<String, Enrol>>,
    heard: Mutex<HashMap<String, Heard>>,
    /// Devices with speech being worked out right now.
    pending: Mutex<HashMap<String, i64>>,
    changed: tokio::sync::Notify,
    home: OnceLock<Arc<crate::home::Home>>,
    http: reqwest::Client,
}

/// Every stretch of `samples` (-1..1) as 30 ms loudness.
fn frame_rms(samples: &[f32]) -> Vec<f32> {
    samples.chunks(480).map(speaker::rms).collect()
}

/// The part of a clip with speech in it (silence trimmed off both ends,
/// a little kept around it), and the seconds of speech.
pub fn trim(samples: &[f32]) -> (&[f32], f32) {
    let rms = frame_rms(samples);
    let peak = rms.iter().cloned().fold(0.0, f32::max);
    let gate = (peak * 0.1).max(0.005);
    let voiced: Vec<usize> = (0..rms.len()).filter(|&i| rms[i] > gate).collect();
    let (Some(&a), Some(&b)) = (voiced.first(), voiced.last()) else {
        return (&samples[..0], 0.0);
    };
    let from = a.saturating_sub(5) * 480;
    let to = ((b + 6) * 480).min(samples.len());
    (&samples[from..to], voiced.len() as f32 * 0.03)
}

/// Mean of voiceprints, L2-normalised.
pub fn centroid<'a>(embs: impl Iterator<Item = &'a Vec<f32>>) -> Option<Vec<f32>> {
    let mut sum: Option<Vec<f32>> = None;
    for e in embs {
        match &mut sum {
            None => sum = Some(e.clone()),
            Some(s) => s.iter_mut().zip(e).for_each(|(a, b)| *a += b),
        }
    }
    let mut s = sum?;
    argus_detect::face::normalise(&mut s);
    Some(s)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn wav(pcm: &[i16]) -> Vec<u8> {
    let data = (pcm.len() * 2) as u32;
    let mut v = Vec::with_capacity(44 + data as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&(SAMPLE_RATE as u32).to_le_bytes());
    v.extend_from_slice(&(SAMPLE_RATE as u32 * 2).to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data.to_le_bytes());
    for s in pcm {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

pub fn s16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

impl Voices {
    /// Opens (or starts) the voice library under `root`.
    pub fn open(root: &Path) -> Result<Arc<Self>> {
        let path = root.join("voices").join(MODEL_FILE);
        let factory: Factory = Box::new(move || {
            let mut m = SpeakerModel::open(&path, Device::Cpu)?;
            Ok(Box::new(move |s: &[f32]| Ok(m.embed(s)?)) as Embedder)
        });
        Self::with_factory(root, factory)
    }

    /// As [`Self::open`], with voiceprints made by `factory` (tests).
    pub fn with_factory(root: &Path, factory: Factory) -> Result<Arc<Self>> {
        let dir = root.join("voices");
        std::fs::create_dir_all(dir.join("clips"))
            .with_context(|| format!("making {}", dir.display()))?;
        let read = |name: &str| -> Result<Option<Vec<u8>>> {
            match std::fs::read(dir.join(name)) {
                Ok(b) => Ok(Some(b)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("reading {name}")),
            }
        };
        let settings = match read("settings.json")? {
            Some(b) => serde_json::from_slice(&b).context("reading voices/settings.json")?,
            None => Settings::default(),
        };
        let library = match read("library.json")? {
            Some(b) => serde_json::from_slice(&b).context("reading voices/library.json")?,
            None => Library::default(),
        };
        Ok(Arc::new(Voices {
            dir,
            settings: Mutex::new(settings),
            library: Mutex::new(library),
            factory,
            model: Arc::new(Mutex::new(None)),
            load_error: Mutex::new(None),
            fetching: Mutex::new(None),
            failed_ms: Mutex::new(None),
            model_url: Mutex::new(MODEL_URL.to_owned()),
            enrols: Mutex::new(HashMap::new()),
            heard: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            changed: tokio::sync::Notify::new(),
            home: OnceLock::new(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(600))
                .user_agent("argus")
                .build()?,
        }))
    }

    /// Where to download the model from (tests point it at a local server).
    pub fn set_model_url(&self, url: &str) {
        *self.model_url.lock().unwrap() = url.to_owned();
    }

    /// The household (for names).
    pub fn set_home(&self, home: Arc<crate::home::Home>) {
        let _ = self.home.set(home);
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
        self.write("settings.json", &serde_json::to_vec_pretty(&next)?)?;
        *cur = next.clone();
        Ok(next)
    }

    fn model_present(&self) -> bool {
        self.dir.join(MODEL_FILE).is_file()
    }

    /// The model is here (or, in tests, made some other way).
    pub fn ready(&self) -> bool {
        self.model.lock().unwrap().is_some() || self.model_present()
    }

    /// Anyone to listen for: on, ready, and at least one voice taught.
    pub fn listening(&self) -> bool {
        self.settings().enabled && self.ready() && !self.library.lock().unwrap().people.is_empty()
    }

    pub fn status(&self) -> Value {
        let s = self.settings();
        let lib = self.library.lock().unwrap();
        let people: serde_json::Map<String, Value> = lib
            .people
            .iter()
            .map(|(p, v)| {
                let at = v.iter().map(|s| s.created_ms).max();
                (p.clone(), json!({"samples": v.len(), "enrolled_ms": at}))
            })
            .collect();
        json!({
            "enabled": s.enabled,
            "sure": s.sure,
            "probably": s.probably,
            "model": self.model_present(),
            "ready": self.ready(),
            "fetching": *self.fetching.lock().unwrap(),
            "error": *self.load_error.lock().unwrap(),
            "people": people,
            "sentences": SENTENCES,
        })
    }

    /// Voiceprint of samples (-1..1), on a blocking thread.
    async fn embed(&self, samples: Vec<f32>) -> Result<Vec<f32>> {
        let model = self.model.clone();
        let made = {
            let m = model.lock().unwrap();
            m.is_some()
        };
        if !made {
            match (self.factory)() {
                Ok(e) => {
                    *model.lock().unwrap() = Some(e);
                    *self.load_error.lock().unwrap() = None;
                }
                Err(e) => {
                    *self.load_error.lock().unwrap() = Some(format!("{e:#}"));
                    return Err(e.context("loading the voice model"));
                }
            }
        }
        tokio::task::spawn_blocking(move || {
            let mut m = model.lock().unwrap();
            let f = m.as_mut().context("the voice model isn't loaded")?;
            f(&samples)
        })
        .await?
    }

    // --- Enrolment ---

    /// One spoken sentence (16 kHz s16le) for `person`'s enrolment.
    pub async fn enrol_clip(
        self: &Arc<Self>,
        person: &str,
        pcm: Vec<i16>,
        now_ms: i64,
    ) -> Result<EnrolStep> {
        if let Some(h) = self.home.get() {
            anyhow::ensure!(h.person(person).is_some(), "there's nobody like that");
        }
        // The first time, the model may still be on its way.
        self.wait_for_model(Duration::from_secs(120)).await?;
        {
            let mut e = self.enrols.lock().unwrap();
            e.retain(|_, x| now_ms - x.touched_ms < ENROL_IDLE_MS);
        }
        let have = |me: &Self| {
            me.enrols
                .lock()
                .unwrap()
                .get(person)
                .map_or(0, |e| e.clips.len())
        };
        let step = |hint, n: usize| EnrolStep {
            hint,
            have: n,
            need: SENTENCES.len(),
            sentence: SENTENCES.get(n).copied(),
            done: n >= SENTENCES.len(),
        };
        let samples = speaker::from_s16(&pcm);
        let n = have(self);
        let clipped =
            samples.iter().filter(|x| x.abs() > 0.99).count() as f32 / samples.len().max(1) as f32;
        let loudest = frame_rms(&samples).into_iter().fold(0.0, f32::max);
        if loudest < MIN_LOUD {
            return Ok(step("too_quiet", n));
        }
        if clipped > MAX_CLIPPED {
            return Ok(step("too_loud", n));
        }
        let (speech, secs) = trim(&samples);
        if secs < MIN_SPEECH_S {
            return Ok(step("too_short", n));
        }
        let emb = self.embed(speech.to_vec()).await?;
        let mut enrols = self.enrols.lock().unwrap();
        let e = enrols.entry(person.to_owned()).or_insert(Enrol {
            clips: Vec::new(),
            touched_ms: now_ms,
        });
        e.touched_ms = now_ms;
        if let Some(c) = centroid(e.clips.iter().map(|c| &c.0))
            && dot(&c, &emb) < SAME_VOICE
        {
            return Ok(step("someone_else", e.clips.len()));
        }
        if e.clips.len() < SENTENCES.len() {
            e.clips.push((emb, pcm));
        }
        Ok(step("ok", e.clips.len()))
    }

    /// Keeps a finished enrolment: replaces `person`'s voice.
    pub fn enrol_save(&self, person: &str, now_ms: i64) -> Result<usize> {
        let e = {
            let mut enrols = self.enrols.lock().unwrap();
            let have = enrols
                .get(person)
                .context("there's no voice being taught for them")?
                .clips
                .len();
            anyhow::ensure!(
                have >= SENTENCES.len(),
                "Argus needs all {} sentences first",
                SENTENCES.len()
            );
            enrols.remove(person).expect("just looked")
        };
        let dir = self.dir.join("clips").join(person);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let mut samples = Vec::new();
        for (i, (emb, pcm)) in e.clips.into_iter().enumerate() {
            let id = format!("{now_ms:x}-{i}");
            std::fs::write(dir.join(format!("{id}.wav")), wav(&pcm))?;
            samples.push(Sample {
                id,
                emb,
                created_ms: now_ms,
            });
        }
        let n = samples.len();
        let mut lib = self.library.lock().unwrap();
        lib.people.insert(person.to_owned(), samples);
        self.save_library(&lib)?;
        info!(person, "voices: a voice was taught");
        Ok(n)
    }

    pub fn enrol_cancel(&self, person: &str) {
        self.enrols.lock().unwrap().remove(person);
    }

    /// Forgets `person`'s voice (and what any device heard of them).
    pub fn forget(&self, person: &str) -> Result<bool> {
        self.enrols.lock().unwrap().remove(person);
        self.heard
            .lock()
            .unwrap()
            .retain(|_, h| h.person.as_deref() != Some(person));
        let _ = std::fs::remove_dir_all(self.dir.join("clips").join(person));
        let mut lib = self.library.lock().unwrap();
        let had = lib.people.remove(person).is_some();
        self.save_library(&lib)?;
        Ok(had)
    }

    // --- Recognition ---

    /// Who a voiceprint sounds like.
    pub fn decide(&self, emb: &[f32]) -> (Option<String>, Level, f32) {
        let s = self.settings();
        let lib = self.library.lock().unwrap();
        let mut scores: Vec<(f32, &String)> = lib
            .people
            .iter()
            .filter_map(|(p, v)| Some((dot(&centroid(v.iter().map(|s| &s.emb))?, emb), p)))
            .collect();
        scores.sort_by(|a, b| b.0.total_cmp(&a.0));
        let Some(&(top, who)) = scores.first() else {
            return (None, Level::Unknown, 0.0);
        };
        let next = scores.get(1).map_or(-1.0, |s| s.0);
        if top >= s.sure && top - next >= MARGIN {
            (Some(who.clone()), Level::Sure, top)
        } else if top >= s.probably {
            (Some(who.clone()), Level::Probably, top)
        } else {
            (None, Level::Unknown, top)
        }
    }

    /// Works out who said `samples` on `device` and remembers it there.
    pub async fn identify(&self, device: &str, samples: Vec<f32>, now_ms: i64) -> Result<Heard> {
        self.pending
            .lock()
            .unwrap()
            .insert(device.to_owned(), now_ms);
        let r = self.embed(samples).await;
        self.pending.lock().unwrap().remove(device);
        let emb = match r {
            Ok(e) => e,
            Err(e) => {
                self.changed.notify_waiters();
                return Err(e);
            }
        };
        let (person, level, score) = self.decide(&emb);
        let name = person
            .as_deref()
            .and_then(|p| self.home.get()?.person(p))
            .map(|p| p.name);
        let h = Heard {
            person,
            name,
            level,
            score,
            at_ms: now_ms,
        };
        self.heard
            .lock()
            .unwrap()
            .insert(device.to_owned(), h.clone());
        self.changed.notify_waiters();
        Ok(h)
    }

    /// What `device` last heard, if recent.
    pub fn heard(&self, device: &str, now_ms: i64) -> Option<Heard> {
        self.heard
            .lock()
            .unwrap()
            .get(device)
            .filter(|h| now_ms - h.at_ms <= HEARD_FOR_MS)
            .cloned()
    }

    /// As [`Self::heard`], but waits (up to `wait`) for speech still being
    /// worked out on that device: a tool call often comes right as the
    /// sentence that asked for it ends.
    pub async fn heard_now(&self, device: &str, now_ms: i64, wait: Duration) -> Option<Heard> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let notified = self.changed.notified();
            if !self.pending.lock().unwrap().contains_key(device) {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
        self.heard(device, now_ms)
    }

    // --- The model ---

    /// Fetches the model in the background if voices are on and it isn't
    /// here yet (or a fetch failed more than a minute ago), so nobody has
    /// to find a download button before teaching their voice.
    pub fn ensure_model(self: &Arc<Self>) {
        if self.settings().enabled {
            self.fetch_if_missing();
        }
    }

    /// Starts the download unless the model is here, already coming, or
    /// failed less than a minute ago.
    fn fetch_if_missing(self: &Arc<Self>) {
        if self.ready() {
            return;
        }
        let failed_at = *self.failed_ms.lock().unwrap();
        let busy = self.fetching.lock().unwrap().as_deref() == Some("downloading");
        if busy || failed_at.is_some_and(|t| crate::now_ms() - t < 60_000) {
            return;
        }
        let _ = self.fetch_model();
    }

    /// Waits (up to `wait`) for the model to arrive, starting the download
    /// if need be.
    pub async fn wait_for_model(self: &Arc<Self>, wait: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if self.ready() {
                return Ok(());
            }
            // Teaching a voice fetches it even while recognition is off.
            self.fetch_if_missing();
            let f = self.fetching.lock().unwrap().clone();
            if let Some(e) = f.filter(|f| f != "downloading") {
                anyhow::bail!("Argus couldn't download its voice model: {e}");
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "Argus is still downloading its voice model; try again in a minute"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Downloads the model (in the background).
    pub fn fetch_model(self: &Arc<Self>) -> Result<()> {
        {
            let mut f = self.fetching.lock().unwrap();
            if f.as_deref() == Some("downloading") {
                return Ok(());
            }
            *f = Some("downloading".into());
        }
        let me = self.clone();
        tokio::spawn(async move {
            let url = me.model_url.lock().unwrap().clone();
            match me.download(&url).await {
                Ok(()) => {
                    *me.load_error.lock().unwrap() = None;
                    *me.model.lock().unwrap() = None;
                    *me.fetching.lock().unwrap() = None;
                    info!("voices: model downloaded");
                }
                Err(e) => {
                    warn!("voices: downloading the model: {e:#}");
                    *me.fetching.lock().unwrap() = Some(format!("{e:#}"));
                    *me.failed_ms.lock().unwrap() = Some(crate::now_ms());
                }
            }
        });
        Ok(())
    }

    async fn download(&self, url: &str) -> Result<()> {
        let path = self.dir.join(MODEL_FILE);
        if path.is_file() {
            return Ok(());
        }
        let mut resp = self.http.get(url).send().await?.error_for_status()?;
        let tmp = self.dir.join(format!("{MODEL_FILE}.partial"));
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut n = 0usize;
        use tokio::io::AsyncWriteExt;
        while let Some(chunk) = resp.chunk().await? {
            n += chunk.len();
            anyhow::ensure!(n < 128 << 20, "the voice model is far bigger than expected");
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&tmp, &path).await?;
        info!(bytes = n, "voices: downloaded the model");
        Ok(())
    }
}

/// Cuts a live microphone stream into stretches of speech: each one ends
/// after a pause (or at [`Segmenter::MAX_S`]) and is kept only if it has
/// enough speech in it to tell a voice by.
pub struct Segmenter {
    frame: Vec<f32>,
    /// The last few frames before speech starts.
    pre: std::collections::VecDeque<Vec<f32>>,
    current: Option<Vec<f32>>,
    voiced: usize,
    quiet: usize,
    noise: f32,
}

impl Default for Segmenter {
    fn default() -> Self {
        Self::new()
    }
}

impl Segmenter {
    /// 30 ms frames.
    const FRAME: usize = 480;
    const PRE_FRAMES: usize = 10;
    /// A pause this long ends a stretch.
    const END_FRAMES: usize = 23;
    /// At least this much speech (1 s) to keep a stretch.
    const MIN_VOICED: usize = 33;
    pub const MAX_S: usize = 10;

    pub fn new() -> Self {
        Segmenter {
            frame: Vec::with_capacity(Self::FRAME),
            pre: Default::default(),
            current: None,
            voiced: 0,
            quiet: 0,
            noise: 0.003,
        }
    }

    fn end(&mut self) -> Option<Vec<f32>> {
        let s = self.current.take()?;
        let keep = self.voiced >= Self::MIN_VOICED;
        self.voiced = 0;
        self.quiet = 0;
        keep.then_some(s)
    }

    /// Feeds samples (-1..1); stretches of speech that just ended.
    pub fn feed(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        let mut out = Vec::new();
        for &x in samples {
            self.frame.push(x);
            if self.frame.len() < Self::FRAME {
                continue;
            }
            let f = std::mem::replace(&mut self.frame, Vec::with_capacity(Self::FRAME));
            let loud = speaker::rms(&f);
            let speech = loud > (self.noise * 4.0).max(0.01);
            if !speech {
                // The noise floor follows quiet frames, slowly.
                self.noise = self.noise * 0.95 + loud * 0.05;
            }
            match &mut self.current {
                Some(cur) => {
                    cur.extend_from_slice(&f);
                    if speech {
                        self.voiced += 1;
                        self.quiet = 0;
                    } else {
                        self.quiet += 1;
                    }
                    if self.quiet >= Self::END_FRAMES || cur.len() >= Self::MAX_S * SAMPLE_RATE {
                        out.extend(self.end());
                    }
                }
                None if speech => {
                    let mut cur: Vec<f32> = self.pre.drain(..).flatten().collect();
                    cur.extend_from_slice(&f);
                    self.current = Some(cur);
                    self.voiced = 1;
                    self.quiet = 0;
                }
                None => {
                    self.pre.push_back(f);
                    if self.pre.len() > Self::PRE_FRAMES {
                        self.pre.pop_front();
                    }
                }
            }
        }
        out
    }
}

pub mod http {
    use axum::Json;
    use axum::body::Bytes;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};

    use super::*;
    use crate::faces::http::for_person;
    use crate::http::{AppState, DeviceId, Role};

    type Fail = (StatusCode, String);

    fn voices(st: &AppState) -> Result<&Arc<Voices>, Fail> {
        st.voices.as_ref().ok_or((
            StatusCode::NOT_FOUND,
            "voice recognition isn't running".into(),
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

    fn bad(e: anyhow::Error) -> Fail {
        (StatusCode::BAD_REQUEST, format!("{e:#}"))
    }

    fn reply(r: Result<Value, Fail>) -> Response {
        match r {
            Ok(v) => Json(v).into_response(),
            Err(e) => e.into_response(),
        }
    }

    pub async fn status(State(st): State<AppState>) -> Response {
        reply(voices(&st).map(|v| {
            // Anyone opening voices gets the model on its way.
            v.ensure_model();
            v.status()
        }))
    }

    pub async fn put_settings(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(edit): Json<SettingsEdit>,
    ) -> Response {
        reply((|| {
            let v = voices(&st)?;
            admin(&role)?;
            v.edit(&edit).map_err(bad)?;
            Ok(v.status())
        })())
    }

    pub async fn fetch_model(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        reply((|| {
            let v = voices(&st)?;
            admin(&role)?;
            v.fetch_model().map_err(bad)?;
            Ok(v.status())
        })())
    }

    fn allowed(
        st: &AppState,
        role: &Role,
        device: &Option<axum::Extension<DeviceId>>,
        person: &str,
    ) -> Result<Arc<Voices>, Fail> {
        let v = voices(st)?;
        for_person(st, role, device, person)?;
        Ok(v.clone())
    }

    pub async fn enrol_clip(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
        Path(person): Path<String>,
        body: Bytes,
    ) -> Response {
        let v = match allowed(&st, &role, &device, &person) {
            Ok(v) => v,
            Err(e) => return e.into_response(),
        };
        if body.len() > MAX_CLIP_BYTES {
            return (StatusCode::PAYLOAD_TOO_LARGE, "that's over 20 seconds").into_response();
        }
        match v.enrol_clip(&person, s16(&body), crate::now_ms()).await {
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
        reply((|| {
            let v = allowed(&st, &role, &device, &person)?;
            let n = v.enrol_save(&person, crate::now_ms()).map_err(bad)?;
            Ok(json!({"person": person, "samples": n}))
        })())
    }

    pub async fn enrol_cancel(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
        Path(person): Path<String>,
    ) -> Response {
        reply((|| {
            let v = allowed(&st, &role, &device, &person)?;
            v.enrol_cancel(&person);
            Ok(json!({"cancelled": true}))
        })())
    }

    pub async fn forget(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
        Path(person): Path<String>,
    ) -> Response {
        reply((|| {
            let v = allowed(&st, &role, &device, &person)?;
            let had = v.forget(&person).map_err(bad)?;
            Ok(json!({"forgot": had}))
        })())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in voiceprint: how often the signal crosses zero (a "voice"
    /// in these tests is a tone, so its pitch picks the direction).
    fn fake() -> Factory {
        Box::new(|| {
            Ok(Box::new(|s: &[f32]| {
                let crossings = s
                    .windows(2)
                    .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
                    .count();
                // Over the sound only: silence (zeros) doesn't count.
                let sound = s.iter().filter(|x| **x != 0.0).count().max(1);
                let hz = crossings as f32 / 2.0 / (sound as f32 / SAMPLE_RATE as f32);
                let mut v = vec![0.05f32; 16];
                v[((hz / 100.0) as usize).min(15)] = 1.0;
                argus_detect::face::normalise(&mut v);
                Ok(v)
            }) as Embedder)
        })
    }

    /// `secs` of a tone at `hz` with `pad` seconds of silence each side.
    fn say(hz: f32, secs: f32, loud: f32, pad: f32) -> Vec<i16> {
        let quiet = vec![0i16; (pad * SAMPLE_RATE as f32) as usize];
        let n = (secs * SAMPLE_RATE as f32) as usize;
        let tone = (0..n).map(|i| {
            let t = i as f32 / SAMPLE_RATE as f32;
            ((2.0 * std::f32::consts::PI * hz * t).sin() * loud * 32767.0) as i16
        });
        quiet
            .iter()
            .copied()
            .chain(tone)
            .chain(quiet.iter().copied())
            .collect()
    }

    #[tokio::test]
    async fn teaching_a_voice_checks_each_sentence_then_recognises_it() {
        let dir = tempfile::tempdir().unwrap();
        let v = Voices::with_factory(dir.path(), fake()).unwrap();
        // Ready only once the model is here (the fake one loads on first use).
        std::fs::write(dir.path().join("voices/model.onnx"), b"x").unwrap();
        let sarah = |secs| say(220.0, secs, 0.3, 0.5);

        let s = v
            .enrol_clip("sarah", say(220.0, 2.0, 0.001, 0.0), 1)
            .await
            .unwrap();
        assert_eq!((s.hint, s.have), ("too_quiet", 0));
        let s = v
            .enrol_clip("sarah", say(220.0, 2.0, 1.2, 0.0), 1)
            .await
            .unwrap();
        assert_eq!(s.hint, "too_loud");
        let s = v.enrol_clip("sarah", sarah(0.8), 1).await.unwrap();
        assert_eq!(s.hint, "too_short");
        let s = v.enrol_clip("sarah", sarah(2.5), 1).await.unwrap();
        assert_eq!((s.hint, s.have, s.sentence), ("ok", 1, Some(SENTENCES[1])));
        // Someone else reading the next sentence isn't kept.
        let s = v
            .enrol_clip("sarah", say(950.0, 2.5, 0.3, 0.5), 2)
            .await
            .unwrap();
        assert_eq!((s.hint, s.have), ("someone_else", 1));
        assert!(v.enrol_save("sarah", 3).is_err(), "not finished");
        v.enrol_clip("sarah", sarah(2.0), 3).await.unwrap();
        let s = v.enrol_clip("sarah", sarah(3.0), 4).await.unwrap();
        assert!(s.done && s.sentence.is_none());
        assert_eq!(v.enrol_save("sarah", 5).unwrap(), 3);
        assert_eq!(
            std::fs::read_dir(dir.path().join("voices/clips/sarah"))
                .unwrap()
                .count(),
            3
        );
        assert!(v.listening());

        // Back from disk, Sarah's voice is known and a stranger's isn't.
        let v = Voices::with_factory(dir.path(), fake()).unwrap();
        let tone = |hz| speaker::from_s16(&say(hz, 2.0, 0.3, 0.0));
        let h = v.identify("fridge", tone(225.0), 100).await.unwrap();
        assert_eq!((h.person.as_deref(), h.level), (Some("sarah"), Level::Sure));
        assert_eq!(
            v.heard("fridge", 200).unwrap().person.as_deref(),
            Some("sarah")
        );
        assert!(
            v.heard("fridge", 100 + HEARD_FOR_MS + 1).is_none(),
            "forgotten after a while"
        );
        assert!(v.heard("kitchen-phone", 200).is_none());
        let h = v.identify("fridge", tone(1450.0), 300).await.unwrap();
        assert_eq!((h.person, h.level), (None, Level::Unknown));

        assert!(v.forget("sarah").unwrap());
        assert!(!v.listening());
        assert!(!dir.path().join("voices/clips/sarah").exists());
    }

    #[tokio::test]
    async fn teaching_a_voice_downloads_the_model_first() {
        // A one-file web server standing in for GitHub.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nstand-in!")
                    .await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let v = Voices::with_factory(dir.path(), fake()).unwrap();
        v.set_model_url(&format!("http://{addr}/model.onnx"));
        assert!(!v.ready());
        let s = v
            .enrol_clip("sarah", say(220.0, 2.5, 0.3, 0.5), 1)
            .await
            .unwrap();
        assert_eq!((s.hint, s.have), ("ok", 1));
        assert!(v.ready());
        assert_eq!(
            std::fs::read(dir.path().join("voices/model.onnx")).unwrap(),
            b"stand-in!"
        );

        // A model that can't be fetched says so, rather than blaming the mic.
        let dir = tempfile::tempdir().unwrap();
        let v = Voices::with_factory(dir.path(), fake()).unwrap();
        v.set_model_url("http://127.0.0.1:9/nothing");
        let e = v
            .enrol_clip("sarah", say(220.0, 2.5, 0.3, 0.5), 1)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("couldn't download its voice model"), "{e}");
    }

    #[test]
    fn the_segmenter_cuts_speech_at_pauses() {
        let mut seg = Segmenter::new();
        let pcm = |s: Vec<i16>| speaker::from_s16(&s);
        // 2 s of "speech", a pause, a 0.3 s cough, a pause.
        let mut out = seg.feed(&pcm(say(300.0, 2.0, 0.3, 1.0)));
        out.extend(seg.feed(&pcm(say(300.0, 0.3, 0.3, 1.0))));
        assert_eq!(out.len(), 1, "the cough is too short to keep");
        let secs = out[0].len() as f32 / SAMPLE_RATE as f32;
        assert!((2.0..3.2).contains(&secs), "{secs}");
        // A long monologue is cut every ten seconds.
        let out = seg.feed(&pcm(say(300.0, 25.0, 0.3, 1.0)));
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn trimming_finds_the_speech() {
        let s = speaker::from_s16(&say(300.0, 2.0, 0.3, 1.0));
        let (speech, secs) = trim(&s);
        assert!((1.9..2.1).contains(&secs), "{secs}");
        assert!(speech.len() < s.len() - SAMPLE_RATE);
        assert_eq!(trim(&[0.0; 4800]).1, 0.0);
    }
}
