//! The garage panel's data: what `GET /api/garage` returns, and the plain
//! helpers the panel and the top bar's Garage pill use, kept here so they
//! are tested natively (the panel itself is in `web::garage`).

use serde::Deserialize;
use serde_json::Value;

/// `GET /api/garage`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Status {
    pub configured: bool,
    pub name: String,
    /// "closed", "opening", "open", "closing" or "unknown".
    pub phase: String,
    /// When the door last went from shut to not shut or back, Unix ms.
    pub since_ms: Option<f64>,
    pub moving: Option<Moving>,
    pub armed: Option<Armed>,
    pub fault: Option<Fault>,
    pub doorway: Doorway,
    /// The doorway zone, as fractions of the picture: l, t, r, b.
    pub doorway_box: Option<[f32; 4]>,
    /// What's blocking the doorway, as fractions of the picture.
    pub blocker_box: Option<[f32; 4]>,
    pub clear_ms: f64,
    pub camera: Option<String>,
    pub sensor_online: bool,
    pub sensor_battery: Option<f64>,
    pub switch_online: bool,
    pub travel_ms: f64,
    pub snooze_until_ms: Option<f64>,
    pub left_open_minutes: u64,
    pub night: String,
    pub auto_close_at: Option<String>,
    pub auto_close_empty_minutes: Option<u64>,
    pub can_open: bool,
    pub why_not_open: Option<String>,
    pub can_close: bool,
    pub why_not_close: Option<String>,
    pub log: Vec<LogEntry>,
    pub now_ms: f64,
    pub version: u64,
    /// The door test has passed, so Argus may close the door.
    pub tested: bool,
    /// The door test, while it runs (or just passed).
    pub test: Option<TestRun>,
    /// The server can set a garage door up (it has Zigbee).
    pub can_set_up: bool,
}

/// The door test, while it runs.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct TestRun {
    /// "opening", "opened", "stop_check", "answer", "answered", "closing"
    /// or "passed".
    pub stage: String,
    pub started_ms: f64,
    pub pulse_ms: f64,
    pub moved_ms: Option<f64>,
    pub travel_seconds: Option<u64>,
    pub stop_pulse_ms: Option<f64>,
    pub stop: Option<String>,
    pub reopened: bool,
    pub message: Option<String>,
}

