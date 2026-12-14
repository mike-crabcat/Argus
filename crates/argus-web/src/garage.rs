//! The garage panel's data: what `GET /api/garage` returns, and the plain
//! helpers the panel and the top bar's Garage pill use, kept here so they
//! are tested natively (the panel itself is in `web::garage`).

use serde::Deserialize;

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
