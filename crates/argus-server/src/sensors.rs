//! Home sensors: what each Zigbee device last reported, how fresh that is,
//! and a history of it (see [`argus_sensors`]).
//!
//! [`Sensors`] follows [`Zigbee`]'s change counter, normalises each new
//! device state and writes it to `sensors.db` under the storage root. The
//! latest readings survive a restart with their real age: a state that
//! Zigbee2MQTT or the broker replays at start-up (retained) keeps the time
//! it was first heard, unless Zigbee2MQTT sends `last_seen`.
//!
//! HTTP (any token): `GET /api/sensors` lists every device with its latest
//! reading and freshness (`?after=V` waits up to 25 s for a change, like
//! `/api/zigbee`); `GET /api/sensors/{ieee}/history?kind=temperature&hours=24`
//! (or `from`/`to` in Unix ms) gives one value over time.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use argus_sensors::history::History;
use argus_sensors::{Band, Freshness, Reading, Thresholds};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::zigbee::Zigbee;

/// `[sensors]`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SensorsConfig {
    /// A reading older than this is stale (grey on the map), minutes.
    #[serde(default = "default_stale_minutes")]
    pub stale_minutes: u64,
    /// A reading older than this is offline, hours.
    #[serde(default = "default_offline_hours")]
    pub offline_hours: u64,
    /// How long the reading history is kept, days.
    #[serde(default = "default_keep_days")]
    pub keep_days: u64,
    /// Rooms colder than this get the cold tint on the map, °C.
    #[serde(default = "default_cold_below")]
    pub cold_below: f64,
    /// Rooms warmer than this get the warm tint, °C.
    #[serde(default = "default_warm_above")]
    pub warm_above: f64,
    /// Rooms warmer than this get the hot tint, °C.
    #[serde(default = "default_hot_above")]
    pub hot_above: f64,
}

fn default_stale_minutes() -> u64 {
    75
}
fn default_offline_hours() -> u64 {
    6
}
fn default_keep_days() -> u64 {
    90
}
fn default_cold_below() -> f64 {
    19.0
}
fn default_warm_above() -> f64 {
    25.0
}
fn default_hot_above() -> f64 {
    30.0
}

impl Default for SensorsConfig {
    fn default() -> Self {
        SensorsConfig {
            stale_minutes: default_stale_minutes(),
            offline_hours: default_offline_hours(),
            keep_days: default_keep_days(),
            cold_below: default_cold_below(),
            warm_above: default_warm_above(),
            hot_above: default_hot_above(),
        }
    }
}

impl SensorsConfig {
    pub fn validate(&self) -> Result<()> {
        if self.stale_minutes == 0 || self.offline_hours * 60 <= self.stale_minutes {
            anyhow::bail!("[sensors] offline_hours must be longer than stale_minutes");
        }
        if self.keep_days == 0 {
            anyhow::bail!("[sensors] keep_days must be at least 1");
        }
        if !(self.cold_below <= self.warm_above && self.warm_above <= self.hot_above) {
            anyhow::bail!("[sensors] needs cold_below <= warm_above <= hot_above");
        }
        Ok(())
    }

    pub fn thresholds(&self) -> Thresholds {
        Thresholds {
            stale_ms: self.stale_minutes as i64 * 60_000,
            offline_ms: self.offline_hours as i64 * 3_600_000,
        }
    }

    pub fn band(&self) -> Band {
        Band {
            cold_below: self.cold_below,
            warm_above: self.warm_above,
            hot_above: self.hot_above,
        }
    }
}

/// One device as the map sees it.
#[derive(Clone, Debug, Serialize)]
pub struct SensorView {
    pub ieee: String,
    pub name: String,
    /// "Router" or "EndDevice".
    #[serde(rename = "type")]
    pub kind: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub description: Option<String>,
    /// What it can report ([`argus_sensors::KINDS`]).
    pub kinds: Vec<&'static str>,
    pub reading: Option<Reading>,
    /// When the reading was heard, Unix ms.
    pub updated_ms: Option<i64>,
    pub available: Option<bool>,
    pub status: Freshness,
}

