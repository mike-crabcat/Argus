//! Setting the garage door up in the app: the saved settings, what can be
//! picked for them, and the door test.
//!
//! The settings live in `<storage root>/garage/settings.json`, with the
//! last door test's result, the settings before the last change (for
//! undo) and a short history of changes. Only the main token changes
//! them; any signed-in device can read them.
//!
//! The door test moves the door with someone watching: open (timing how
//! long the sensor takes to notice, and how long until "it's fully open"),
//! a close that Argus pulses again halfway (does that stop the opener?),
//! and a last close. Until it has passed, Argus never closes the door, by
//! hand or by auto-close. Changing the devices or the camera needs a new
//! test.
//!
//! HTTP:
//! * `GET /api/garage/settings` (any token): the settings, the test's
//!   result, the history, and what can be picked: switches (each channel
//!   of a multi-channel switch), contact sensors and cameras.
//! * `PUT /api/garage/settings` (main token): save and apply at once.
//!   Refused while the door moves, a close waits or the test runs.
//! * `DELETE /api/garage/settings`, `POST /api/garage/settings/undo`.
//! * `POST /api/garage/test` (main token) with `{"step": "start" |
//!   "opened" | "stop_check" | "answer" | "reopen" | "reopened" |
//!   "close"}` (and `"stop":
//!   "stopped" | "reversed" | "kept_closing"` for `answer`);
//!   `DELETE /api/garage/test` stops it.
//! * `GET /api/garage/detections/{camera}` (any token): what detection
//!   sees on a camera now, for drawing the doorway.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::{Command, Garage, GarageConfig, Now, Phase};

/// Who the door test's moves are logged as.
pub const TEST_BY: &str = "Door test";
/// History entries kept.
const CHANGES_KEPT: usize = 30;

/// The door test's result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TestResult {
    pub at_ms: i64,
    pub travel_seconds: u64,
    /// What a pulse mid-close did: "stopped", "reversed" or
    /// "kept_closing".
    pub stop: String,
}

/// One change to the settings, for the history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub at_ms: i64,
    pub what: String,
    pub by: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Before {
    pub config: Option<GarageConfig>,
    pub test: Option<TestResult>,
}

/// `settings.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    pub config: Option<GarageConfig>,
    pub test: Option<TestResult>,
    /// The settings before the last change, for undo.
    #[serde(default)]
    pub previous: Option<Before>,
    #[serde(default)]
    pub changes: VecDeque<Change>,
    #[serde(skip)]
    path: PathBuf,
}

impl Store {
    pub fn load(dir: &Path) -> Store {
        let path = dir.join("settings.json");
        let mut s: Store = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                warn!("garage: ignoring settings.json: {e}");
                Store::default()
            }),
            Err(_) => Store::default(),
        };
        s.path = path;
        s
    }

    fn save(&self) -> std::io::Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(self).unwrap_or_default();
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &self.path)
    }

    fn note(&mut self, at_ms: i64, what: String, by: &str) {
        self.changes.push_front(Change {
            at_ms,
            what,
            by: by.to_owned(),
        });
        self.changes.truncate(CHANGES_KEPT);
    }
}

/// Settings that make an earlier door test meaningless.
fn needs_new_test(a: &GarageConfig, b: &GarageConfig) -> bool {
    a.switch != b.switch
        || a.switch_property != b.switch_property
        || a.on != b.on
        || a.off != b.off
        || a.send_off != b.send_off
        || a.pulse_ms != b.pulse_ms
        || a.sensor != b.sensor
        || a.sensor_property != b.sensor_property
        || a.closed_value != b.closed_value
        || a.camera != b.camera
}

