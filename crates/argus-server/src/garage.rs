//! The garage door: one Zigbee switch that pulses the opener (it only
//! toggles), one Zigbee contact sensor that says whether the door is shut,
//! and the garage camera watching the doorway.
//!
//! Argus turns that into Open and Close. A command says what you want, not
//! "toggle": Argus pulses only when the sensor says the door isn't already
//! there. Between "closed" and "not closed" it keeps time against the
//! door's travel time, so it knows when the door is opening or closing,
//! and when something didn't happen ("didn't open", "didn't close").
//!
//! Closing is the risky direction, and this opener has no safety beam, so
//! a close is never blind:
//!
//! * A close is *armed*, then fires once the camera's detections have shown
//!   no person or animal in the doorway zone for `clear_seconds`. If the
//!   doorway never clears, the close is dropped after `arm_seconds`.
//! * Without fresh detections from the garage camera (camera off, model
//!   behind), nothing closes the door from Argus. Opening still works.
//! * If someone walks into the doorway while it closes, Argus pulses once
//!   more, which stops most openers, and reports "stopped".
//!
//! It also notices moves it didn't ask for (wall button, car remote), logs
//! every move with who or what did it (and a still from the camera, kept on
//! local disk), and sends notifications: left open, opened at night,
//! didn't open or close, auto-close warnings, device trouble.
//!
//! HTTP (any token, so every signed-in phone can use it):
//! `GET /api/garage` (`?after=V` waits up to 25 s for a change),
//! `POST /api/garage/open`, `/close`, `/stop`, `/cancel`,
//! `POST /api/garage/snooze` (`{"minutes": 60}` or `{"until": "morning"}`),
//! `DELETE /api/garage/snooze`, `GET /api/garage/stills/{id}`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{Datelike, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::push::{Notification, Notifier};
use crate::zigbee::Zigbee;

/// `[garage]`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GarageConfig {
    /// What the app calls it.
    #[serde(default = "default_name")]
    pub name: String,
    /// The switch that pulses the opener: IEEE address or Zigbee name.
    pub switch: String,
    /// The setting that turns it on, as Zigbee2MQTT names it.
    #[serde(default = "default_switch_property")]
    pub switch_property: String,
    #[serde(default = "default_on")]
    pub on: Value,
    /// Sent `pulse_ms` after `on`, if `send_off`.
    #[serde(default = "default_off")]
    pub off: Value,
    /// False for a switch that turns itself off (an "inching" setting).
    #[serde(default = "default_true")]
    pub send_off: bool,
    #[serde(default = "default_pulse_ms")]
    pub pulse_ms: u64,
    /// The door's contact sensor: IEEE address or Zigbee name.
    pub sensor: String,
    #[serde(default = "default_sensor_property")]
    pub sensor_property: String,
    /// The sensor value that means shut.
    #[serde(default = "default_closed_value")]
    pub closed_value: Value,
    /// How long the door takes to open or close, seconds.
    #[serde(default = "default_travel")]
    pub travel_seconds: u64,
    /// After an open pulse, how long the sensor has to show the door left
    /// its closed position, seconds.
    #[serde(default = "default_start")]
    pub start_seconds: u64,
    /// The camera watching the doorway. Without it (or without detection
    /// on it), Argus never closes the door.
    pub camera: Option<String>,
    /// The doorway zone in the camera picture: left, top, right, bottom,
    /// as fractions of its width and height.
    #[serde(default = "default_doorway")]
    pub doorway: [f32; 4],
    /// Labels that block a close when seen in the doorway zone.
    #[serde(default = "default_block")]
    pub block: Vec<String>,
    /// Detections less sure than this don't block.
    #[serde(default = "default_min_score")]
    pub min_score: f32,
    /// Detections older than this mean the camera check isn't available.
    #[serde(default = "default_max_age")]
    pub detect_max_age_seconds: u64,
    /// The doorway must be empty this long before closing.
    #[serde(default = "default_clear")]
    pub clear_seconds: u64,
    /// An armed close is dropped if the doorway doesn't clear in time.
    #[serde(default = "default_arm")]
    pub arm_seconds: u64,
    /// Pulse again if someone enters the doorway while it closes.
    #[serde(default = "default_true")]
    pub stop_on_intrusion: bool,
    /// Notify when it's been open this long (0: never), minutes.
    #[serde(default = "default_left_open")]
    pub left_open_minutes: u64,
    /// Then again this often while it stays open, minutes.
    #[serde(default = "default_repeat")]
    pub repeat_minutes: u64,
    /// Night hours, local time, e.g. "22:00-06:00" (empty: none). Opening
    /// by the wall button or a remote then notifies.
    #[serde(default = "default_night")]
    pub night: String,
    /// Close at this local time if it's still open, e.g. "22:00".
    pub auto_close_at: Option<String>,
    /// Close once it's been open this long with no one seen by the garage
    /// camera for as long, minutes.
    pub auto_close_empty_minutes: Option<u64>,
    /// Auto-close warns this long before it closes, minutes.
    #[serde(default = "default_warn")]
    pub auto_close_warn_minutes: u64,
}

fn default_name() -> String {
    "Garage door".into()
}
fn default_switch_property() -> String {
    "state".into()
}
fn default_on() -> Value {
    json!("ON")
}
fn default_off() -> Value {
    json!("OFF")
}
fn default_pulse_ms() -> u64 {
    600
}
fn default_sensor_property() -> String {
    "contact".into()
}
fn default_closed_value() -> Value {
    json!(true)
}
fn default_travel() -> u64 {
    15
}
fn default_start() -> u64 {
    8
}
fn default_doorway() -> [f32; 4] {
    [0.0, 0.0, 1.0, 1.0]
}
fn default_block() -> Vec<String> {
    vec!["person".into(), "animal".into()]
}
fn default_min_score() -> f32 {
    0.4
}
fn default_max_age() -> u64 {
    5
}
fn default_clear() -> u64 {
    3
}
fn default_arm() -> u64 {
    120
}
fn default_true() -> bool {
    true
}
fn default_left_open() -> u64 {
    15
}
fn default_repeat() -> u64 {
    30
}
fn default_night() -> String {
    "22:00-06:00".into()
}
fn default_warn() -> u64 {
    2
}

/// "HH:MM" as minutes after midnight.
fn parse_hm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// "HH:MM-HH:MM" as (start, end) minutes after midnight.
fn parse_span(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once('-')?;
    Some((parse_hm(a)?, parse_hm(b)?))
}

/// Whether `minute` (after midnight) is inside the span, which may wrap.
fn in_span(span: (u32, u32), minute: u32) -> bool {
    let (a, b) = span;
    if a <= b {
        (a..b).contains(&minute)
    } else {
        minute >= a || minute < b
    }
}

impl GarageConfig {
    pub fn validate(&self) -> Result<()> {
        if self.switch.trim().is_empty() || self.sensor.trim().is_empty() {
            bail!("[garage] needs switch and sensor (IEEE address or Zigbee name)");
        }
        if !(100..=5000).contains(&self.pulse_ms) {
            bail!("[garage] pulse_ms must be 100-5000");
        }
        if !(3..=120).contains(&self.travel_seconds) {
            bail!("[garage] travel_seconds must be 3-120");
        }
        if !(1..=60).contains(&self.start_seconds) {
            bail!("[garage] start_seconds must be 1-60");
        }
        let [l, t, r, b] = self.doorway;
        if !(0.0..=1.0).contains(&l)
            || !(0.0..=1.0).contains(&t)
            || !(0.0..=1.0).contains(&r)
            || !(0.0..=1.0).contains(&b)
            || l >= r
            || t >= b
        {
            bail!("[garage] doorway is [left, top, right, bottom], fractions 0-1");
        }
        if !self.night.trim().is_empty() && parse_span(&self.night).is_none() {
            bail!("[garage] night must look like \"22:00-06:00\"");
        }
        if let Some(a) = &self.auto_close_at
            && parse_hm(a).is_none()
        {
            bail!("[garage] auto_close_at must look like \"22:00\"");
        }
        if self.auto_close_empty_minutes == Some(0) {
            bail!("[garage] auto_close_empty_minutes must be at least 1");
        }
        if self.clear_seconds > 60 || self.arm_seconds < 10 || self.arm_seconds > 3600 {
            bail!("[garage] clear_seconds must be at most 60, arm_seconds 10-3600");
        }
        Ok(())
    }