#[derive(Default)]
struct Seen {
    /// Per device: the Zigbee state time last recorded, and the reading's
    /// own time then.
    recorded: HashMap<String, (i64, i64)>,
    /// Latest reading per device, with its time (from the database at
    /// start, then as heard).
    latest: HashMap<String, (i64, Reading)>,
}

pub struct Sensors {
    zigbee: Arc<Zigbee>,
    history: Mutex<History>,
    seen: Mutex<Seen>,
    cfg: SensorsConfig,
}

impl Sensors {
    /// Opens `sensors.db` under `storage_root`.
    pub fn open(zigbee: Arc<Zigbee>, storage_root: &Path, cfg: SensorsConfig) -> Result<Arc<Self>> {
        Self::with_history(
            zigbee,
            History::open(&storage_root.join("sensors.db"))?,
            cfg,
        )
    }

    pub fn with_history(
        zigbee: Arc<Zigbee>,
        history: History,
        cfg: SensorsConfig,
    ) -> Result<Arc<Self>> {
        let mut seen = Seen::default();
        for (ieee, t, r) in history.latest()? {
            seen.latest.insert(ieee, (t, r));
        }
        Ok(Arc::new(Sensors {
            zigbee,
            history: Mutex::new(history),
            seen: Mutex::new(seen),
            cfg,
        }))
    }

    pub fn zigbee(&self) -> &Arc<Zigbee> {
        &self.zigbee
    }

    pub fn thresholds(&self) -> Thresholds {
        self.cfg.thresholds()
    }

    pub fn band(&self) -> Band {
        self.cfg.band()
    }

    /// Records any device state that's new since the last call. Returns
    /// how many devices had one.
    pub fn sync(&self) -> usize {
        let devices = self.zigbee.devices();
        let mut seen = self.seen.lock().unwrap();
        let mut n = 0;
        for d in devices {
            let (Some(state), Some(state_ms)) = (&d.state, d.state_ms) else {
                continue;
            };
            if seen.recorded.get(&d.ieee).is_some_and(|r| r.0 >= state_ms) {
                continue;
            }
            let reading = argus_sensors::normalise(&d.exposes, state);
            let first = !seen.recorded.contains_key(&d.ieee);
            let mut t = argus_sensors::last_seen(state).unwrap_or(state_ms);
            // The first state after a restart is usually a replay of the
            // last one (retained): if it is the reading already on file,
            // it keeps that reading's time.
            if first
                && argus_sensors::last_seen(state).is_none()
                && let Some((old_t, old)) = seen.latest.get(&d.ieee)
                && same_values(old, &reading)
            {
                t = *old_t;
            }
            seen.recorded.insert(d.ieee.clone(), (state_ms, t));
            if reading.is_empty() {
                continue;
            }
            n += 1;
            if seen.latest.get(&d.ieee).is_none_or(|l| l.0 <= t) {
                seen.latest.insert(d.ieee.clone(), (t, reading.clone()));
            }
            if let Err(e) = self.history.lock().unwrap().record(&d.ieee, t, &reading) {
                warn!(ieee = %d.ieee, "sensors: recording a reading: {e:#}");
            }
        }
        n
    }

    /// Forgets history older than `[sensors] keep_days`.
    pub fn prune(&self, now_ms: i64) {
        let before = now_ms - self.cfg.keep_days as i64 * 86_400_000;
        match self.history.lock().unwrap().prune(before) {
            Ok(0) => {}
            Ok(n) => debug!(values = n, "sensors: pruned old readings"),
            Err(e) => warn!("sensors: pruning: {e:#}"),
        }
    }