/// "Changed alerts and auto-close", for the history.
pub fn describe(old: Option<&GarageConfig>, new: Option<&GarageConfig>) -> String {
    let (a, b) = match (old, new) {
        (None, Some(_)) => return "Set up".into(),
        (Some(_), None) => return "Removed".into(),
        (None, None) => return "No change".into(),
        (Some(a), Some(b)) => (a, b),
    };
    let mut parts = Vec::new();
    if a.name != b.name {
        parts.push("name");
    }
    if a.switch != b.switch
        || a.switch_property != b.switch_property
        || a.sensor != b.sensor
        || a.on != b.on
        || a.off != b.off
        || a.send_off != b.send_off
        || a.pulse_ms != b.pulse_ms
        || a.sensor_property != b.sensor_property
        || a.closed_value != b.closed_value
    {
        parts.push("devices");
    }
    if a.camera != b.camera
        || a.doorway != b.doorway
        || a.block != b.block
        || a.min_score != b.min_score
        || a.clear_seconds != b.clear_seconds
        || a.arm_seconds != b.arm_seconds
        || a.detect_max_age_seconds != b.detect_max_age_seconds
        || a.stop_on_intrusion != b.stop_on_intrusion
    {
        parts.push("doorway");
    }
    if a.travel_seconds != b.travel_seconds || a.start_seconds != b.start_seconds {
        parts.push("door timing");
    }
    if a.left_open_minutes != b.left_open_minutes
        || a.repeat_minutes != b.repeat_minutes
        || a.night != b.night
    {
        parts.push("alerts");
    }
    if a.auto_close_at != b.auto_close_at
        || a.auto_close_empty_minutes != b.auto_close_empty_minutes
        || a.auto_close_warn_minutes != b.auto_close_warn_minutes
    {
        parts.push("auto-close");
    }
    match parts.len() {
        0 => "No change".into(),
        1 => format!("Changed {}", parts[0]),
        n => format!("Changed {} and {}", parts[..n - 1].join(", "), parts[n - 1]),
    }
}

// ---------------------------------------------------------------------------
// What can be picked.

/// One on/off setting of a switch: the whole switch, or one channel.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Channel {
    /// The setting, e.g. `state` or `state_l2`.
    pub property: String,
    /// The channel's name in Zigbee2MQTT (`l2`), empty for a one-channel
    /// switch.
    pub endpoint: String,
    pub on: Value,
    pub off: Value,
    /// Its value now.
    pub value: Value,
}

/// The settable on/off settings in a device's exposes.
pub fn channels(exposes: &Value, state: Option<&Value>) -> Vec<Channel> {
    let mut out = Vec::new();
    let Some(list) = exposes.as_array() else {
        return out;
    };
    let mut add = |f: &Value, endpoint: Option<&str>| {
        let settable = f.get("access").and_then(Value::as_u64).unwrap_or(0) & 2 != 0;
        let property = f.get("property").and_then(Value::as_str).unwrap_or("");
        if f.get("type").and_then(Value::as_str) != Some("binary")
            || !settable
            || !property.starts_with("state")
            || out.iter().any(|c: &Channel| c.property == property)
        {
            return;
        }
        let endpoint = endpoint
            .or_else(|| f.get("endpoint").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        out.push(Channel {
            property: property.to_owned(),
            endpoint,
            on: f.get("value_on").cloned().unwrap_or(json!("ON")),
            off: f.get("value_off").cloned().unwrap_or(json!("OFF")),
            value: state
                .and_then(|s| s.get(property))
                .cloned()
                .unwrap_or(Value::Null),
        });
    };
    for e in list {
        match e.get("type").and_then(Value::as_str) {
            Some("switch") => {
                let endpoint = e.get("endpoint").and_then(Value::as_str);
                for f in e
                    .get("features")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    add(f, endpoint);
                }
            }
            Some("binary") => add(e, None),
            _ => {}
        }
    }
    out
}

/// A door sensor setting: the property, and the value that means shut.
pub fn contact(exposes: &Value) -> Option<(String, Value)> {
    exposes.as_array()?.iter().find_map(|e| {
        let property = e.get("property").and_then(Value::as_str)?;
        (e.get("type").and_then(Value::as_str) == Some("binary") && property == "contact").then(
            || {
                // Zigbee2MQTT's contact is true when the magnet is there:
                // shut.
                (
                    property.to_owned(),
                    e.get("value_off").cloned().unwrap_or(json!(true)),
                )
            },
        )
    })
}

// ---------------------------------------------------------------------------
// The door test.