    fn rules(&self) -> Rules {
        Rules {
            travel_ms: self.travel_seconds as i64 * 1000,
            start_ms: self.start_seconds as i64 * 1000,
            clear_ms: self.clear_seconds as i64 * 1000,
            arm_ms: self.arm_seconds as i64 * 1000,
            stop_on_intrusion: self.stop_on_intrusion,
            left_open_ms: self.left_open_minutes as i64 * 60_000,
            repeat_ms: (self.repeat_minutes.max(1)) as i64 * 60_000,
            night: parse_span(&self.night),
            auto_close_at: self.auto_close_at.as_deref().and_then(parse_hm),
            auto_empty_ms: self.auto_close_empty_minutes.map(|m| m as i64 * 60_000),
            warn_ms: self.auto_close_warn_minutes as i64 * 60_000,
            camera: self.camera.is_some(),
        }
    }
}

// ---------------------------------------------------------------------------
// The door, as a state machine with time passed in (so it can be tested).

/// What the door is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Closed,
    Opening,
    Open,
    Closing,
    /// No reading from the sensor (yet), or it's offline.
    Unknown,
}

/// What the camera says about the doorway right now.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Doorway {
    /// Nothing that blocks a close, since `since_ms`.
    Clear {
        since_ms: i64,
    },
    Blocked {
        label: String,
        score: f32,
    },
    /// The check can't be made (no camera, no detection, detection behind).
    Unavailable {
        reason: String,
    },
}

/// Something that went wrong, until the next command or move.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Fault {
    /// "didnt_open", "didnt_close", "stopped", "close_dropped".
    pub kind: String,
    pub message: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Moving {
    pub by: String,
    pub started_ms: i64,
    pub until_ms: i64,
}

/// A close waiting for the doorway to clear.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Armed {
    pub by: String,
    pub since_ms: i64,
    pub until_ms: i64,
    pub auto: bool,
}

/// One line of the movement log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: u64,
    pub at_ms: i64,
    /// "opened", "closed", "stopped", "didnt_open", "didnt_close",
    /// "close_dropped".
    pub what: String,
    pub by: String,
    #[serde(default)]
    pub still: bool,
}

/// What the door asks its runner to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Pulse,
    Notify {
        title: String,
        body: String,
    },
    /// Take a still for this log entry.
    Still(u64),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Open,
    Close,
    Stop,
    Cancel,
}

/// The parts of `[garage]` the door itself needs, in ms.
#[derive(Clone, Debug)]
struct Rules {
    travel_ms: i64,
    start_ms: i64,
    clear_ms: i64,
    arm_ms: i64,
    stop_on_intrusion: bool,
    left_open_ms: i64,
    repeat_ms: i64,
    night: Option<(u32, u32)>,
    auto_close_at: Option<u32>,
    auto_empty_ms: Option<i64>,
    warn_ms: i64,
    camera: bool,
}

/// What the runner knows each tick.
#[derive(Clone, Debug)]
pub struct Now {
    pub ms: i64,
    /// Minutes after local midnight.
    pub minute: u32,
    /// The local date as days since the epoch (for once-a-day things).
    pub day: i64,
    pub doorway: Doorway,
    /// When the garage camera last saw a person anywhere.
    pub person_ms: Option<i64>,
    pub switch_online: bool,
}

/// Pulses at most this often.
const PULSE_GAP_MS: i64 = 3000;
/// Device trouble is reported after it lasts this long.
const TROUBLE_MS: i64 = 10 * 60_000;
/// Log entries kept.
const LOG_KEPT: usize = 300;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Saved {
    since_ms: Option<i64>,
    snooze_until_ms: Option<i64>,
    #[serde(default)]
    log: VecDeque<LogEntry>,
    #[serde(default)]
    next_id: u64,
}

#[derive(Debug)]
pub struct Door {
    rules: Rules,
    pub phase: Phase,
    /// When the door last went from closed to not closed or back.
    pub since_ms: Option<i64>,
    /// The sensor's last word: Some(true) shut, Some(false) not shut.
    closed: Option<bool>,
    sensor_online: bool,
    pub moving: Option<Moving>,
    /// An open pulse waiting for the sensor to show the door moving.
    pending_open: Option<(String, i64)>,
    pub armed: Option<Armed>,
    pub fault: Option<Fault>,
    pub snooze_until_ms: Option<i64>,
    last_pulse_ms: i64,
    /// Who opened it (for "opened by ... at ..." and the alert text).
    opened_by: Option<String>,
    left_open_sent_ms: Option<i64>,
    /// Auto-close: the day it was warned and done (by time), when the
    /// "empty" warning went out, and whether an auto-close failed (no more
    /// tries until the door has been shut).
    auto_warned_day: Option<i64>,
    auto_done_day: Option<i64>,
    empty_warned_ms: Option<i64>,
    auto_failed: bool,
    sensor_trouble_since: Option<i64>,
    switch_trouble_since: Option<i64>,
    trouble_sent: bool,
    pub log: VecDeque<LogEntry>,
    next_id: u64,
}

fn mins(ms: i64) -> String {
    let m = (ms / 60_000).max(1);
    if m < 60 {
        format!("{m} min")
    } else {
        let (h, m) = (m / 60, m % 60);
        if m == 0 {
            format!("{h} h")
        } else {
            format!("{h} h {m} min")
        }
    }
}

impl Door {
    fn new(rules: Rules, saved: Saved) -> Door {
        Door {
            rules,
            phase: Phase::Unknown,
            since_ms: saved.since_ms,
            // Moves while Argus was down aren't guessed at.
            closed: None,
            sensor_online: false,
            moving: None,
            pending_open: None,
            armed: None,
            fault: None,
            snooze_until_ms: saved.snooze_until_ms,
            last_pulse_ms: i64::MIN / 2,
            opened_by: None,
            left_open_sent_ms: None,
            auto_warned_day: None,
            auto_done_day: None,
            empty_warned_ms: None,
            auto_failed: false,
            sensor_trouble_since: None,
            switch_trouble_since: None,
            trouble_sent: false,
            log: saved.log,
            next_id: saved.next_id.max(1),
        }
    }

    fn saved(&self) -> Saved {
        Saved {
            since_ms: self.since_ms,
            snooze_until_ms: self.snooze_until_ms,
            log: self.log.clone(),
            next_id: self.next_id,
        }
    }

    fn add_log(&mut self, at_ms: i64, what: &str, by: &str, out: &mut Vec<Effect>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.log.push_front(LogEntry {
            id,
            at_ms,
            what: what.into(),
            by: by.into(),
            still: false,
        });
        self.log.truncate(LOG_KEPT);
        if matches!(what, "opened" | "closed" | "stopped") {
            out.push(Effect::Still(id));
        }
        id
    }

    fn snoozed(&self, now: i64) -> bool {
        self.snooze_until_ms.is_some_and(|u| now < u)
    }

    /// The door is open and not moving.
    fn is_open(&self) -> bool {
        self.phase == Phase::Open
    }

