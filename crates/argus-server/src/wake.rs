//! The wake word: "Hi Argus" instead of tapping Talk.
//!
//! The fridge (and a computer showing Argus) streams its microphone to Argus
//! over the house network, and Argus listens for the wake word with a small
//! streaming model (see [`argus_detect::wakeword`]). Nothing leaves the
//! house: audio only goes to OpenAI once the wake word starts a call.
//!
//! Models are livekit-wakeword `.onnx` files in `<storage>/wakeword/`. A
//! custom "Hi Argus" is trained once with `livekit-wakeword train` (see
//! docs/fridge.md) and uploaded in Set up; until then, Set up can fetch the
//! ready-made "Hey Jarvis" or "Hey LiveKit" models.
//!
//! * `GET /api/wake` (any token): on/off, the model, sensitivity, models.
//! * `PUT /api/wake/settings` (main token): `{enabled, model, threshold}`.
//! * `PUT /api/wake/models/{name}` (main token): upload a model (the body).
//! * `POST /api/wake/models/{name}/fetch` (main token): download a
//!   ready-made model.
//! * `DELETE /api/wake/models/{name}` (main token).
//! * `GET /api/wake/listen` (WebSocket, any token): binary messages of
//!   16 kHz mono s16le PCM in; text `{"wake": model, "score": 0.83}` out
//!   when the wake word is heard, or `{"off": why}` (then it closes).
//!   The browser also sends `{"talking": true|false}` as a call starts and
//!   ends; while someone is talking (or just after the wake word), each
//!   stretch of speech is matched against the voices Argus has been taught
//!   (see [`crate::voices`]) and `{"speaker": {person, name, level}}` comes
//!   back.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use argus_detect::wakeword::{Spotter, open_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Where ready-made models come from.
pub const RELEASES_URL: &str =
    "https://github.com/livekit/livekit-wakeword/releases/latest/download";
/// The ready-made models Set up offers to fetch.
pub const READY_MADE: &[&str] = &["hey_jarvis", "hey_livekit"];
/// Models bigger than this are refused.
pub const MAX_MODEL_BYTES: usize = 64 << 20;
/// After a detection, ignore the wake word for this long.
const REFRACTORY: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub enabled: bool,
    /// The model's name (its file stem), if one is chosen.
    #[serde(default)]
    pub model: Option<String>,
    /// Score that counts as the wake word, 0..1; higher wakes less often.
    #[serde(default = "default_threshold")]
    pub threshold: f32,
}