/// The door test, while it runs.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TestRun {
    /// "opening" (pulsed; tap when fully open), "opened" (next: the stop
    /// check), "stop_check" (closing; Argus pulses again halfway),
    /// "answer" (what did the door do?), "answered" (next: close, or
    /// first open it fully if it stopped part-way), "reopening",
    /// "closing", "passed".
    pub stage: String,
    pub started_ms: i64,
    /// When Argus pulsed to open.
    pub pulse_ms: i64,
    /// When the sensor showed the door moving.
    pub moved_ms: Option<i64>,
    /// The measured travel time, seconds.
    pub travel_seconds: Option<u64>,
    /// When Argus pulsed mid-close.
    pub stop_pulse_ms: Option<i64>,
    pub stop: Option<String>,
    /// After stopping part-way, Argus opened it fully again (most openers
    /// go back up on the pulse after a stop).
    pub reopened: bool,
    /// What went wrong at the last step, if anything.
    pub message: Option<String>,
}

impl Garage {
    /// Saves new settings (None: remove the garage) and applies them now.
    pub fn apply(
        self: &Arc<Self>,
        new: Option<GarageConfig>,
        by: &str,
    ) -> Result<(), (u16, String)> {
        let test = self.test.lock().unwrap();
        if test.as_ref().is_some_and(|t| t.stage != "passed") {
            return Err((409, "Finish or stop the door test first.".into()));
        }
        drop(test);
        if let Some(c) = &new {
            c.validate().map_err(|e| (400, format!("{e:#}")))?;
            if self.find_device(&c.switch).is_none() {
                return Err((400, format!("No Zigbee device called {:?}.", c.switch)));
            }
            if self.find_device(&c.sensor).is_none() {
                return Err((400, format!("No Zigbee device called {:?}.", c.sensor)));
            }
            if c.switch == c.sensor {
                return Err((400, "The switch and the door sensor must differ.".into()));
            }
            if let Some(cam) = &c.camera
                && !self.cameras.contains(cam)
            {
                return Err((400, format!("No camera called {cam:?}.")));
            }
        }
        {
            let door = self.door.lock().unwrap();
            if door.moving.is_some() || door.armed.is_some() {
                return Err((
                    409,
                    "Wait until the door has stopped and no close is waiting.".into(),
                ));
            }
        }
        let mut store = self.store.lock().unwrap();
        let old = store.config.clone();
        if old == new {
            return Ok(());
        }
        let what = describe(old.as_ref(), new.as_ref());
        store.previous = Some(Before {
            config: old.clone(),
            test: store.test.clone(),
        });
        let retest = match (&old, &new) {
            (Some(a), Some(b)) => needs_new_test(a, b),
            _ => true,
        };
        if retest && store.test.take().is_some() {
            store.note(crate::now_ms(), "Door test needed again".into(), "Argus");
        }
        store.config = new.clone();
        store.note(crate::now_ms(), what.clone(), by);
        if let Err(e) = store.save() {
            warn!("garage: saving settings: {e}");
            return Err((500, format!("Couldn't save the settings: {e}")));
        }
        let tested = store.test.is_some();
        drop(store);
        self.use_config(old.as_ref(), new, tested);
        info!(%by, %what, "garage: settings");
        Ok(())
    }