    /// A new sensor reading: Some(true) shut, Some(false) not shut, None
    /// offline or unknown.
    pub fn sensor(&mut self, closed: Option<bool>, now: &Now) -> Vec<Effect> {
        let mut out = Vec::new();
        self.sensor_online = closed.is_some();
        let Some(closed) = closed else {
            if self.phase != Phase::Unknown {
                self.phase = Phase::Unknown;
                self.armed = None;
                self.moving = None;
            }
            return out;
        };
        let was = self.closed;
        self.closed = Some(closed);
        match (was, closed, self.phase) {
            // Shut. A close we asked for, or someone else's.
            (_, true, p) if p != Phase::Closed => {
                if was == Some(false) || p == Phase::Closing {
                    let by = match &self.moving {
                        Some(m) if p == Phase::Closing => m.by.clone(),
                        _ => "Wall button or remote".to_string(),
                    };
                    self.add_log(now.ms, "closed", &by, &mut out);
                    self.since_ms = Some(now.ms);
                    if matches!(
                        self.fault.as_ref().map(|f| f.kind.as_str()),
                        Some("didnt_close" | "stopped" | "close_dropped")
                    ) {
                        self.fault = None;
                    }
                } else if self.since_ms.is_none() {
                    self.since_ms = Some(now.ms);
                }
                self.phase = Phase::Closed;
                self.moving = None;
                self.armed = None;
                self.opened_by = None;
                self.left_open_sent_ms = None;
                self.empty_warned_ms = None;
                self.auto_failed = false;
            }
            // Left its closed position: it's opening.
            (Some(true), false, _) | (_, false, Phase::Closed) => {
                let by = match self.pending_open.take() {
                    Some((by, _)) => by,
                    None => "Wall button or remote".to_string(),
                };
                self.phase = Phase::Opening;
                self.since_ms = Some(now.ms);
                self.moving = Some(Moving {
                    by: by.clone(),
                    started_ms: now.ms,
                    until_ms: now.ms + self.rules.travel_ms,
                });
                if self.fault.as_ref().is_some_and(|f| f.kind == "didnt_open") {
                    self.fault = None;
                }
                self.opened_by = Some(by.clone());
                self.add_log(now.ms, "opened", &by, &mut out);
                let at_night = self.rules.night.is_some_and(|s| in_span(s, now.minute));
                if at_night && by == "Wall button or remote" {
                    out.push(Effect::Notify {
                        title: format!(
                            "Garage opened at {:02}:{:02}",
                            now.minute / 60,
                            now.minute % 60
                        ),
                        body:
                            "By the wall button or a remote, in night hours. Tap to see the camera."
                                .into(),
                    });
                }
            }
            // First reading (start-up): open, not moving.
            (None, false, _) => {
                self.phase = Phase::Open;
                if self.since_ms.is_none() {
                    self.since_ms = Some(now.ms);
                }
            }
            // Same as before; leave a moving door to finish (tick).
            (_, false, Phase::Unknown) => self.phase = Phase::Open,
            _ => {}
        }
        out
    }

    /// Why a command can't run now, or None.
    fn refuse(&self, cmd: &Command, now: &Now) -> Option<String> {
        match cmd {
            Command::Cancel => {
                return self.armed.is_none().then(|| "No close is waiting.".into());
            }
            Command::Stop => {
                if !matches!(self.phase, Phase::Opening | Phase::Closing) {
                    return Some("The door isn't moving.".into());
                }
            }
            Command::Open => match self.phase {
                Phase::Closed if self.pending_open.is_some() => {
                    return Some("Already opening.".into());
                }
                Phase::Closed => {}
                Phase::Unknown => return Some("The door sensor isn't reporting.".into()),
                _ => return Some("The door isn't closed.".into()),
            },
            Command::Close => {
                match self.phase {
                    Phase::Open => {}
                    Phase::Opening => return Some("Wait until it has finished opening.".into()),
                    Phase::Closing => return Some("Already closing.".into()),
                    Phase::Closed => return Some("The door is already closed.".into()),
                    Phase::Unknown => {
                        return Some("The door sensor isn't reporting.".into());
                    }
                }
                if !self.rules.camera {
                    return Some(
                        "No camera is set for the doorway check, so Argus won't close the door."
                            .into(),
                    );
                }
                if self.armed.is_some() {
                    return Some("A close is already waiting for the doorway.".into());
                }
            }
        }
        if !now.switch_online {
            return Some("The garage switch is offline.".into());
        }
        if !matches!(cmd, Command::Stop | Command::Close)
            && now.ms - self.last_pulse_ms < PULSE_GAP_MS
        {
            return Some("Give it a moment.".into());
        }
        None
    }

    pub fn command(&mut self, cmd: Command, by: &str, now: &Now) -> Result<Vec<Effect>, String> {
        if let Some(why) = self.refuse(&cmd, now) {
            return Err(why);
        }
        let mut out = Vec::new();
        match cmd {
            Command::Open => {
                self.fault = None;
                self.last_pulse_ms = now.ms;
                self.pending_open = Some((by.to_owned(), now.ms));
                out.push(Effect::Pulse);
            }
            Command::Close => {
                self.fault = None;
                self.armed = Some(Armed {
                    by: by.to_owned(),
                    since_ms: now.ms,
                    until_ms: now.ms + self.rules.arm_ms,
                    auto: false,
                });
                out.extend(self.try_close(now));
            }
            Command::Stop => {
                if now.ms - self.last_pulse_ms < 500 {
                    return Err("Give it a moment.".into());
                }
                self.last_pulse_ms = now.ms;
                out.push(Effect::Pulse);
                self.moving = None;
                self.pending_open = None;
                self.phase = if self.closed == Some(true) {
                    Phase::Closed
                } else {
                    Phase::Open
                };
                self.add_log(now.ms, "stopped", by, &mut out);
            }
            Command::Cancel => {
                self.armed = None;
            }
        }
        Ok(out)
    }

    /// Fires an armed close if the doorway has been clear long enough.
    fn try_close(&mut self, now: &Now) -> Vec<Effect> {
        let Some(a) = self.armed.clone() else {
            return Vec::new();
        };
        if self.phase != Phase::Open {
            self.armed = None;
            return Vec::new();
        }
        let clear = matches!(now.doorway, Doorway::Clear { since_ms }
            if now.ms - since_ms >= self.rules.clear_ms);
        if !clear || now.ms - self.last_pulse_ms < PULSE_GAP_MS {
            return Vec::new();
        }
        self.armed = None;
        self.last_pulse_ms = now.ms;
        self.phase = Phase::Closing;
        self.moving = Some(Moving {
            by: a.by,
            started_ms: now.ms,
            // A little longer than the travel time: the sensor is at the end.
            until_ms: now.ms + self.rules.travel_ms + 10_000,
        });
        vec![Effect::Pulse]
    }

    fn notify(out: &mut Vec<Effect>, title: impl Into<String>, body: impl Into<String>) {
        out.push(Effect::Notify {
            title: title.into(),
            body: body.into(),
        });
    }