    /// Every device on the network with its latest reading.
    pub fn list(&self, now_ms: i64) -> Vec<SensorView> {
        let th = self.thresholds();
        let seen = self.seen.lock().unwrap();
        self.zigbee
            .devices()
            .into_iter()
            .map(|d| {
                let latest = seen.latest.get(&d.ieee);
                let updated_ms = latest.map(|l| l.0);
                SensorView {
                    kinds: argus_sensors::kinds(&d.exposes),
                    reading: latest.map(|l| l.1.clone()),
                    updated_ms,
                    available: d.available,
                    status: argus_sensors::freshness(updated_ms, d.available, now_ms, th),
                    ieee: d.ieee,
                    name: d.name,
                    kind: d.kind,
                    model: d.model,
                    vendor: d.vendor,
                    description: d.description,
                }
            })
            .collect()
    }

    pub fn series(
        &self,
        ieee: &str,
        kind: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<(i64, f64)>> {
        self.history
            .lock()
            .unwrap()
            .series(ieee, kind, from_ms, to_ms)
    }

    /// Follows the Zigbee network until the task is dropped: records new
    /// states as they arrive and prunes the history daily.
    pub fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut changes = me.zigbee.changes();
            let mut last_prune = 0;
            loop {
                let s = me.clone();
                let _ = tokio::task::spawn_blocking(move || s.sync()).await;
                let now = crate::now_ms();
                if now - last_prune > 86_400_000 {
                    let s = me.clone();
                    let _ = tokio::task::spawn_blocking(move || s.prune(now)).await;
                    last_prune = now;
                }
                // Also wake hourly so pruning happens on a quiet network.
                let _ = tokio::time::timeout(Duration::from_secs(3600), changes.changed()).await;
            }
        })
    }
}

/// Whether two readings report the same values (link quality aside).
fn same_values(a: &Reading, b: &Reading) -> bool {
    argus_sensors::KINDS
        .iter()
        .filter(|k| **k != "linkquality")
        .all(|k| a.get(k) == b.get(k))
}