/// `GET /api/garage/settings`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The saved settings, as the server has them (edited as JSON, so
    /// settings the app doesn't show survive).
    pub config: Option<Value>,
    pub test_result: Option<TestResult>,
    pub tested: bool,
    pub test: Option<TestRun>,
    pub changes: Vec<Change>,
    pub can_undo: bool,
    pub can_edit: bool,
    pub switches: Vec<SwitchDevice>,
    pub sensors: Vec<SensorDevice>,
    pub cameras: Vec<CameraChoice>,
    pub detection_model: bool,
    /// What a new garage starts from.
    pub defaults: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct TestResult {
    pub at_ms: f64,
    pub travel_seconds: u64,
    pub stop: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Change {
    pub at_ms: f64,
    pub what: String,
    pub by: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct SwitchDevice {
    pub ieee: String,
    pub name: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub description: Option<String>,
    pub available: Option<bool>,
    pub channels: Vec<Channel>,
}

/// One on/off setting of a switch: the whole switch or one channel.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Channel {
    pub property: String,
    pub endpoint: String,
    pub on: Value,
    pub off: Value,
    pub value: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct SensorDevice {
    pub ieee: String,
    pub name: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub available: Option<bool>,
    pub property: String,
    pub closed_value: Value,
    pub closed: Option<bool>,
    pub battery: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct CameraChoice {
    pub name: String,
    pub detecting: bool,
}

/// `GET /api/garage/detections/{camera}`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Detections {
    pub running: bool,
    pub age_ms: Option<f64>,
    pub boxes: Vec<DetBox>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct DetBox {
    pub label: String,
    pub score: f32,
    /// Left, top, right, bottom, as fractions of the picture.
    #[serde(rename = "box")]
    pub frac: [f32; 4],
}

/// A switch channel's name: "Channel 2" (Zigbee2MQTT's `l2`), the
/// endpoint's own name, or "On/off" for a one-channel switch.
pub fn channel_label(c: &Channel, index: usize, count: usize) -> String {
    if count <= 1 && c.endpoint.is_empty() {
        return "On/off".into();
    }
    let e = c.endpoint.as_str();
    if let Some(n) = e.strip_prefix('l').filter(|n| n.parse::<u32>().is_ok()) {
        return format!("Channel {n}");
    }
    if e.is_empty() {
        return format!("Channel {}", index + 1);
    }
    let mut chars = e.chars();
    chars
        .next()
        .map(|f| f.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// A setting's value, short: "ON", "OFF", "-".
pub fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "on" } else { "off" }.into(),
        Value::Null => "-".into(),
        v => v.to_string(),
    }
}

/// Whether two boxes (l, t, r, b) overlap.
pub fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

/// What the doorway check would say about these detections, for the
/// setup's live preview: the text, and whether it's good.
pub fn preview_doorway(
    d: &Detections,
    zone: [f32; 4],
    block: &[String],
    min_score: f32,
) -> (String, Option<bool>) {
    if !d.running {
        return ("Detection isn't running on this camera yet".into(), None);
    }
    if d.age_ms.is_none_or(|a| a > 5000.0) {
        return ("Waiting for detections from this camera".into(), None);
    }
    let blocker = d
        .boxes
        .iter()
        .filter(|b| b.score >= min_score && block.contains(&b.label))
        .find(|b| overlaps(b.frac, zone));
    match blocker {
        Some(b) => doorway_text(&Doorway {
            state: "blocked".into(),
            label: Some(b.label.clone()),
            ..Doorway::default()
        }),
        None => doorway_text(&Doorway {
            state: "clear".into(),
            ..Doorway::default()
        }),
    }
}

/// Which part of the doorway zone a drag moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grip {
    /// Corners and edges: (moves left, top, right, bottom).
    Edge(bool, bool, bool, bool),
    /// The whole box.
    Move,
}

/// The zone after dragging `grip` by (dx, dy) in fractions of the picture:
/// kept inside the picture and at least 5% across.
pub fn drag_zone(z: [f32; 4], grip: Grip, dx: f32, dy: f32) -> [f32; 4] {
    const MIN: f32 = 0.05;
    let [mut l, mut t, mut r, mut b] = z;
    match grip {
        Grip::Move => {
            let dx = dx.clamp(-l, 1.0 - r);
            let dy = dy.clamp(-t, 1.0 - b);
            l += dx;
            r += dx;
            t += dy;
            b += dy;
        }
        Grip::Edge(ml, mt, mr, mb) => {
            if ml {
                l = (l + dx).clamp(0.0, r - MIN);
            }
            if mr {
                r = (r + dx).clamp(l + MIN, 1.0);
            }
            if mt {
                t = (t + dy).clamp(0.0, b - MIN);
            }
            if mb {
                b = (b + dy).clamp(t + MIN, 1.0);
            }
        }
    }
    [l, t, r, b]
}

/// "22:00" is a time of day.
pub fn valid_hm(s: &str) -> bool {
    let Some((h, m)) = s.trim().split_once(':') else {
        return false;
    };
    h.len() <= 2
        && m.len() == 2
        && h.parse::<u32>().is_ok_and(|h| h < 24)
        && m.parse::<u32>().is_ok_and(|m| m < 60)
}

/// "22:00-06:00" is a span of the day.
pub fn valid_span(s: &str) -> bool {
    s.split_once('-')
        .is_some_and(|(a, b)| valid_hm(a) && valid_hm(b))
}

/// What a pulse mid-close did, in words.
pub fn stop_text(stop: &str) -> &'static str {
    match stop {
        "stopped" => "stops when pulsed",
        "reversed" => "goes back up when pulsed",
        "kept_closing" => "doesn't stop when pulsed",
        _ => "not checked",
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Moving {
    pub by: String,
    pub started_ms: f64,
    pub until_ms: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Armed {
    pub by: String,
    pub since_ms: f64,
    pub until_ms: f64,
    pub auto: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Fault {
    pub kind: String,
    pub message: String,
    pub at_ms: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Doorway {
    /// "clear", "blocked" or "unavailable".
    pub state: String,
    pub since_ms: Option<f64>,
    pub label: Option<String>,
    pub score: Option<f32>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct LogEntry {
    pub id: u64,
    pub at_ms: f64,
    pub what: String,
    pub by: String,
    pub still: bool,
}

/// How the door's state looks: the word and its tone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Shut: nothing to see.
    Calm,
    /// Open or moving.
    Open,
    /// Something went wrong.
    Fault,
    /// No reading.
    Unknown,
}

/// The big word: "Closed", "Open", "Opening…", "Closing…".
pub fn headline(s: &Status) -> &'static str {
    match s.phase.as_str() {
        "closed" => "Closed",
        "open" => "Open",
        "opening" => "Opening…",
        "closing" => "Closing…",
        _ => "Unknown",
    }
}

pub fn tone(s: &Status) -> Tone {
    if s.fault.is_some() && s.phase != "closed" {
        return Tone::Fault;
    }
    match s.phase.as_str() {
        "closed" => Tone::Calm,
        "open" | "opening" | "closing" => Tone::Open,
        _ => Tone::Unknown,
    }
}

/// "45 s", "14 min", "2 h 5 min".
pub fn duration(ms: f64) -> String {
    let s = (ms / 1000.0).max(0.0).round() as u64;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else {
        let (h, m) = (s / 3600, (s % 3600) / 60);
        if m == 0 {
            format!("{h} h")
        } else {
            format!("{h} h {m} min")
        }
    }
}

/// "14m", "2h": short, for the pill.
pub fn short_duration(ms: f64) -> String {
    let m = (ms / 60_000.0).max(0.0) as u64;
    if m < 1 {
        "now".into()
    } else if m < 60 {
        format!("{m}m")
    } else {
        format!("{}h", m / 60)
    }
}

/// The pill's state text: "closed", "open 14m", "opening", "check".
pub fn pill_text(s: &Status, now_ms: f64) -> String {
    match (tone(s), s.phase.as_str()) {
        (Tone::Fault, _) => "check".into(),
        (_, "open") => match s.since_ms {
            Some(since) if now_ms - since >= 60_000.0 => {
                format!("open {}", short_duration(now_ms - since))
            }
            _ => "open".into(),
        },
        (_, "opening") => "opening".into(),
        (_, "closing") => "closing".into(),
        (_, "closed") => "closed".into(),
        _ => "?".into(),
    }
}

/// A log entry's verb.
pub fn what_text(what: &str) -> &str {
    match what {
        "opened" => "Opened",
        "closed" => "Closed",
        "stopped" => "Stopped",
        "didnt_open" => "Didn't open",
        "didnt_close" => "Didn't close",
        "close_dropped" => "Close dropped",
        other => other,
    }
}

/// What the main button does now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Hold to open.
    Open,
    /// Hold to close (it then waits for the doorway).
    Close,
    /// Tap to stop a moving door.
    Stop,
    /// A close is waiting for the doorway: tap to cancel.
    Cancel,
    /// Nothing can be done; why.
    None(String),
}

pub fn action(s: &Status) -> Action {
    if s.armed.is_some() {
        return Action::Cancel;
    }
    match s.phase.as_str() {
        "opening" | "closing" => Action::Stop,
        "closed" if s.can_open => Action::Open,
        "closed" => Action::None(s.why_not_open.clone().unwrap_or_default()),
        "open" if s.can_close => Action::Close,
        "open" => Action::None(s.why_not_close.clone().unwrap_or_default()),
        _ => Action::None("The door sensor isn't reporting.".into()),
    }
}

/// The doorway line under the camera: the text and whether it's good
/// (Some(true)), bad (Some(false)) or unknown (None).
pub fn doorway_text(d: &Doorway) -> (String, Option<bool>) {
    match d.state.as_str() {
        "clear" => ("No one in the doorway".into(), Some(true)),
        "blocked" => {
            let what = d.label.as_deref().unwrap_or("something");
            let who = match what {
                "person" => "Someone is",
                "animal" => "An animal is",
                "vehicle" => "A vehicle is",
                _ => "Something is",
            };
            (format!("{who} in the doorway"), Some(false))
        }
        _ => (
            format!(
                "Camera check unavailable: {}",
                d.reason.as_deref().unwrap_or("no detections")
            ),
            None,
        ),
    }
}

/// How far a moving door has got, 0 to 1, by its usual travel time.
pub fn progress(m: &Moving, travel_ms: f64, now_ms: f64) -> f32 {
    (((now_ms - m.started_ms) / travel_ms.max(1.0)) as f32).clamp(0.0, 1.0)
}

/// "about 8 s left", or "taking longer than usual".
pub fn time_left(m: &Moving, travel_ms: f64, now_ms: f64) -> String {
    let left = m.started_ms + travel_ms - now_ms;
    if left < -1000.0 {
        "taking longer than usual".into()
    } else {
        format!("about {} left", duration(left.max(0.0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_helpers() {
        let st: Settings = serde_json::from_str(
            r#"{"config":null,"tested":false,"can_edit":true,
                "switches":[{"ieee":"0xr1","name":"Workshop relay","channels":[
                  {"property":"state_l1","endpoint":"l1","on":"ON","off":"OFF","value":"ON"},
                  {"property":"state_l2","endpoint":"l2","on":"ON","off":"OFF","value":"OFF"}]}],
                "sensors":[{"ieee":"0xc1","name":"Garage contact","property":"contact",
                  "closed_value":true,"closed":true,"battery":87}],
                "cameras":[{"name":"garage","detecting":true}],"detection_model":true,
                "defaults":{"name":"Garage door"}}"#,
        )
        .unwrap();
        let sw = &st.switches[0];
        assert_eq!(channel_label(&sw.channels[1], 1, 2), "Channel 2");
        assert_eq!(value_text(&sw.channels[1].value), "OFF");
        let one = Channel::default();
        assert_eq!(channel_label(&one, 0, 1), "On/off");
        let left = Channel {
            endpoint: "left".into(),
            ..Channel::default()
        };
        assert_eq!(channel_label(&left, 0, 2), "Left");
        assert_eq!(st.sensors[0].closed, Some(true));

        let d = Detections {
            running: true,
            age_ms: Some(200.0),
            boxes: vec![DetBox {
                label: "person".into(),
                score: 0.9,
                frac: [0.4, 0.2, 0.5, 0.9],
            }],
        };
        let block = vec!["person".to_string(), "animal".to_string()];
        assert_eq!(
            preview_doorway(&d, [0.2, 0.1, 0.8, 1.0], &block, 0.4).1,
            Some(false)
        );
        assert_eq!(
            preview_doorway(&d, [0.6, 0.1, 0.8, 1.0], &block, 0.4).1,
            Some(true)
        );

        let z = drag_zone(
            [0.2, 0.2, 0.8, 0.8],
            Grip::Edge(true, false, false, false),
            -0.5,
            0.0,
        );
        assert_eq!(z, [0.0, 0.2, 0.8, 0.8]);
        let z = drag_zone([0.2, 0.2, 0.8, 0.8], Grip::Move, 0.5, 0.0);
        assert!((z[2] - 1.0).abs() < 1e-6 && (z[0] - 0.4).abs() < 1e-6);
        let z = drag_zone(
            [0.2, 0.2, 0.8, 0.8],
            Grip::Edge(false, false, true, false),
            -0.9,
            0.0,
        );
        assert!((z[2] - 0.25).abs() < 1e-6);

        assert!(valid_hm("22:00") && valid_hm("6:30") && !valid_hm("24:00"));
        assert!(valid_span("22:00-06:00") && !valid_span("late"));
    }

    fn status(json: &str) -> Status {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn parses_the_server_status() {
        let s = status(
            r#"{"configured":true,"name":"Garage door","phase":"open","since_ms":1000,
                "moving":null,"armed":null,"fault":null,
                "doorway":{"state":"blocked","label":"person","score":0.9},
                "doorway_box":[0,0,1,1],"blocker_box":[0.1,0.2,0.3,0.9],
                "can_open":false,"why_not_open":"The door isn't closed.",
                "can_close":true,"log":[{"id":3,"at_ms":1000,"what":"opened","by":"Mike's iPhone","still":true}],
                "now_ms":2000,"version":7,"travel_ms":15000,"extra":"ignored"}"#,
        );
        assert_eq!(headline(&s), "Open");
        assert_eq!(tone(&s), Tone::Open);
        assert_eq!(action(&s), Action::Close);
        assert_eq!(
            doorway_text(&s.doorway),
            ("Someone is in the doorway".into(), Some(false))
        );
        assert_eq!(pill_text(&s, 1000.0 + 14.0 * 60_000.0), "open 14m");
        assert_eq!(pill_text(&s, 1000.0 + 20_000.0), "open");
        assert_eq!(what_text(&s.log[0].what), "Opened");
    }

    #[test]
    fn actions_follow_the_state() {
        let mut s = Status {
            phase: "closed".into(),
            can_open: true,
            ..Status::default()
        };
        assert_eq!(action(&s), Action::Open);
        s.can_open = false;
        s.why_not_open = Some("The garage switch is offline.".into());
        assert_eq!(
            action(&s),
            Action::None("The garage switch is offline.".into())
        );
        s.phase = "closing".into();
        assert_eq!(action(&s), Action::Stop);
        s.phase = "open".into();
        s.armed = Some(Armed::default());
        assert_eq!(action(&s), Action::Cancel);
        s.armed = None;
        s.fault = Some(Fault {
            kind: "didnt_close".into(),
            ..Fault::default()
        });
        assert_eq!(tone(&s), Tone::Fault);
        assert_eq!(pill_text(&s, 0.0), "check");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(45_000.0), "45 s");
        assert_eq!(duration(14.0 * 60_000.0), "14 min");
        assert_eq!(duration(125.0 * 60_000.0), "2 h 5 min");
        assert_eq!(short_duration(30_000.0), "now");
        assert_eq!(short_duration(3.0 * 3_600_000.0), "3h");
        let m = Moving {
            by: String::new(),
            started_ms: 0.0,
            until_ms: 10_000.0,
        };
        assert_eq!(progress(&m, 10_000.0, 5_000.0), 0.5);
        assert_eq!(progress(&m, 10_000.0, 20_000.0), 1.0);
        assert_eq!(time_left(&m, 10_000.0, 2_000.0), "about 8 s left");
        assert_eq!(
            time_left(&m, 10_000.0, 14_000.0),
            "taking longer than usual"
        );
    }

    #[test]
    fn doorway_unavailable() {
        let d = Doorway {
            state: "unavailable".into(),
            reason: Some("detection is off".into()),
            ..Doorway::default()
        };
        assert_eq!(
            doorway_text(&d),
            ("Camera check unavailable: detection is off".into(), None)
        );
    }
}