    /// Time passes: moves finish or fail, armed closes fire or drop,
    /// alerts and auto-close are due.
    pub fn tick(&mut self, now: &Now) -> Vec<Effect> {
        let mut out = Vec::new();
        let t = now.ms;
        // An open pulse the door didn't answer.
        if let Some((by, at)) = self.pending_open.clone()
            && t - at >= self.rules.start_ms
        {
            self.pending_open = None;
            if self.phase == Phase::Closed {
                self.fault = Some(Fault {
                    kind: "didnt_open".into(),
                    message: "The switch was pulsed but the door didn't move.".into(),
                    at_ms: t,
                });
                self.add_log(t, "didnt_open", &by, &mut out);
                Self::notify(
                    &mut out,
                    "Garage didn't open",
                    "The switch was pulsed but the door sensor didn't change.",
                );
            }
        }
        match self.phase {
            Phase::Opening if self.moving.as_ref().is_none_or(|m| t >= m.until_ms) => {
                self.phase = Phase::Open;
                self.moving = None;
            }
            Phase::Closing => {
                let m = self.moving.clone();
                if let Doorway::Blocked { label, .. } = &now.doorway
                    && self.rules.stop_on_intrusion
                    && t - self.last_pulse_ms >= 1500
                {
                    // Someone walked in: one more pulse stops most openers.
                    self.last_pulse_ms = t;
                    self.phase = Phase::Open;
                    self.moving = None;
                    out.push(Effect::Pulse);
                    let auto = m.as_ref().is_some_and(|m| m.by == "Auto-close");
                    self.auto_failed |= auto;
                    self.fault = Some(Fault {
                        kind: "stopped".into(),
                        message: format!(
                            "Stopped: a {label} came into the doorway while it closed."
                        ),
                        at_ms: t,
                    });
                    self.add_log(
                        t,
                        "stopped",
                        &format!("Argus ({label} in the doorway)"),
                        &mut out,
                    );
                    Self::notify(
                        &mut out,
                        "Garage stopped closing",
                        format!(
                            "A {label} came into the doorway, so Argus stopped the door. Check it before closing again."
                        ),
                    );
                } else if m.as_ref().is_none_or(|m| t >= m.until_ms) {
                    let by = m.map(|m| m.by).unwrap_or_default();
                    self.phase = Phase::Open;
                    self.moving = None;
                    self.auto_failed |= by == "Auto-close";
                    self.fault = Some(Fault {
                        kind: "didnt_close".into(),
                        message: "The door was pulsed but isn't shut. Something may be in the way."
                            .into(),
                        at_ms: t,
                    });
                    self.add_log(t, "didnt_close", &by, &mut out);
                    Self::notify(
                        &mut out,
                        "Garage didn't close",
                        "It was pulsed but the sensor still says open. Something may be in the way.",
                    );
                }
            }
            _ => {}
        }
        self.auto_close(now, &mut out);
        // An armed close: fire once clear, or drop it.
        if let Some(a) = self.armed.clone() {
            if t >= a.until_ms {
                self.armed = None;
                let why = match &now.doorway {
                    Doorway::Unavailable { reason } => reason.clone(),
                    _ => "the doorway didn't clear".into(),
                };
                self.fault = Some(Fault {
                    kind: "close_dropped".into(),
                    message: format!("Didn't close: {why}."),
                    at_ms: t,
                });
                self.add_log(t, "close_dropped", &a.by, &mut out);
                if a.auto {
                    self.auto_failed = true;
                    Self::notify(
                        &mut out,
                        "Garage still open",
                        format!("Auto-close gave up: {why}."),
                    );
                }
            } else {
                out.extend(self.try_close(now));
            }
        }
        self.alerts(now, &mut out);
        self.trouble(now, &mut out);
        out
    }

    fn alerts(&mut self, now: &Now, out: &mut Vec<Effect>) {
        let t = now.ms;
        if !matches!(self.phase, Phase::Open | Phase::Opening) || self.rules.left_open_ms == 0 {
            return;
        }
        let Some(since) = self.since_ms else { return };
        let open_for = t - since;
        let due = match self.left_open_sent_ms {
            None => open_for >= self.rules.left_open_ms,
            Some(s) => t - s >= self.rules.repeat_ms,
        };
        if due && !self.snoozed(t) {
            self.left_open_sent_ms = Some(t);
            let local_since = now.minute as i64 - (open_for / 60_000);
            let m = local_since.rem_euclid(24 * 60);
            Self::notify(
                out,
                "Garage still open",
                format!(
                    "Open for {}, since {:02}:{:02}. Tap to see the camera and close it.",
                    mins(open_for),
                    m / 60,
                    m % 60
                ),
            );
        }
    }

    fn auto_close(&mut self, now: &Now, out: &mut Vec<Effect>) {
        let t = now.ms;
        if !self.is_open() || self.snoozed(t) || self.auto_failed || self.armed.is_some() {
            return;
        }
        // At a set time.
        if let Some(at) = self.rules.auto_close_at {
            let warn_min = (self.rules.warn_ms / 60_000) as u32;
            let m = now.minute;
            // Due from `at` until an hour later (so a restart doesn't skip it,
            // and a door opened at 03:00 isn't closed by the 22:00 rule).
            let after = (m + 24 * 60 - at) % (24 * 60);
            let before = (at + 24 * 60 - m) % (24 * 60);
            if before > 0 && before <= warn_min && self.auto_warned_day != Some(now.day) {
                self.auto_warned_day = Some(now.day);
                Self::notify(
                    out,
                    format!("Garage closes in {}", mins(self.rules.warn_ms)),
                    format!(
                        "Auto-close at {:02}:{:02}. Tap to keep it open.",
                        at / 60,
                        at % 60
                    ),
                );
            }
            if after < 60 && self.auto_done_day != Some(now.day) {
                self.auto_done_day = Some(now.day);
                self.arm_auto(t);
                return;
            }
        }
        // When the garage is empty.
        if let (Some(empty), Some(since)) = (self.rules.auto_empty_ms, self.since_ms) {
            let quiet = now.person_ms.is_none_or(|p| t - p >= empty);
            let can_see = !matches!(now.doorway, Doorway::Unavailable { .. });
            if t - since >= empty && quiet && can_see {
                match self.empty_warned_ms {
                    None => {
                        self.empty_warned_ms = Some(t);
                        Self::notify(
                            out,
                            format!("Garage closes in {}", mins(self.rules.warn_ms)),
                            format!(
                                "Open {} with no one in the garage. Tap to keep it open.",
                                mins(t - since)
                            ),
                        );
                    }
                    Some(w) if t - w >= self.rules.warn_ms => {
                        self.empty_warned_ms = None;
                        self.arm_auto(t);
                    }
                    Some(_) => {}
                }
            } else {
                self.empty_warned_ms = None;
            }
        }
    }

    fn arm_auto(&mut self, t: i64) {
        self.armed = Some(Armed {
            by: "Auto-close".into(),
            since_ms: t,
            until_ms: t + self.rules.arm_ms,
            auto: true,
        });
    }

    fn trouble(&mut self, now: &Now, out: &mut Vec<Effect>) {
        let t = now.ms;
        self.sensor_trouble_since = if self.sensor_online {
            None
        } else {
            self.sensor_trouble_since.or(Some(t))
        };
        self.switch_trouble_since = if now.switch_online {
            None
        } else {
            self.switch_trouble_since.or(Some(t))
        };
        let long = |s: Option<i64>| s.is_some_and(|s| t - s >= TROUBLE_MS);
        if !long(self.sensor_trouble_since) && !long(self.switch_trouble_since) {
            if self.sensor_trouble_since.is_none() && self.switch_trouble_since.is_none() {
                self.trouble_sent = false;
            }
            return;
        }
        if !self.trouble_sent {
            self.trouble_sent = true;
            let what = match (
                long(self.sensor_trouble_since),
                long(self.switch_trouble_since),
            ) {
                (true, true) => "The garage door sensor and switch are offline",
                (true, false) => "The garage door sensor is offline",
                _ => "The garage switch is offline",
            };
            Self::notify(
                out,
                "Garage device offline",
                format!("{what}. Check its battery or power, and Zigbee."),
            );
        }
    }

    pub fn snooze(&mut self, until_ms: Option<i64>) {
        self.snooze_until_ms = until_ms;
        if until_ms.is_some() {
            if self.armed.as_ref().is_some_and(|a| a.auto) {
                self.armed = None;
            }
            self.empty_warned_ms = None;
        } else {
            self.left_open_sent_ms = None;
        }
    }
}