pub mod http {
    use axum::Json;
    use axum::extract::{Path as UrlPath, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use serde::Deserialize;
    use serde_json::json;

    use crate::http::AppState;

    fn sensors(st: &AppState) -> Option<std::sync::Arc<super::Sensors>> {
        st.sensors.clone()
    }

    fn not_set_up() -> Response {
        (
            StatusCode::NOT_FOUND,
            "Zigbee isn't set up ([zigbee] in argus.toml)",
        )
            .into_response()
    }

    #[derive(Deserialize)]
    pub struct ListQuery {
        after: Option<u64>,
    }

    const LONG_POLL: std::time::Duration = std::time::Duration::from_secs(25);

    pub async fn list(State(st): State<AppState>, Query(q): Query<ListQuery>) -> Response {
        let Some(s) = sensors(&st) else {
            return not_set_up();
        };
        let version = match q.after {
            Some(after) => s.zigbee().wait_change(after, LONG_POLL).await,
            None => s.zigbee().version(),
        };
        // Make sure what just changed is in the list.
        let s2 = s.clone();
        let _ = tokio::task::spawn_blocking(move || s2.sync()).await;
        let now = crate::now_ms();
        Json(json!({
            "version": version,
            "now_ms": now,
            "thresholds": s.thresholds(),
            "band": s.band(),
            "sensors": s.list(now),
        }))
        .into_response()
    }

    #[derive(Deserialize)]
    pub struct HistoryQuery {
        #[serde(default = "default_kind")]
        kind: String,
        /// The last this many hours (default 24), unless `from` is given.
        hours: Option<f64>,
        from: Option<i64>,
        to: Option<i64>,
    }

    fn default_kind() -> String {
        "temperature".into()
    }

    pub async fn history(
        State(st): State<AppState>,
        UrlPath(ieee): UrlPath<String>,
        Query(q): Query<HistoryQuery>,
    ) -> Response {
        let Some(s) = sensors(&st) else {
            return not_set_up();
        };
        if !argus_sensors::KINDS.contains(&q.kind.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                format!("kind must be one of {}", argus_sensors::KINDS.join(", ")),
            )
                .into_response();
        }
        let now = crate::now_ms();
        let to = q.to.unwrap_or(now);
        let hours = q.hours.unwrap_or(24.0).clamp(0.0, 24.0 * 400.0);
        let from = q.from.unwrap_or(to - (hours * 3_600_000.0) as i64);
        let kind = q.kind.clone();
        let id = ieee.clone();
        let r = tokio::task::spawn_blocking(move || s.series(&id, &kind, from, to)).await;
        match r {
            Ok(Ok(points)) => Json(json!({
                "ieee": ieee,
                "kind": q.kind,
                "from_ms": from,
                "to_ms": to,
                "points": points,
            }))
            .into_response(),
            Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn network() -> Arc<Zigbee> {
        let (z, _rx) = Zigbee::detached("argus");
        z.handle(
            "argus/bridge/devices",
            json!([{
                "ieee_address": "0x00158d0001",
                "friendly_name": "Mikes Office Temp",
                "type": "EndDevice",
                "supported": true,
                "interview_completed": true,
                "definition": {
                    "model": "WSDCGQ11LM",
                    "vendor": "Aqara",
                    "description": "Temperature, humidity and pressure sensor",
                    "exposes": [
                        {"type": "numeric", "property": "temperature", "unit": "°C"},
                        {"type": "numeric", "property": "humidity", "unit": "%"},
                        {"type": "numeric", "property": "pressure", "unit": "hPa"},
                        {"type": "numeric", "property": "battery", "unit": "%"}
                    ]
                }
            }])
            .to_string()
            .as_bytes(),
        );
        z
    }

    #[test]
    fn records_new_states_once() {
        let z = network();
        let s = Sensors::with_history(z.clone(), History::in_memory().unwrap(), Default::default())
            .unwrap();
        assert_eq!(s.sync(), 0);
        let list = s.list(crate::now_ms());
        assert_eq!(
            list[0].kinds,
            ["temperature", "humidity", "pressure", "battery"]
        );
        assert_eq!(list[0].status, Freshness::Unknown);

        z.handle(
            "argus/Mikes Office Temp",
            br#"{"temperature": 23.8, "humidity": 54, "pressure": 1013, "battery": 100}"#,
        );
        assert_eq!(s.sync(), 1);
        assert_eq!(s.sync(), 0);
        let list = s.list(crate::now_ms());
        assert_eq!(list[0].reading.as_ref().unwrap().temperature, Some(23.8));
        assert_eq!(list[0].status, Freshness::Fresh);
        let pts = s
            .series("0x00158d0001", "temperature", 0, i64::MAX)
            .unwrap();
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].1, 23.8);
    }

    #[test]
    fn a_replayed_state_keeps_its_age() {
        let dir = tempfile::tempdir().unwrap();
        let hours_ago = crate::now_ms() - 3 * 3_600_000;
        {
            let mut h = History::open(&dir.path().join("sensors.db")).unwrap();
            let r = Reading {
                temperature: Some(36.2),
                ..Default::default()
            };
            h.record("0x00158d0001", hours_ago, &r).unwrap();
        }
        let z = network();
        // The broker hands back the retained state at start-up.
        z.handle("argus/Mikes Office Temp", br#"{"temperature": 36.2}"#);
        let s = Sensors::open(z.clone(), dir.path(), Default::default()).unwrap();
        s.sync();
        let v = &s.list(crate::now_ms())[0];
        assert_eq!(v.updated_ms, Some(hours_ago));
        assert_eq!(v.status, Freshness::Stale);
        // A real new report is fresh.
        std::thread::sleep(std::time::Duration::from_millis(2));
        z.handle("argus/Mikes Office Temp", br#"{"temperature": 31.0}"#);
        s.sync();
        assert_eq!(s.list(crate::now_ms())[0].status, Freshness::Fresh);
    }

    #[test]
    fn config_checks() {
        assert!(SensorsConfig::default().validate().is_ok());
        let bad = SensorsConfig {
            offline_hours: 1,
            stale_minutes: 90,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}
