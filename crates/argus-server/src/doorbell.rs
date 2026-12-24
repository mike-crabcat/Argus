//! Doorbell presses. Argus asks the doorbell camera (the one chosen in
//! Set up > Doorbell) about its button twice a second over the Reolink HTTP
//! API (`GetEvents`' `visitor`), straight from the camera, no Home
//! Assistant. A press becomes a `ring` event on that camera (so the fridge
//! chimes and shows the door, and the event list and alerts see it), takes
//! stills, and sends "Someone's at the door" to every phone.
//!
//! * `GET /api/doorbell` (any token): which camera, whether it reports
//!   presses, the last ring, and any error.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use argus_store::Index;
use serde::Serialize;
use tracing::{info, warn};

use crate::push::{Notification, Notifier};
use crate::reolink;

/// How often to ask the doorbell about its button.
const POLL: Duration = Duration::from_millis(500);
/// A press within this long of the last one is the same ring.
const SAME_RING_MS: i64 = 10_000;
/// A ring event lasts this long (it's a moment, not a detection).
const RING_MS: i64 = 5_000;

/// How to reach a camera's Reolink API: (base, user, password).
pub type Api = (url::Url, String, String);

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    /// The doorbell camera, if one is chosen.
    pub camera: Option<String>,
    /// Whether it reports button presses; None until asked.
    pub supported: Option<bool>,
    pub last_ring_ms: Option<i64>,
    pub error: Option<String>,
}

/// Rising edges, merged within [`SAME_RING_MS`].
#[derive(Default)]
pub struct Edge {
    pressed: bool,
    last_ring_ms: Option<i64>,
}

impl Edge {
    /// Feeds one reading; true when it's a new ring.
    pub fn observe(&mut self, now_ms: i64, pressed: bool) -> bool {
        let rising = pressed && !self.pressed;
        self.pressed = pressed;
        if rising && self.last_ring_ms.is_none_or(|t| now_ms - t >= SAME_RING_MS) {
            self.last_ring_ms = Some(now_ms);
            return true;
        }
        false
    }
}

pub struct Doorbell {
    status: Mutex<Status>,
}

impl Default for Doorbell {
    fn default() -> Self {
        Doorbell {
            status: Mutex::new(Status::default()),
        }
    }
}

/// What to do with a ring: record it, stills, tell the phones.
pub struct Ring {
    pub index: Arc<Mutex<Index>>,
    pub notifier: Option<Arc<Notifier>>,
    /// Takes stills for an event, per camera (and looks for faces).
    pub stills: HashMap<String, crate::detect::OnEvent>,
    /// Who it is, if the doorbell camera looks for faces.
    pub faces: Option<Arc<crate::faces::Faces>>,
    /// Names for the people faces are matched to.
    pub home: Option<Arc<crate::home::Home>>,
    /// Answers the door, if set up.
    pub greeter: Option<Arc<crate::greeter::Greeter>>,
}

/// How long the doorbell's notification waits for a name.
const NAME_WAIT: Duration = Duration::from_secs(4);

/// The notification's title for a ring, given who Argus thinks it is.
pub fn ring_title(name: Option<&str>, level: Option<crate::faces::Level>) -> String {
    use crate::faces::Level;
    match (name, level) {
        (Some(n), Some(Level::Sure)) => format!("{n} is at the door"),
        (Some(n), Some(Level::Probably)) => format!("Probably {n} at the door"),
        _ => "Someone's at the door".into(),
    }
}

impl Ring {
    /// Records a ring at `now_ms` on `camera`; returns the event id.
    pub async fn ring(&self, camera: &str, now_ms: i64) -> anyhow::Result<i64> {
        let id = self.index.lock().unwrap().add_event(
            camera,
            now_ms,
            now_ms + RING_MS,
            "reolink",
            "ring",
        )?;
        info!(camera, "the doorbell rang");
        if let Some(f) = self.stills.get(camera) {
            f(id);
        }
        if let Some(g) = &self.greeter {
            g.on_ring(camera, id);
        }
        if let Some(n) = self.notifier.clone() {
            // Wait a moment for a name, without holding up the doorbell.
            let faces = self.faces.clone();
            let home = self.home.clone();
            let camera = camera.to_owned();
            let url = crate::alerts::replay_url(&camera, now_ms - 2_000);
            tokio::spawn(async move {
                let who = match &faces {
                    Some(f) => f.wait(id, NAME_WAIT).await,
                    None => None,
                };
                let name = who
                    .as_ref()
                    .and_then(|w| w.person.as_ref())
                    .and_then(|p| home.as_ref()?.person(p))
                    .map(|p| p.name);
                let note = Notification {
                    title: ring_title(name.as_deref(), who.map(|w| w.level)),
                    body: "The doorbell rang.".into(),
                    url,
                    tag: "doorbell".into(),
                    camera: Some(camera),
                    event: Some(id),
                    ..Default::default()
                };
                n.send(&note, None).await;
            });
        }
        Ok(id)
    }
}