// ---------------------------------------------------------------------------
// The runner: Zigbee, the camera's detections, notifications, stills.

/// The garage door, live.
pub struct Garage {
    cfg: GarageConfig,
    zigbee: Arc<Zigbee>,
    latest: Option<Arc<crate::detect::Latest>>,
    notifier: Option<Arc<Notifier>>,
    stills: Option<Arc<dyn crate::stills::StillSource>>,
    tz: chrono_tz::Tz,
    dir: PathBuf,
    door: Mutex<Door>,
    seen: Mutex<Seen>,
    changes: tokio::sync::watch::Sender<u64>,
}

/// What the camera has shown, between ticks.
#[derive(Default)]
struct Seen {
    clear_since_ms: Option<i64>,
    person_ms: Option<i64>,
    doorway: Option<Doorway>,
    /// The blocking detection's box, as fractions of the picture.
    blocker_box: Option<[f32; 4]>,
    /// The doorway's state at the last step, without times.
    last_key: Option<String>,
}

impl Garage {
    pub fn open(
        cfg: GarageConfig,
        zigbee: Arc<Zigbee>,
        latest: Option<Arc<crate::detect::Latest>>,
        notifier: Option<Arc<Notifier>>,
        stills: Option<Arc<dyn crate::stills::StillSource>>,
        tz: chrono_tz::Tz,
        storage_root: &Path,
    ) -> Result<Arc<Garage>> {
        cfg.validate()?;
        let dir = storage_root.join("garage");
        std::fs::create_dir_all(dir.join("stills"))
            .with_context(|| format!("creating {}", dir.display()))?;
        let saved: Saved = match std::fs::read(dir.join("state.json")) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                warn!("garage: ignoring state.json: {e}");
                Saved::default()
            }),
            Err(_) => Saved::default(),
        };
        let door = Door::new(cfg.rules(), saved);
        Ok(Arc::new(Garage {
            cfg,
            zigbee,
            latest,
            notifier,
            stills,
            tz,
            dir,
            door: Mutex::new(door),
            seen: Mutex::new(Seen::default()),
            changes: tokio::sync::watch::channel(0).0,
        }))
    }

    fn find_device(&self, key: &str) -> Option<crate::zigbee::Device> {
        self.zigbee
            .devices()
            .into_iter()
            .find(|d| d.ieee.eq_ignore_ascii_case(key) || d.name == key)
    }

    /// The sensor's reading: Some(true) shut, Some(false) not, None unknown.
    fn read_sensor(&self) -> Option<bool> {
        let d = self.find_device(&self.cfg.sensor)?;
        if d.available == Some(false) {
            return None;
        }
        let v = d.state.as_ref()?.get(&self.cfg.sensor_property)?;
        if v.is_null() {
            return None;
        }
        Some(*v == self.cfg.closed_value)
    }

    fn switch_online(&self) -> bool {
        self.find_device(&self.cfg.switch)
            .is_some_and(|d| d.available != Some(false))
    }

    /// What the camera says about the doorway, updating `seen`.
    fn look(&self, now_ms: i64) -> (Doorway, Option<i64>) {
        let mut seen = self.seen.lock().unwrap();
        let (doorway, blocker) = self.doorway_now(now_ms, &mut seen);
        match &doorway {
            Doorway::Clear { .. } => {
                let since = *seen.clear_since_ms.get_or_insert(now_ms);
                seen.doorway = Some(Doorway::Clear { since_ms: since });
            }
            d => {
                seen.clear_since_ms = None;
                seen.doorway = Some(d.clone());
            }
        }
        seen.blocker_box = blocker;
        (seen.doorway.clone().unwrap(), seen.person_ms)
    }

    fn doorway_now(&self, now_ms: i64, seen: &mut Seen) -> (Doorway, Option<[f32; 4]>) {
        let unavailable = |r: &str| {
            (
                Doorway::Unavailable {
                    reason: r.to_owned(),
                },
                None,
            )
        };
        let Some(cam) = &self.cfg.camera else {
            return unavailable("no camera is set for the doorway");
        };
        let Some(latest) = &self.latest else {
            return unavailable("detection is off");
        };
        let Some(f) = latest.get(cam) else {
            return unavailable("no detections from the garage camera yet");
        };
        let age_ms = now_ms - f.wall_us / 1000;
        if age_ms > self.cfg.detect_max_age_seconds as i64 * 1000 {
            return unavailable("detection on the garage camera is behind");
        }
        let (w, h) = (f.width.max(1) as f32, f.height.max(1) as f32);
        let [zl, zt, zr, zb] = self.cfg.doorway;
        let mut blocker: Option<(&str, f32, [f32; 4])> = None;
        for d in &f.detections {
            if d.label == "person" && d.score >= self.cfg.min_score {
                seen.person_ms = Some(f.wall_us / 1000);
            }
            if d.score < self.cfg.min_score || !self.cfg.block.iter().any(|b| b == d.label) {
                continue;
            }
            let b = [d.bbox[0] / w, d.bbox[1] / h, d.bbox[2] / w, d.bbox[3] / h];
            let overlaps = b[0] < zr && b[2] > zl && b[1] < zb && b[3] > zt;
            if overlaps && blocker.is_none_or(|(_, s, _)| d.score > s) {
                blocker = Some((d.label, d.score, b));
            }
        }
        match blocker {
            Some((label, score, b)) => (
                Doorway::Blocked {
                    label: label.to_owned(),
                    score,
                },
                Some(b),
            ),
            None => (Doorway::Clear { since_ms: now_ms }, None),
        }
    }

    fn now(&self) -> Now {
        let ms = crate::now_ms();
        let local = self
            .tz
            .timestamp_millis_opt(ms)
            .single()
            .unwrap_or_else(|| {
                self.tz
                    .timestamp_millis_opt(0)
                    .single()
                    .expect("epoch is a valid time")
            });
        let (doorway, person_ms) = self.look(ms);
        Now {
            ms,
            minute: local.hour() * 60 + local.minute(),
            day: local.date_naive().num_days_from_ce() as i64,
            doorway,
            person_ms,
            switch_online: self.switch_online(),
        }
    }

    fn save(&self, door: &Door) {
        let path = self.dir.join("state.json");
        let tmp = self.dir.join("state.json.tmp");
        let body = serde_json::to_vec(&door.saved()).unwrap_or_default();
        if let Err(e) = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &path)) {
            warn!("garage: saving state: {e}");
        }
    }

    fn bump(&self) {
        self.changes.send_modify(|n| *n += 1);
    }

    pub fn version(&self) -> u64 {
        *self.changes.borrow()
    }

    pub async fn wait_change(&self, after: u64, limit: Duration) -> u64 {
        let mut rx = self.changes.subscribe();
        let _ = tokio::time::timeout(limit, rx.wait_for(|v| *v != after)).await;
        self.version()
    }

    /// Carries out what the door asked for.
    fn run(self: &Arc<Self>, effects: Vec<Effect>) {
        for e in effects {
            match e {
                Effect::Pulse => {
                    let me = self.clone();
                    tokio::spawn(async move { me.pulse().await });
                }
                Effect::Notify { title, body } => {
                    info!(%title, "garage: notify");
                    if let Some(n) = self.notifier.clone() {
                        let note = Notification {
                            title,
                            body,
                            url: "/?garage=1".into(),
                            tag: "garage".into(),
                        };
                        tokio::spawn(async move {
                            n.send(&note, None).await;
                        });
                    }
                }
                Effect::Still(id) => {
                    let me = self.clone();
                    tokio::spawn(async move { me.still(id).await });
                }
            }
        }
    }

    async fn pulse(&self) {
        let Some(d) = self.find_device(&self.cfg.switch) else {
            warn!("garage: switch {:?} not found", self.cfg.switch);
            return;
        };
        let prop = &self.cfg.switch_property;
        info!(switch = %d.name, "garage: pulse");
        if let Err(e) = self.zigbee.set(&d.ieee, json!({ prop: self.cfg.on })) {
            warn!("garage: pulse: {e}");
            return;
        }
        if self.cfg.send_off {
            tokio::time::sleep(Duration::from_millis(self.cfg.pulse_ms)).await;
            if let Err(e) = self.zigbee.set(&d.ieee, json!({ prop: self.cfg.off })) {
                warn!("garage: pulse off: {e}");
            }
        }
    }

    /// A still from the garage camera for a log entry, a moment after the
    /// move started.
    async fn still(&self, id: u64) {
        let Some(src) = self.stills.clone() else {
            return;
        };
        tokio::time::sleep(Duration::from_secs(2)).await;
        let jpeg = match src.grab().await {
            Ok(j) => j,
            Err(e) => {
                warn!("garage: still: {e:#}");
                return;
            }
        };
        let path = self.dir.join("stills").join(format!("{id}.jpg"));
        if let Err(e) = tokio::fs::write(&path, &jpeg).await {
            warn!("garage: saving still: {e}");
            return;
        }
        let keep: std::collections::HashSet<u64> = {
            let mut door = self.door.lock().unwrap();
            if let Some(e) = door.log.iter_mut().find(|e| e.id == id) {
                e.still = true;
            }
            self.save(&door);
            door.log.iter().filter(|e| e.still).map(|e| e.id).collect()
        };
        self.bump();
        // Stills for entries no longer in the log go.
        if let Ok(mut rd) = tokio::fs::read_dir(self.dir.join("stills")).await {
            while let Ok(Some(e)) = rd.next_entry().await {
                let name = e.file_name().to_string_lossy().to_string();
                let id = name
                    .strip_suffix(".jpg")
                    .and_then(|n| n.parse::<u64>().ok());
                if id.is_some_and(|id| !keep.contains(&id)) {
                    let _ = tokio::fs::remove_file(e.path()).await;
                }
            }
        }
    }

    pub fn still_path(&self, id: u64) -> PathBuf {
        self.dir.join("stills").join(format!("{id}.jpg"))
    }

    /// One step: read the sensor, look at the doorway, let time pass.
    fn step(self: &Arc<Self>) {
        let now = self.now();
        let closed = self.read_sensor();
        let (effects, changed) = {
            let mut door = self.door.lock().unwrap();
            let before = status_key(&door);
            let mut fx = door.sensor(closed, &now);
            fx.extend(door.tick(&now));
            let after = status_key(&door);
            let changed = before != after || !fx.is_empty();
            if changed {
                self.save(&door);
            }
            (fx, changed)
        };
        let doorway_changed = {
            let mut seen = self.seen.lock().unwrap();
            let key = seen.doorway.as_ref().map(doorway_key);
            let changed = seen.last_key != key;
            seen.last_key = key;
            changed
        };
        self.run(effects);
        if changed || doorway_changed {
            self.bump();
        }
    }

    pub fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        info!(name = %me.cfg.name, camera = ?me.cfg.camera, "garage door");
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                me.step();
            }
        })
    }

    pub fn command(self: &Arc<Self>, cmd: Command, by: &str) -> Result<(), String> {
        let now = self.now();
        let r = {
            let mut door = self.door.lock().unwrap();
            let closed = self.read_sensor();
            let mut fx = door.sensor(closed, &now);
            let r = door.command(cmd.clone(), by, &now);
            if let Ok(more) = &r {
                fx.extend(more.iter().cloned());
                self.save(&door);
            }
            self.run(fx);
            r.map(|_| ())
        };
        if r.is_ok() {
            info!(?cmd, %by, "garage: command");
            self.bump();
        }
        r
    }

    pub fn snooze(&self, until_ms: Option<i64>) {
        let mut door = self.door.lock().unwrap();
        door.snooze(until_ms);
        self.save(&door);
        drop(door);
        self.bump();
    }

    /// The next local `hh:mm` after now, Unix ms.
    pub fn next_local(&self, minute: u32) -> i64 {
        let now = crate::now_ms();
        let local = self
            .tz
            .timestamp_millis_opt(now)
            .single()
            .unwrap_or_else(|| self.tz.timestamp_millis_opt(0).single().unwrap());
        let mut date = local.date_naive();
        for _ in 0..3 {
            if let Some(t) = date.and_hms_opt(minute / 60, minute % 60, 0)
                && let Some(at) = self.tz.from_local_datetime(&t).earliest()
                && at.timestamp_millis() > now
            {
                return at.timestamp_millis();
            }
            date = date.succ_opt().unwrap_or(date);
        }
        now + 12 * 3_600_000
    }

    pub fn status(&self) -> Value {
        let now = crate::now_ms();
        let door = self.door.lock().unwrap();
        let seen = self.seen.lock().unwrap();
        let doorway = seen.doorway.clone().unwrap_or(Doorway::Unavailable {
            reason: "starting".into(),
        });
        let switch_online = self.switch_online();
        let probe = Now {
            ms: now,
            minute: 0,
            day: 0,
            doorway: doorway.clone(),
            person_ms: None,
            switch_online,
        };
        let why = |c: Command| door.refuse(&c, &probe);
        let sensor = self.find_device(&self.cfg.sensor);
        let battery = sensor
            .as_ref()
            .and_then(|d| d.state.as_ref()?.get("battery")?.as_f64());
        let snooze = door.snooze_until_ms.filter(|u| *u > now);
        json!({
            "configured": true,
            "name": self.cfg.name,
            "phase": door.phase,
            "since_ms": door.since_ms,
            "moving": door.moving,
            "armed": door.armed,
            "fault": door.fault,
            "doorway": doorway,
            "doorway_box": self.cfg.doorway,
            "blocker_box": seen.blocker_box,
            "clear_ms": self.cfg.clear_seconds * 1000,
            "camera": self.cfg.camera,
            "sensor_online": sensor.as_ref().is_some_and(|d| d.available != Some(false)),
            "sensor_battery": battery,
            "switch_online": switch_online,
            "travel_ms": self.cfg.travel_seconds * 1000,
            "snooze_until_ms": snooze,
            "left_open_minutes": self.cfg.left_open_minutes,
            "night": self.cfg.night,
            "auto_close_at": self.cfg.auto_close_at,
            "auto_close_empty_minutes": self.cfg.auto_close_empty_minutes,
            "can_open": why(Command::Open).is_none(),
            "why_not_open": why(Command::Open),
            "can_close": why(Command::Close).is_none(),
            "why_not_close": why(Command::Close),
            "log": door.log.iter().take(30).collect::<Vec<_>>(),
            "now_ms": now,
        })
    }
}