    /// Puts back the settings before the last change.
    pub fn undo(self: &Arc<Self>, by: &str) -> Result<(), (u16, String)> {
        if self
            .test
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|t| t.stage != "passed")
        {
            return Err((409, "Finish or stop the door test first.".into()));
        }
        {
            let door = self.door.lock().unwrap();
            if door.moving.is_some() || door.armed.is_some() {
                return Err((
                    409,
                    "Wait until the door has stopped and no close is waiting.".into(),
                ));
            }
        }
        let mut store = self.store.lock().unwrap();
        let Some(before) = store.previous.take() else {
            return Err((409, "Nothing to undo.".into()));
        };
        let old = store.config.clone();
        store.config = before.config.clone();
        store.test = before.test;
        store.note(crate::now_ms(), "Undid the last change".into(), by);
        if let Err(e) = store.save() {
            return Err((500, format!("Couldn't save the settings: {e}")));
        }
        let tested = store.test.is_some();
        drop(store);
        self.use_config(old.as_ref(), before.config, tested);
        Ok(())
    }

    /// Runs with `new` from now on.
    fn use_config(&self, old: Option<&GarageConfig>, new: Option<GarageConfig>, tested: bool) {
        let sensor_changed = old.map(|o| (&o.sensor, &o.sensor_property, &o.closed_value))
            != new
                .as_ref()
                .map(|n| (&n.sensor, &n.sensor_property, &n.closed_value));
        {
            let mut door = self.door.lock().unwrap();
            door.set_rules(
                new.as_ref()
                    .map_or_else(super::Rules::default, |c| c.rules(tested)),
            );
            if sensor_changed {
                door.forget_reading();
            }
        }
        *self.cfg.write().unwrap() = new.map(Arc::new);
        *self.seen.lock().unwrap() = Default::default();
        self.watch_camera();
        self.bump();
    }

    /// The settings and what can be picked, for the app.
    pub fn settings(&self, can_edit: bool) -> Value {
        let store = self.store.lock().unwrap().clone();
        let devices = self.zigbee.devices();
        let switches: Vec<Value> = devices
            .iter()
            .filter(|d| d.kind != "Coordinator")
            .filter_map(|d| {
                let ch = channels(&d.exposes, d.state.as_ref());
                (!ch.is_empty()).then(|| {
                    json!({
                        "ieee": d.ieee,
                        "name": d.name,
                        "model": d.model,
                        "vendor": d.vendor,
                        "description": d.description,
                        "available": d.available,
                        "state_ms": d.state_ms,
                        "channels": ch,
                    })
                })
            })
            .collect();
        let sensors: Vec<Value> = devices
            .iter()
            .filter_map(|d| {
                let (property, closed) = contact(&d.exposes)?;
                let value = d.state.as_ref().and_then(|s| s.get(&property)).cloned();
                Some(json!({
                    "ieee": d.ieee,
                    "name": d.name,
                    "model": d.model,
                    "vendor": d.vendor,
                    "description": d.description,
                    "available": d.available,
                    "state_ms": d.state_ms,
                    "property": property,
                    "closed_value": closed,
                    "closed": value.map(|v| v == closed),
                    "battery": d.state.as_ref().and_then(|s| s.get("battery")).cloned(),
                }))
            })
            .collect();
        let model = self.detector.as_ref().is_some_and(|d| d.has_model());
        let cameras: Vec<Value> = self
            .cameras
            .iter()
            .map(|c| {
                json!({
                    "name": c,
                    "detecting": self.detector.as_ref().is_some_and(|d| d.has_model() && d.running(c)),
                })
            })
            .collect();
        json!({
            "config": store.config,
            "test_result": store.test,
            "tested": store.test.is_some(),
            "test": self.test.lock().unwrap().clone(),
            "changes": store.changes,
            "can_undo": store.previous.is_some(),
            "can_edit": can_edit,
            "switches": switches,
            "sensors": sensors,
            "cameras": cameras,
            "detection_model": model,
            "defaults": serde_json::to_value(defaults()).unwrap_or_default(),
        })
    }

    /// What detection sees on `camera` now, as fractions of the picture.
    pub fn detections(&self, camera: &str) -> Value {
        let now = crate::now_ms();
        let running = self
            .detector
            .as_ref()
            .is_some_and(|d| d.has_model() && d.running(camera));
        let Some(f) = self.latest.get(camera).filter(|_| running) else {
            return json!({ "running": running, "boxes": [] });
        };
        let (w, h) = (f.width.max(1) as f32, f.height.max(1) as f32);
        let boxes: Vec<Value> = f
            .detections
            .iter()
            .map(|d| {
                json!({
                    "label": d.label,
                    "score": d.score,
                    "box": [d.bbox[0] / w, d.bbox[1] / h, d.bbox[2] / w, d.bbox[3] / h],
                })
            })
            .collect();
        json!({
            "running": true,
            "age_ms": now - f.wall_us / 1000,
            "boxes": boxes,
        })
    }

    /// Turns detection on for `camera` now (the app does this when the
    /// camera is picked, so the doorway can be checked before saving).
    pub fn detect_on(&self, camera: &str) -> Result<(), String> {
        if !self.cameras.iter().any(|c| c == camera) {
            return Err(format!("No camera called {camera:?}."));
        }
        match &self.detector {
            Some(d) => d.ensure(camera),
            None => Err("Detection isn't set up ([detect] in argus.toml).".into()),
        }
    }

    // ----- the door test

    /// A step of the door test, asked for by the app.
    pub fn test_command(
        self: &Arc<Self>,
        step: &str,
        stop: Option<&str>,
    ) -> Result<(), (u16, String)> {
        let Some(cfg) = self.cfg() else {
            return Err((409, "Set the garage door up first.".into()));
        };
        let conflict = |m: &str| Err((409, m.to_owned()));
        let now = self.now(&cfg);
        let mut test = self.test.lock().unwrap();
        let stage = test.as_ref().map(|t| t.stage.clone());
        match step {
            "start" => {
                if stage.as_deref().is_some_and(|s| s != "passed") {
                    return conflict("The door test is already running.");
                }
                self.door_command(Command::Open, &now, true)
                    .map_err(|e| (409, e))?;
                *test = Some(TestRun {
                    stage: "opening".into(),
                    started_ms: now.ms,
                    pulse_ms: now.ms,
                    moved_ms: None,
                    travel_seconds: None,
                    stop_pulse_ms: None,
                    stop: None,
                    reopened: false,
                    message: None,
                });
            }
            "opened" => {
                let Some(t) = test.as_mut().filter(|t| t.stage == "opening") else {
                    return conflict("The door test isn't opening the door.");
                };
                let Some(moved) = t.moved_ms else {
                    return conflict("The door sensor hasn't seen the door move yet.");
                };
                let travel = ((now.ms - t.pulse_ms) as f64 / 1000.0).ceil() as u64;
                let start = ((moved - t.pulse_ms) as f64 / 1000.0).ceil() as u64 + 5;
                t.travel_seconds = Some(travel.clamp(3, 120));
                t.stage = "opened".into();
                t.message = None;
                let mut c = (*cfg).clone();
                c.travel_seconds = travel.clamp(3, 120);
                c.start_seconds = start.clamp(3, 60);
                self.test_save(c, None);
                self.door.lock().unwrap().finish_opening();
            }
            "stop_check" => {
                let Some(t) = test.as_mut().filter(|t| t.stage == "opened") else {
                    return conflict("Open the door with the test first.");
                };
                self.door_command(Command::Close, &now, true)
                    .map_err(|e| (409, e))?;
                t.stage = "stop_check".into();
                t.stop_pulse_ms = None;
                t.message = None;
            }
            "answer" => {
                let Some(t) = test.as_mut().filter(|t| t.stage == "answer") else {
                    return conflict("Nothing to answer yet.");
                };
                let stop = match stop {
                    Some(s @ ("stopped" | "reversed" | "kept_closing")) => s.to_owned(),
                    _ => {
                        return Err((
                            400,
                            "send \"stop\": \"stopped\", \"reversed\" or \"kept_closing\"".into(),
                        ));
                    }
                };
                let mut c = (*cfg).clone();
                c.stop_on_intrusion = stop != "kept_closing";
                t.stop = Some(stop);
                t.stage = "answered".into();
                t.message = None;
                self.test_save(c, None);
                // It closed all the way: that's the close done.
                if self.door.lock().unwrap().phase == Phase::Closed {
                    self.test_pass(t);
                }
            }
            "reopen" => {
                let Some(t) = test
                    .as_mut()
                    .filter(|t| t.stage == "answered" && t.stop.as_deref() == Some("stopped"))
                else {
                    return conflict("The door doesn't need opening again.");
                };
                // One pulse: after a stop part-way down, most openers go
                // back up. The sensor still says "not shut", so the door's
                // state doesn't change.
                {
                    let mut door = self.door.lock().unwrap();
                    if door.phase != Phase::Open {
                        return conflict("The door isn't part open.");
                    }
                    door.last_pulse_ms = now.ms;
                    let mut fx = Vec::new();
                    door.add_log(now.ms, "opened", TEST_BY, &mut fx);
                    self.save(&door);
                }
                self.run(vec![super::Effect::Pulse]);
                t.stage = "reopening".into();
                t.message = None;
            }
            "reopened" => {
                let Some(t) = test.as_mut().filter(|t| t.stage == "reopening") else {
                    return conflict("The door test isn't opening the door.");
                };
                t.reopened = true;
                t.stage = "answered".into();
            }
            "close" => {
                let Some(t) = test.as_mut().filter(|t| t.stage == "answered") else {
                    return conflict("Answer what the door did first.");
                };
                if t.stop.as_deref() == Some("stopped") && !t.reopened {
                    return conflict(
                        "Open it fully first: after a stop, the next pulse usually sends the door back up.",
                    );
                }
                self.door_command(Command::Close, &now, true)
                    .map_err(|e| (409, e))?;
                t.stage = "closing".into();
                t.message = None;
            }
            _ => return Err((400, format!("unknown step {step:?}"))),
        }
        drop(test);
        self.bump();
        Ok(())
    }

    /// Stops the door test.
    pub fn test_stop(&self) {
        let mut test = self.test.lock().unwrap();
        *test = None;
        let mut door = self.door.lock().unwrap();
        door.testing = false;
        if door.armed.as_ref().is_some_and(|a| a.by == TEST_BY) {
            door.armed = None;
        }
        drop(door);
        drop(test);
        self.bump();
    }

    /// Runs a door command for the test (its closes are allowed).
    fn door_command(
        self: &Arc<Self>,
        cmd: Command,
        now: &Now,
        testing: bool,
    ) -> Result<(), String> {
        let Some(cfg) = self.cfg() else {
            return Err("Not set up.".into());
        };
        let mut door = self.door.lock().unwrap();
        let closed = self.read_sensor(&cfg);
        let mut fx = door.sensor(closed, now);
        door.testing = testing;
        let r = door.command(cmd.clone(), TEST_BY, now);
        if let Ok(more) = &r {
            fx.extend(more.iter().cloned());
            self.save(&door);
            info!(?cmd, "garage: door test");
        }
        drop(door);
        self.run(fx);
        r.map(|_| ())
    }

    /// Saves settings the test measured, without a new test or undo.
    fn test_save(&self, c: GarageConfig, result: Option<TestResult>) {
        let mut store = self.store.lock().unwrap();
        store.config = Some(c.clone());
        if let Some(r) = result {
            store.test = Some(r);
        }
        if let Err(e) = store.save() {
            warn!("garage: saving settings: {e}");
        }
        let tested = store.test.is_some();
        drop(store);
        self.door.lock().unwrap().set_rules(c.rules(tested));
        *self.cfg.write().unwrap() = Some(Arc::new(c));
    }

    fn test_pass(&self, t: &mut TestRun) {
        let Some(cfg) = self.cfg() else { return };
        t.stage = "passed".into();
        t.message = None;
        let result = TestResult {
            at_ms: crate::now_ms(),
            travel_seconds: cfg.travel_seconds,
            stop: t.stop.clone().unwrap_or_default(),
        };
        self.test_save((*cfg).clone(), Some(result));
        let mut store = self.store.lock().unwrap();
        store.note(crate::now_ms(), "Door test passed".into(), TEST_BY);
        if let Err(e) = store.save() {
            warn!("garage: saving settings: {e}");
        }
        drop(store);
        self.door.lock().unwrap().testing = false;
        info!("garage: door test passed");
    }

    /// Follows the door test as the door moves. True if it changed.
    pub(super) fn test_step(self: &Arc<Self>, cfg: &GarageConfig, now: &Now) -> bool {
        let mut test = self.test.lock().unwrap();
        let Some(t) = test.as_mut() else { return false };
        let before = t.clone();
        let (phase, fault, moving, since, armed) = {
            let d = self.door.lock().unwrap();
            (
                d.phase,
                d.fault.clone(),
                d.moving.clone(),
                d.since_ms,
                d.armed.is_some(),
            )
        };
        let fault_kind = fault.as_ref().map(|f| f.kind.as_str());
        match t.stage.as_str() {
            "opening" => {
                if t.moved_ms.is_none() && matches!(phase, Phase::Opening | Phase::Open) {
                    t.moved_ms = since.filter(|s| *s >= t.pulse_ms).or(Some(now.ms));
                }
                if fault_kind == Some("didnt_open") && phase == Phase::Closed {
                    *test = None;
                    drop(test);
                    self.door.lock().unwrap().testing = false;
                    return true;
                }
            }
            "stop_check" => match (phase, &moving) {
                (Phase::Closing, Some(m)) if t.stop_pulse_ms.is_none() => {
                    let half = cfg.travel_seconds as i64 * 500;
                    if now.ms - m.started_ms >= half {
                        drop(test);
                        let r = self.door_command(Command::Stop, now, true);
                        let mut test = self.test.lock().unwrap();
                        if let Some(t) = test.as_mut() {
                            match r {
                                Ok(()) => {
                                    t.stop_pulse_ms = Some(now.ms);
                                    t.stage = "answer".into();
                                }
                                Err(e) => t.message = Some(e),
                            }
                        }
                        return true;
                    }
                }
                (Phase::Closed, _) => {
                    t.stage = "answer".into();
                }
                (Phase::Open, None) if !armed => {
                    // The close was dropped or stopped before halfway.
                    t.stage = "opened".into();
                    t.message = Some(
                        fault
                            .map(|f| f.message)
                            .unwrap_or_else(|| "The close didn't start.".into()),
                    );
                }
                _ => {}
            },
            "closing" => {
                if phase == Phase::Closed {
                    self.test_pass(t);
                } else if phase == Phase::Open && moving.is_none() && !armed {
                    t.stage = "answered".into();
                    t.message = Some(
                        fault
                            .map(|f| f.message)
                            .unwrap_or_else(|| "The door didn't close.".into()),
                    );
                }
            }
            _ => {}
        }
        *t != before
    }
}