fn default_threshold() -> f32 {
    0.5
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: false,
            model: None,
            threshold: default_threshold(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SettingsEdit {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub threshold: Option<f32>,
}

/// A model name: lowercase letters, digits and `_`, like `hi_argus`.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 40
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// "hi_argus" -> "Hi Argus".
pub fn phrase(name: &str) -> String {
    name.split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub struct Wake {
    dir: PathBuf,
    path: PathBuf,
    settings: Mutex<Settings>,
    /// The chosen model's bytes, loaded once: (name, bytes).
    loaded: Mutex<Option<(String, Arc<Vec<u8>>)>>,
    http: reqwest::Client,
    releases: String,
}

impl Wake {
    pub fn open(root: &Path, releases: &str) -> Result<Self> {
        let dir = root.join("wakeword");
        std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
        let path = root.join("wakeword.json");
        let settings = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("reading {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Wake {
            dir,
            path,
            settings: Mutex::new(settings),
            loaded: Mutex::new(None),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .user_agent("argus")
                .build()?,
            releases: releases.trim_end_matches('/').to_owned(),
        })
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// The model names on disk, sorted.
    pub fn models(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let p = e.path();
                        (p.extension()? == "onnx")
                            .then(|| p.file_stem()?.to_str().map(str::to_owned))
                            .flatten()
                    })
                    .filter(|n| valid_name(n))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    pub fn status(&self) -> Value {
        let s = self.settings();
        let models = self.models();
        let ready = s.enabled && s.model.as_ref().is_some_and(|m| models.contains(m));
        json!({
            "enabled": s.enabled,
            "model": s.model,
            "phrase": s.model.as_deref().map(phrase),
            "threshold": s.threshold,
            "ready": ready,
            "models": models.iter().map(|m| json!({"name": m, "phrase": phrase(m)})).collect::<Vec<_>>(),
            "ready_made": READY_MADE,
        })
    }

    fn save(&self, next: &Settings) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(next)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn edit(&self, e: &SettingsEdit) -> Result<Value> {
        let mut cur = self.settings.lock().unwrap();
        let mut next = cur.clone();
        if let Some(m) = &e.model {
            anyhow::ensure!(
                self.models().contains(m),
                "there's no wake-word model called {m}"
            );
            next.model = Some(m.clone());
        }
        if let Some(t) = e.threshold {
            anyhow::ensure!(
                (0.05..=0.99).contains(&t),
                "sensitivity should be between 0.05 and 0.99"
            );
            next.threshold = t;
        }
        if let Some(on) = e.enabled {
            anyhow::ensure!(!on || next.model.is_some(), "add a wake-word model first");
            next.enabled = on;
        }
        self.save(&next)?;
        *cur = next;
        drop(cur);
        Ok(self.status())
    }

    fn model_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.onnx"))
    }

    /// Checks and stores a model; the first one is chosen.
    pub fn add_model(&self, name: &str, bytes: &[u8]) -> Result<Value> {
        anyhow::ensure!(
            valid_name(name),
            "a model name is lowercase letters, digits and _, like hi_argus"
        );
        anyhow::ensure!(bytes.len() <= MAX_MODEL_BYTES, "that model is too big");
        let tmp = self.dir.join(format!("{name}.onnx.tmp"));
        std::fs::write(&tmp, bytes)?;
        if let Err(e) = open_bytes(&tmp) {
            let _ = std::fs::remove_file(&tmp);
            anyhow::bail!("that isn't a livekit-wakeword model: {e}");
        }
        std::fs::rename(&tmp, self.model_path(name))?;
        // A replaced model is loaded again.
        let mut l = self.loaded.lock().unwrap();
        if l.as_ref().is_some_and(|(n, _)| n == name) {
            *l = None;
        }
        drop(l);
        if self.settings().model.is_none() {
            return self.edit(&SettingsEdit {
                model: Some(name.to_owned()),
                ..Default::default()
            });
        }
        Ok(self.status())
    }

    /// Downloads one of [`READY_MADE`] (then [`Wake::add_model`] it).
    pub async fn download(&self, name: &str) -> Result<Vec<u8>> {
        anyhow::ensure!(
            READY_MADE.contains(&name),
            "Argus can only fetch {READY_MADE:?}"
        );
        let url = format!("{}/{name}.onnx", self.releases);
        let resp = self.http.get(&url).send().await?;
        anyhow::ensure!(
            resp.status().is_success(),
            "GitHub said {} for {name}.onnx",
            resp.status()
        );
        Ok(resp.bytes().await?.to_vec())
    }

    pub fn remove_model(&self, name: &str) -> Result<Value> {
        anyhow::ensure!(valid_name(name), "no such model");
        match std::fs::remove_file(self.model_path(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        *self.loaded.lock().unwrap() = None;
        let mut cur = self.settings.lock().unwrap();
        if cur.model.as_deref() == Some(name) {
            let mut next = cur.clone();
            next.model = None;
            next.enabled = false;
            self.save(&next)?;
            *cur = next;
        }
        drop(cur);
        Ok(self.status())
    }

    /// The chosen model's bytes, if wake is on: (name, bytes, threshold).
    pub fn current(&self) -> Result<Option<Current>> {
        let s = self.settings();
        let Some(name) = s.model.filter(|_| s.enabled) else {
            return Ok(None);
        };
        let mut l = self.loaded.lock().unwrap();
        if let Some((n, b)) = l.as_ref()
            && *n == name
        {
            return Ok(Some((name, b.clone(), s.threshold)));
        }
        let bytes = Arc::new(
            std::fs::read(self.model_path(&name))
                .with_context(|| format!("reading the {name} model"))?,
        );
        *l = Some((name.clone(), bytes.clone()));
        Ok(Some((name, bytes, s.threshold)))
    }
}

/// The model to listen with: (name, bytes, threshold).
pub type Current = (String, Arc<Vec<u8>>, f32);

/// One listener: feeds audio, says when the wake word is heard.
pub struct Listener {
    model: String,
    threshold: f32,
    spotter: Spotter,
    quiet_until: Option<Instant>,
}

impl Listener {
    pub fn new(model: String, bytes: &[u8], threshold: f32) -> Result<Self> {
        Ok(Listener {
            model,
            threshold,
            spotter: Spotter::new(bytes).map_err(|e| anyhow::anyhow!("{e}"))?,
            quiet_until: None,
        })
    }

    /// Feeds 16 kHz s16le bytes; the score if the wake word was heard.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Option<f32>> {
        let pcm: Vec<i16> = bytes
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        let score = self
            .spotter
            .feed(&pcm)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if self.quiet_until.is_some_and(|t| Instant::now() < t) {
            return Ok(None);
        }
        match score {
            Some(s) if s >= self.threshold => {
                self.spotter.reset().map_err(|e| anyhow::anyhow!("{e}"))?;
                self.quiet_until = Some(Instant::now() + REFRACTORY);
                Ok(Some(s))
            }
            _ => Ok(None),
        }
    }
}

pub mod http {
    //! The wake-word routes (see the module docs).

    use std::sync::Arc;

    use axum::body::Bytes;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;
    use tracing::{info, warn};

    use super::{Listener, SettingsEdit, Wake};
    use crate::http::{AppState, DeviceId, Role, until_revoked};
    use crate::voices::{Segmenter, Voices};

    fn wake(st: &AppState) -> Result<&Arc<Wake>, (StatusCode, &'static str)> {
        st.wake
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "the wake word isn't on"))
    }

    fn admin(role: &Role) -> Result<(), (StatusCode, &'static str)> {
        if *role == Role::Admin {
            Ok(())
        } else {
            Err((
                StatusCode::FORBIDDEN,
                "only the main token can change the wake word",
            ))
        }
    }

    fn done(r: anyhow::Result<serde_json::Value>) -> Response {
        match r {
            Ok(v) => Json(v).into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        }
    }

    pub async fn status(State(st): State<AppState>) -> Response {
        match wake(&st) {
            Ok(w) => Json(w.status()).into_response(),
            Err(r) => r.into_response(),
        }
    }

    pub async fn put_settings(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(e): Json<SettingsEdit>,
    ) -> Response {
        let w = match wake(&st).and_then(|w| admin(&role).map(|_| w)) {
            Ok(w) => w,
            Err(r) => return r.into_response(),
        };
        done(w.edit(&e))
    }

    pub async fn put_model(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(name): Path<String>,
        body: Bytes,
    ) -> Response {
        let w = match wake(&st).and_then(|w| admin(&role).map(|_| w)) {
            Ok(w) => w.clone(),
            Err(r) => return r.into_response(),
        };
        done(
            tokio::task::spawn_blocking(move || w.add_model(&name, &body))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}"))),
        )
    }

    pub async fn fetch_model(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(name): Path<String>,
    ) -> Response {
        let w = match wake(&st).and_then(|w| admin(&role).map(|_| w)) {
            Ok(w) => w.clone(),
            Err(r) => return r.into_response(),
        };
        if !super::READY_MADE.contains(&name.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                "Argus only fetches its ready-made models; upload others",
            )
                .into_response();
        }
        let bytes = match w.download(&name).await {
            Ok(b) => b,
            Err(e) => return (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
        };
        done(
            tokio::task::spawn_blocking(move || w.add_model(&name, &bytes))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}"))),
        )
    }

    pub async fn delete_model(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(name): Path<String>,
    ) -> Response {
        let w = match wake(&st).and_then(|w| admin(&role).map(|_| w)) {
            Ok(w) => w,
            Err(r) => return r.into_response(),
        };
        done(w.remove_model(&name))
    }

    pub async fn listen(
        State(st): State<AppState>,
        device: Option<axum::Extension<DeviceId>>,
        ws: WebSocketUpgrade,
    ) -> Response {
        let w = match wake(&st) {
            Ok(w) => w.clone(),
            Err(r) => return r.into_response(),
        };
        let key = device
            .as_ref()
            .map_or_else(|| "main".to_owned(), |d| d.0.0.clone());
        let voices = st.voices.clone();
        let revoked = until_revoked(&st, device);
        ws.on_upgrade(move |socket| async move {
            tokio::select! {
                _ = session(socket, w, voices, key) => {}
                _ = revoked => {}
            }
        })
    }

    async fn off(socket: &mut WebSocket, why: &str) {
        let _ = socket
            .send(Message::Text(json!({ "off": why }).to_string().into()))
            .await;
        let _ = socket.send(Message::Close(None)).await;
    }

    /// After the wake word, speech is matched for this long even if no
    /// call says it has started.
    const AFTER_WAKE_MS: i64 = 20_000;

    async fn session(
        mut socket: WebSocket,
        w: Arc<Wake>,
        voices: Option<Arc<Voices>>,
        key: String,
    ) {
        let (name, bytes, threshold) = match w.current() {
            Ok(Some(c)) => c,
            Ok(None) => return off(&mut socket, "the wake word is off").await,
            Err(e) => return off(&mut socket, &format!("{e:#}")).await,
        };
        let n = name.clone();
        let made = tokio::task::spawn_blocking(move || Listener::new(n, &bytes, threshold)).await;
        let mut listener = match made {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => return off(&mut socket, &format!("{e:#}")).await,
            Err(e) => return off(&mut socket, &e.to_string()).await,
        };
        info!(model = %name, "a wake-word listener joined");
        let mut segments = Segmenter::new();
        let mut talking = false;
        let mut woke_ms = i64::MIN / 2;
        while let Some(Ok(msg)) = socket.recv().await {
            let b = match msg {
                Message::Binary(b) => b,
                Message::Text(t) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                    if let Some(on) = v.get("talking").and_then(|x| x.as_bool()) {
                        talking = on;
                    }
                    continue;
                }
                Message::Close(_) => break,
                _ => continue,
            };
            // Who's talking: stretches of speech while someone talks to
            // Argus are matched against the taught voices.
            if let Some(v) = voices.as_ref().filter(|v| v.listening()) {
                let pcm = argus_detect::speaker::from_s16(&crate::voices::s16(&b));
                for seg in segments.feed(&pcm) {
                    let now = crate::now_ms();
                    if !talking && now - woke_ms > AFTER_WAKE_MS {
                        continue;
                    }
                    match v.identify(&key, seg, now).await {
                        Ok(h) => {
                            let m = json!({ "speaker": h }).to_string();
                            if socket.send(Message::Text(m.into())).await.is_err() {
                                return;
                            }
                        }
                        Err(e) => warn!("voices: {e:#}"),
                    }
                }
            }
            // A settings change (off, another model, sensitivity) ends
            // this listener; the browser reconnects with the new ones.
            let s = w.settings();
            if !s.enabled
                || s.model.as_deref() != Some(name.as_str())
                || s.threshold != listener.threshold
            {
                return off(&mut socket, "the wake word settings changed").await;
            }
            let (l, r) = tokio::task::spawn_blocking(move || {
                let r = listener.feed(&b);
                (listener, r)
            })
            .await
            .expect("the wake-word task");
            listener = l;
            match r {
                Ok(Some(score)) => {
                    info!(model = %name, score, "wake word heard");
                    woke_ms = crate::now_ms();
                    let m = json!({ "wake": listener.model, "score": score }).to_string();
                    if socket.send(Message::Text(m.into())).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!("wake word: {e:#}");
                    return off(&mut socket, &format!("{e:#}")).await;
                }
            }
        }
    }
}