/// The parts of the door's state the app shows, to tell whether a step
/// changed anything.
fn status_key(d: &Door) -> String {
    format!(
        "{:?}",
        (
            d.phase,
            d.since_ms,
            &d.moving,
            &d.armed,
            &d.fault,
            d.snooze_until_ms,
            d.log.len()
        )
    )
}

/// The doorway's state without its times.
fn doorway_key(d: &Doorway) -> String {
    match d {
        Doorway::Clear { .. } => "clear".into(),
        Doorway::Blocked { label, .. } => format!("blocked {label}"),
        Doorway::Unavailable { reason } => format!("unavailable {reason}"),
    }
}

/// "Keep open until morning" lasts until this local time.
pub const MORNING_MINUTE: u32 = 6 * 60;

pub mod http {
    use axum::Json;
    use axum::extract::{Path as UrlPath, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use serde::Deserialize;
    use serde_json::json;

    use super::Command;
    use crate::http::{AppState, DeviceId, Role};

    fn not_set_up() -> Response {
        (
            StatusCode::NOT_FOUND,
            "No garage door is set up ([garage] in argus.toml)",
        )
            .into_response()
    }

    #[derive(Deserialize)]
    pub struct StatusQuery {
        after: Option<u64>,
    }

    pub async fn status(State(st): State<AppState>, Query(q): Query<StatusQuery>) -> Response {
        let Some(g) = st.garage.clone() else {
            return Json(json!({ "configured": false })).into_response();
        };
        let version = match q.after {
            Some(after) => {
                g.wait_change(after, std::time::Duration::from_secs(25))
                    .await
            }
            None => g.version(),
        };
        let mut v = g.status();
        v["version"] = json!(version);
        Json(v).into_response()
    }

    /// Who's asking, for the log: the phone's name, or "Computer".
    fn who(st: &AppState, role: Role, device: Option<&DeviceId>) -> String {
        match (role, device) {
            (Role::Device, Some(id)) => st
                .devices
                .as_ref()
                .and_then(|d| d.list().into_iter().find(|x| x.id == id.0))
                .map(|d| d.name)
                .unwrap_or_else(|| "A phone".into()),
            _ => "Computer".into(),
        }
    }

    async fn run(
        st: AppState,
        role: Role,
        device: Option<axum::Extension<DeviceId>>,
        cmd: Command,
    ) -> Response {
        let Some(g) = st.garage.clone() else {
            return not_set_up();
        };
        let by = who(&st, role, device.as_ref().map(|d| &d.0));
        match g.command(cmd, &by) {
            Ok(()) => Json(g.status()).into_response(),
            Err(why) => (StatusCode::CONFLICT, why).into_response(),
        }
    }

    pub async fn open(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
    ) -> Response {
        run(st, role, device, Command::Open).await
    }

    pub async fn close(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
    ) -> Response {
        run(st, role, device, Command::Close).await
    }

    pub async fn stop(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
    ) -> Response {
        run(st, role, device, Command::Stop).await
    }

    pub async fn cancel(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        device: Option<axum::Extension<DeviceId>>,
    ) -> Response {
        run(st, role, device, Command::Cancel).await
    }

    #[derive(Deserialize)]
    pub struct Snooze {
        minutes: Option<u64>,
        /// "morning": until 06:00 local.
        until: Option<String>,
    }

    pub async fn snooze(State(st): State<AppState>, Json(b): Json<Snooze>) -> Response {
        let Some(g) = st.garage.clone() else {
            return not_set_up();
        };
        let until = match (b.minutes, b.until.as_deref()) {
            (Some(m), _) if (1..=24 * 60).contains(&m) => crate::now_ms() + m as i64 * 60_000,
            (None, Some("morning")) => g.next_local(super::MORNING_MINUTE),
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    "send {\"minutes\": 1-1440} or {\"until\": \"morning\"}",
                )
                    .into_response();
            }
        };
        g.snooze(Some(until));
        Json(g.status()).into_response()
    }

    pub async fn unsnooze(State(st): State<AppState>) -> Response {
        let Some(g) = st.garage.clone() else {
            return not_set_up();
        };
        g.snooze(None);
        Json(g.status()).into_response()
    }

    pub async fn still(State(st): State<AppState>, UrlPath(id): UrlPath<u64>) -> Response {
        let Some(g) = st.garage.clone() else {
            return not_set_up();
        };
        match tokio::fs::read(g.still_path(id)).await {
            Ok(b) => (
                [
                    (axum::http::header::CONTENT_TYPE, "image/jpeg"),
                    (axum::http::header::CACHE_CONTROL, "private, max-age=86400"),
                ],
                b,
            )
                .into_response(),
            Err(_) => StatusCode::NOT_FOUND.into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GarageConfig {
        toml::from_str(
            r#"
            switch = "Garage relay"
            sensor = "Garage contact"
            camera = "garage"
            "#,
        )
        .unwrap()
    }

    fn door(c: &GarageConfig) -> Door {
        c.validate().unwrap();
        Door::new(c.rules(), Saved::default())
    }

    fn at(ms: i64, doorway: Doorway) -> Now {
        Now {
            ms,
            minute: 12 * 60,
            day: 1,
            doorway,
            person_ms: None,
            switch_online: true,
        }
    }

    fn clear(ms: i64) -> Now {
        at(ms, Doorway::Clear { since_ms: 0 })
    }

    fn pulses(fx: &[Effect]) -> usize {
        fx.iter().filter(|e| **e == Effect::Pulse).count()
    }

    fn titles(fx: &[Effect]) -> Vec<String> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Notify { title, .. } => Some(title.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn defaults_and_checks() {
        let c = cfg();
        c.validate().unwrap();
        assert_eq!(c.pulse_ms, 600);
        assert_eq!(c.on, json!("ON"));
        assert_eq!(c.closed_value, json!(true));
        let mut bad = c.clone();
        bad.doorway = [0.5, 0.0, 0.4, 1.0];
        assert!(bad.validate().is_err());
        let mut bad = c.clone();
        bad.night = "late".into();
        assert!(bad.validate().is_err());
        assert!(in_span((22 * 60, 6 * 60), 23 * 60));
        assert!(in_span((22 * 60, 6 * 60), 60));
        assert!(!in_span((22 * 60, 6 * 60), 12 * 60));
    }

    #[test]
    fn open_pulses_only_when_closed() {
        let c = cfg();
        let mut d = door(&c);
        assert!(
            d.command(Command::Open, "Phone", &clear(0)).is_err(),
            "unknown"
        );
        d.sensor(Some(true), &clear(0));
        assert_eq!(d.phase, Phase::Closed);
        let fx = d
            .command(Command::Open, "Mike's iPhone", &clear(1000))
            .unwrap();
        assert_eq!(pulses(&fx), 1);
        // A second tap while waiting for the door: refused.
        assert!(
            d.command(Command::Open, "Mike's iPhone", &clear(1500))
                .is_err()
        );
        // The door leaves its closed position: opening, by the phone.
        let fx = d.sensor(Some(false), &clear(2500));
        assert_eq!(d.phase, Phase::Opening);
        assert_eq!(d.log[0].what, "opened");
        assert_eq!(d.log[0].by, "Mike's iPhone");
        assert!(fx.contains(&Effect::Still(d.log[0].id)));
        // Close isn't allowed until it has finished opening.
        assert!(d.command(Command::Close, "x", &clear(3000)).is_err());
        d.tick(&clear(2500 + 15_000));
        assert_eq!(d.phase, Phase::Open);
        // Open again: refused, it's already open.
        assert!(d.command(Command::Open, "x", &clear(20_000)).is_err());
    }

    #[test]
    fn an_open_the_door_ignores_is_reported() {
        let mut d = door(&cfg());
        d.sensor(Some(true), &clear(0));
        d.command(Command::Open, "Phone", &clear(0)).unwrap();
        let fx = d.tick(&clear(8000));
        assert_eq!(titles(&fx), ["Garage didn't open"]);
        assert_eq!(d.fault.as_ref().unwrap().kind, "didnt_open");
        assert_eq!(d.phase, Phase::Closed);
    }

    #[test]
    fn close_waits_for_a_clear_doorway() {
        let mut d = door(&cfg());
        d.sensor(Some(false), &clear(0));
        assert_eq!(d.phase, Phase::Open);
        let person = |ms| {
            at(
                ms,
                Doorway::Blocked {
                    label: "person".into(),
                    score: 0.9,
                },
            )
        };
        let fx = d.command(Command::Close, "Phone", &person(10_000)).unwrap();
        assert_eq!(pulses(&fx), 0, "armed, not fired");
        assert!(d.armed.is_some());
        assert_eq!(pulses(&d.tick(&person(11_000))), 0);
        // Clear, but not for long enough yet.
        let since = 12_000;
        assert_eq!(
            pulses(&d.tick(&at(13_000, Doorway::Clear { since_ms: since }))),
            0
        );
        let fx = d.tick(&at(15_000, Doorway::Clear { since_ms: since }));
        assert_eq!(pulses(&fx), 1);
        assert_eq!(d.phase, Phase::Closing);
        // Shut: logged as the phone's close.
        d.sensor(Some(true), &clear(25_000));
        assert_eq!(d.phase, Phase::Closed);
        assert_eq!(d.log[0].what, "closed");
        assert_eq!(d.log[0].by, "Phone");
    }

    #[test]
    fn no_camera_check_no_close() {
        let mut d = door(&cfg());
        d.sensor(Some(false), &clear(0));
        let blind = |ms| {
            at(
                ms,
                Doorway::Unavailable {
                    reason: "detection is off".into(),
                },
            )
        };
        d.command(Command::Close, "Phone", &blind(1000)).unwrap();
        assert_eq!(pulses(&d.tick(&blind(60_000))), 0);
        let fx = d.tick(&blind(1000 + 120_000));
        assert_eq!(pulses(&fx), 0);
        assert!(d.armed.is_none());
        assert_eq!(d.fault.as_ref().unwrap().kind, "close_dropped");
        assert!(
            d.fault
                .as_ref()
                .unwrap()
                .message
                .contains("detection is off")
        );

        // And with no camera set at all, close is refused outright.
        let mut c = cfg();
        c.camera = None;
        let mut d = door(&c);
        d.sensor(Some(false), &clear(0));
        assert!(d.command(Command::Close, "Phone", &clear(1000)).is_err());
    }

    #[test]
    fn someone_walking_in_stops_the_close() {
        let mut d = door(&cfg());
        d.sensor(Some(false), &clear(0));
        let fx = d
            .command(
                Command::Close,
                "Phone",
                &at(10_000, Doorway::Clear { since_ms: 0 }),
            )
            .unwrap();
        assert_eq!(pulses(&fx), 1);
        let fx = d.tick(&at(
            13_000,
            Doorway::Blocked {
                label: "person".into(),
                score: 0.8,
            },
        ));
        assert_eq!(pulses(&fx), 1, "the stop pulse");
        assert_eq!(d.phase, Phase::Open);
        assert_eq!(d.fault.as_ref().unwrap().kind, "stopped");
        assert_eq!(titles(&fx), ["Garage stopped closing"]);
    }

    #[test]
    fn a_close_that_doesnt_finish_is_reported() {
        let mut d = door(&cfg());
        d.sensor(Some(false), &clear(0));
        d.command(Command::Close, "Phone", &clear(10_000)).unwrap();
        assert_eq!(d.phase, Phase::Closing);
        let fx = d.tick(&clear(10_000 + 25_000));
        assert_eq!(titles(&fx), ["Garage didn't close"]);
        assert_eq!(d.phase, Phase::Open);
    }

    #[test]
    fn wall_button_moves_are_noticed() {
        let mut d = door(&cfg());
        d.sensor(Some(true), &clear(0));
        let mut night = clear(1000);
        night.minute = 2 * 60 + 14;
        let fx = d.sensor(Some(false), &night);
        assert_eq!(d.log[0].by, "Wall button or remote");
        assert_eq!(titles(&fx), ["Garage opened at 02:14"]);
        // By day, no notification.
        d.sensor(Some(true), &clear(30_000));
        assert_eq!(d.log[0].what, "closed");
        let fx = d.sensor(Some(false), &clear(60_000));
        assert!(titles(&fx).is_empty());
    }

    #[test]
    fn left_open_alerts_repeat_and_snooze() {
        let mut d = door(&cfg());
        d.sensor(Some(true), &clear(0));
        d.sensor(Some(false), &clear(0));
        assert!(titles(&d.tick(&clear(14 * 60_000))).is_empty());
        assert_eq!(titles(&d.tick(&clear(15 * 60_000))), ["Garage still open"]);
        assert!(titles(&d.tick(&clear(20 * 60_000))).is_empty());
        assert_eq!(titles(&d.tick(&clear(45 * 60_000))), ["Garage still open"]);
        d.snooze(Some(200 * 60_000));
        assert!(titles(&d.tick(&clear(80 * 60_000))).is_empty());
    }

    #[test]
    fn auto_close_at_a_time_warns_then_closes() {
        let mut c = cfg();
        c.auto_close_at = Some("22:00".into());
        c.left_open_minutes = 0;
        let mut d = door(&c);
        d.sensor(Some(false), &clear(0));
        let mut n = clear(1000);
        n.minute = 21 * 60 + 58;
        assert_eq!(titles(&d.tick(&n)), ["Garage closes in 2 min"]);
        assert!(titles(&d.tick(&n)).is_empty(), "once");
        let mut n = clear(121_000);
        n.minute = 22 * 60;
        let fx = d.tick(&n);
        assert_eq!(pulses(&fx), 1);
        assert_eq!(d.moving.as_ref().unwrap().by, "Auto-close");
        // Snoozed: no auto-close the next day either until it ends.
        d.sensor(Some(true), &clear(150_000));
        d.sensor(Some(false), &clear(160_000));
        d.snooze(Some(10_000_000));
        let mut n = clear(200_000);
        n.minute = 22 * 60;
        n.day = 2;
        assert_eq!(pulses(&d.tick(&n)), 0);
    }

    #[test]
    fn auto_close_when_empty() {
        let mut c = cfg();
        c.auto_close_empty_minutes = Some(10);
        c.left_open_minutes = 0;
        let mut d = door(&c);
        d.sensor(Some(false), &clear(0));
        let mut n = clear(10 * 60_000);
        n.person_ms = Some(5 * 60_000);
        assert!(
            titles(&d.tick(&n)).is_empty(),
            "someone was there 5 min ago"
        );
        let mut n = clear(16 * 60_000);
        n.person_ms = Some(5 * 60_000);
        assert_eq!(titles(&d.tick(&n)), ["Garage closes in 2 min"]);
        let mut n = clear(18 * 60_000);
        n.person_ms = Some(5 * 60_000);
        assert_eq!(pulses(&d.tick(&n)), 1);
    }

    #[test]
    fn stop_while_moving() {
        let mut d = door(&cfg());
        d.sensor(Some(true), &clear(0));
        d.command(Command::Open, "Phone", &clear(0)).unwrap();
        d.sensor(Some(false), &clear(1000));
        let fx = d.command(Command::Stop, "Phone", &clear(4000)).unwrap();
        assert_eq!(pulses(&fx), 1);
        assert_eq!(d.phase, Phase::Open);
        assert_eq!(d.log[0].what, "stopped");
        assert!(d.command(Command::Stop, "Phone", &clear(5000)).is_err());
    }

    #[test]
    fn device_trouble_is_reported_once() {
        let mut d = door(&cfg());
        d.sensor(Some(true), &clear(0));
        d.sensor(None, &clear(1000));
        assert_eq!(d.phase, Phase::Unknown);
        assert!(titles(&d.tick(&clear(2000))).is_empty());
        assert_eq!(
            titles(&d.tick(&clear(2000 + TROUBLE_MS))),
            ["Garage device offline"]
        );
        assert!(titles(&d.tick(&clear(3000 + TROUBLE_MS))).is_empty());
    }

    #[test]
    fn offline_switch_refuses() {
        let mut d = door(&cfg());
        d.sensor(Some(true), &clear(0));
        let mut n = clear(1000);
        n.switch_online = false;
        assert_eq!(
            d.command(Command::Open, "Phone", &n).unwrap_err(),
            "The garage switch is offline."
        );
    }
}