impl Doorbell {
    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn set(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
    }

    /// Watches the doorbell chosen in `home` for as long as Argus runs.
    /// `apis` has each Reolink camera's API.
    pub fn spawn(
        self: Arc<Self>,
        home: Arc<crate::home::Home>,
        apis: HashMap<String, Api>,
        ring: Ring,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut client: Option<(String, reolink::Client)> = None;
            let mut edge = Edge::default();
            let mut backoff = Duration::from_secs(1);
            loop {
                let camera = home.settings().doorbell;
                self.set(|s| s.camera = camera.clone());
                let Some(camera) = camera else {
                    client = None;
                    self.set(|s| {
                        s.supported = None;
                        s.error = None;
                    });
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                };
                if client.as_ref().is_none_or(|(c, _)| *c != camera) {
                    client = None;
                    edge = Edge::default();
                    self.set(|s| {
                        s.supported = None;
                        s.error = None;
                    });
                    match apis.get(&camera) {
                        Some((base, user, password)) => {
                            match reolink::Client::new(base, user, password) {
                                Ok(c) => client = Some((camera.clone(), c)),
                                Err(e) => self.set(|s| s.error = Some(format!("{e:#}"))),
                            }
                        }
                        None => self.set(|s| {
                            s.supported = Some(false);
                            s.error =
                                Some(format!("{camera} isn't a Reolink camera Argus can ask"));
                        }),
                    }
                    if client.is_none() {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        continue;
                    }
                }
                let (_, c) = client.as_mut().expect("a client");
                match c.visitor().await {
                    Ok(Some(pressed)) => {
                        backoff = Duration::from_secs(1);
                        self.set(|s| {
                            s.supported = Some(true);
                            s.error = None;
                        });
                        let now = chrono::Utc::now().timestamp_millis();
                        if edge.observe(now, pressed) {
                            self.set(|s| s.last_ring_ms = Some(now));
                            if let Err(e) = ring.ring(&camera, now).await {
                                warn!("doorbell ring: {e:#}");
                            }
                        }
                        tokio::time::sleep(POLL).await;
                    }
                    Ok(None) => {
                        self.set(|s| {
                            s.supported = Some(false);
                            s.error = None;
                        });
                        // Look again now and then (firmware updates).
                        tokio::time::sleep(Duration::from_secs(300)).await;
                    }
                    Err(e) => {
                        if self.status().error.is_none() {
                            warn!(camera = %camera, "doorbell: {e:#}");
                        }
                        self.set(|s| s.error = Some(format!("{e:#}")));
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        })
    }
}

pub mod http {
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};

    use crate::http::AppState;

    pub async fn status(State(st): State<AppState>) -> Response {
        match &st.doorbell {
            Some(d) => Json(d.status()).into_response(),
            None => (StatusCode::NOT_FOUND, "no doorbell").into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_rings_once() {
        let mut e = Edge::default();
        assert!(!e.observe(0, false));
        assert!(e.observe(500, true));
        // Held down: still the same ring.
        assert!(!e.observe(1_000, true));
        // Let go and pressed again straight away: the same ring.
        assert!(!e.observe(1_500, false));
        assert!(!e.observe(2_000, true));
        assert!(!e.observe(2_500, false));
        // Ten seconds on: a new ring.
        assert!(e.observe(10_600, true));
    }

    #[test]
    fn ring_titles() {
        use crate::faces::Level;
        assert_eq!(
            ring_title(Some("Sarah"), Some(Level::Sure)),
            "Sarah is at the door"
        );
        assert_eq!(
            ring_title(Some("Sarah"), Some(Level::Probably)),
            "Probably Sarah at the door"
        );
        assert_eq!(
            ring_title(None, Some(Level::Unknown)),
            "Someone's at the door"
        );
        assert_eq!(ring_title(None, None), "Someone's at the door");
    }

    #[test]
    fn reads_the_visitor() {
        use serde_json::json;
        let r = |v: serde_json::Value| vec![json!({"cmd": "GetEvents", "code": 0, "value": v})];
        assert_eq!(
            reolink::parse_visitor(&r(json!({"visitor": {"support": 1, "alarm_state": 1}}))),
            Some(true)
        );
        assert_eq!(
            reolink::parse_visitor(&r(json!({"visitor": {"support": 1, "alarm_state": 0}}))),
            Some(false)
        );
        // A camera that isn't a doorbell.
        assert_eq!(
            reolink::parse_visitor(&r(json!({"visitor": {"support": 0, "alarm_state": 0}}))),
            None
        );
        assert_eq!(reolink::parse_visitor(&r(json!({"md": {}}))), None);
    }
}