/// The settings a new garage starts from (the app fills in the devices).
pub fn defaults() -> GarageConfig {
    GarageConfig {
        name: super::default_name(),
        switch: String::new(),
        switch_property: super::default_switch_property(),
        on: super::default_on(),
        off: super::default_off(),
        send_off: true,
        pulse_ms: super::default_pulse_ms(),
        sensor: String::new(),
        sensor_property: super::default_sensor_property(),
        closed_value: super::default_closed_value(),
        travel_seconds: super::default_travel(),
        start_seconds: super::default_start(),
        camera: None,
        doorway: super::default_doorway(),
        block: super::default_block(),
        min_score: super::default_min_score(),
        detect_max_age_seconds: super::default_max_age(),
        clear_seconds: super::default_clear(),
        arm_seconds: super::default_arm(),
        stop_on_intrusion: true,
        left_open_minutes: super::default_left_open(),
        repeat_minutes: super::default_repeat(),
        night: super::default_night(),
        auto_close_at: None,
        auto_close_empty_minutes: None,
        auto_close_warn_minutes: super::default_warn(),
    }
}

pub mod http {
    use axum::Json;
    use axum::extract::{Path as UrlPath, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use serde::Deserialize;
    use serde_json::Value;

    use crate::http::{AppState, Role};

    fn no_zigbee() -> Response {
        (
            StatusCode::NOT_FOUND,
            "The garage door needs Argus's Zigbee network ([zigbee] in argus.toml).",
        )
            .into_response()
    }

    fn main_token_only() -> Response {
        (
            StatusCode::FORBIDDEN,
            "Only the computer (the main token) can change the garage door's settings.",
        )
            .into_response()
    }

    fn err((code, msg): (u16, String)) -> Response {
        (
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
            msg,
        )
            .into_response()
    }

    pub async fn get(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        Json(g.settings(role == Role::Admin)).into_response()
    }

    pub async fn put(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(body): Json<Value>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        if role != Role::Admin {
            return main_token_only();
        }
        let cfg: super::GarageConfig = match serde_json::from_value(body) {
            Ok(c) => c,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        };
        match g.apply(Some(cfg), "Computer") {
            Ok(()) => Json(g.settings(true)).into_response(),
            Err(e) => err(e),
        }
    }

    pub async fn delete(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        if role != Role::Admin {
            return main_token_only();
        }
        match g.apply(None, "Computer") {
            Ok(()) => Json(g.settings(true)).into_response(),
            Err(e) => err(e),
        }
    }

    pub async fn undo(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        if role != Role::Admin {
            return main_token_only();
        }
        match g.undo("Computer") {
            Ok(()) => Json(g.settings(true)).into_response(),
            Err(e) => err(e),
        }
    }

    #[derive(Deserialize)]
    pub struct Step {
        step: String,
        stop: Option<String>,
    }

    pub async fn test(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(b): Json<Step>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        if role != Role::Admin {
            return main_token_only();
        }
        match g.test_command(&b.step, b.stop.as_deref()) {
            Ok(()) => Json(g.status()).into_response(),
            Err(e) => err(e),
        }
    }

    pub async fn test_stop(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        if role != Role::Admin {
            return main_token_only();
        }
        g.test_stop();
        Json(g.status()).into_response()
    }

    pub async fn detections(
        State(st): State<AppState>,
        UrlPath(camera): UrlPath<String>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        Json(g.detections(&camera)).into_response()
    }

    pub async fn detect_on(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        UrlPath(camera): UrlPath<String>,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return no_zigbee();
        };
        if role != Role::Admin {
            return main_token_only();
        }
        match g.detect_on(&camera) {
            Ok(()) => Json(g.detections(&camera)).into_response(),
            Err(e) => (StatusCode::CONFLICT, e).into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_each_channel_of_a_multi_channel_switch() {
        let exposes = json!([
            {"type": "switch", "endpoint": "l1", "features": [
                {"type": "binary", "name": "state", "property": "state_l1", "access": 7,
                 "value_on": "ON", "value_off": "OFF", "endpoint": "l1"}]},
            {"type": "switch", "endpoint": "l2", "features": [
                {"type": "binary", "name": "state", "property": "state_l2", "access": 7,
                 "value_on": "ON", "value_off": "OFF", "endpoint": "l2"}]},
            {"type": "binary", "name": "child_lock", "property": "child_lock", "access": 3},
            {"type": "numeric", "name": "linkquality", "property": "linkquality", "access": 1}
        ]);
        let state = json!({"state_l1": "ON", "state_l2": "OFF"});
        let ch = channels(&exposes, Some(&state));
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[1].property, "state_l2");
        assert_eq!(ch[1].endpoint, "l2");
        assert_eq!(ch[1].value, json!("OFF"));
        // A one-channel switch.
        let one = json!([{"type": "switch", "features": [
            {"type": "binary", "name": "state", "property": "state", "access": 7,
             "value_on": "ON", "value_off": "OFF"}]}]);
        let ch = channels(&one, None);
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0].endpoint, "");
        // A contact sensor isn't a switch, but is a door sensor.
        let sensor = json!([{"type": "binary", "name": "contact", "property": "contact",
                             "access": 1, "value_on": false, "value_off": true}]);
        assert!(channels(&sensor, None).is_empty());
        assert_eq!(contact(&sensor), Some(("contact".into(), json!(true))));
        assert_eq!(contact(&one), None);
    }

    #[test]
    fn changes_are_described_and_devices_need_a_new_test() {
        let mut a = defaults();
        a.switch = "relay".into();
        a.sensor = "contact".into();
        assert_eq!(describe(None, Some(&a)), "Set up");
        let mut b = a.clone();
        b.left_open_minutes = 30;
        b.auto_close_at = Some("22:00".into());
        assert_eq!(
            describe(Some(&a), Some(&b)),
            "Changed alerts and auto-close"
        );
        assert!(!needs_new_test(&a, &b));
        b.switch_property = "state_l2".into();
        assert!(needs_new_test(&a, &b));
        b.camera = Some("garage".into());
        assert_eq!(
            describe(Some(&a), Some(&b)),
            "Changed devices, doorway, alerts and auto-close"
        );
    }

    #[test]
    fn the_store_round_trips() {
        let dir = std::env::temp_dir().join(format!("argus-garage-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Store::load(&dir);
        assert!(s.config.is_none());
        let mut c = defaults();
        c.switch = "relay".into();
        c.sensor = "contact".into();
        s.config = Some(c.clone());
        s.note(1, "Set up".into(), "Computer");
        s.save().unwrap();
        let back = Store::load(&dir);
        assert_eq!(back.config, Some(c));
        assert_eq!(back.changes.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
