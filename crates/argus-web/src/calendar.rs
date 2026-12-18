//! The family calendar: what `GET /api/calendar` and
//! `GET /api/calendar/events` return, and the plain logic the Today card
//! and the Calendar panel draw from (tested natively; the drawing is in
//! `web::fridge` and `web::plans`).

use serde::Deserialize;

/// `GET /api/calendar`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CalStatus {
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub calendars: Vec<CalInfo>,
    #[serde(default)]
    pub synced_ms: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CalInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub person: Option<String>,
    #[serde(default)]
    pub can_write: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Event {
    pub calendar: String,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub start_day: Option<String>,
    #[serde(default)]
    pub end_day: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    #[serde(default)]
    pub person: Option<String>,
}

/// `GET /api/calendar/events`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct EventList {
    #[serde(default)]
    pub events: Vec<Event>,
}

/// A local day as "2026-12-18", the way all-day events name days.
pub fn day_key(year: i32, month0: u32, day: u32) -> String {
    format!("{year:04}-{:02}-{day:02}", month0 + 1)
}

impl Event {
    /// Whether an all-day event covers the local day `key`
    /// ("2026-12-18"; ISO dates sort as text).
    pub fn covers_day(&self, key: &str) -> bool {
        match (&self.start_day, &self.end_day) {
            (Some(a), Some(b)) => a.as_str() <= key && key < b.as_str(),
            (Some(a), None) => a == key,
            _ => false,
        }
    }
}

/// "4:30 pm", "9 am", "12 pm".
pub fn clock12(h: u32, m: u32) -> String {
    let (h12, ap) = match h {
        0 => (12, "am"),
        1..=11 => (h, "am"),
        12 => (12, "pm"),
        _ => (h - 12, "pm"),
    };
    if m == 0 {
        format!("{h12} {ap}")
    } else {
        format!("{h12}:{m:02} {ap}")
    }
}

/// "4:30 – 5:15 pm", or "11 am – 1 pm" across noon.
pub fn span(a: (u32, u32), b: (u32, u32)) -> String {
    let (sa, sb) = (clock12(a.0, a.1), clock12(b.0, b.1));
    let same_half = (a.0 < 12) == (b.0 < 12);
    if same_half {
        let short = sa.trim_end_matches(" am").trim_end_matches(" pm");
        format!("{short} – {sb}")
    } else {
        format!("{sa} – {sb}")
    }
}

/// Reads a time typed on the fridge: "4:30pm", "4.30 pm", "16:30", "9am",
/// "9". A bare 1 to 6 is taken as afternoon (nobody books 3 am).
pub fn parse_clock(s: &str) -> Option<(u32, u32)> {
    let t = s.trim().to_lowercase().replace(' ', "");
    let (num, half) = if let Some(n) = t.strip_suffix("am") {
        (n, Some(false))
    } else if let Some(n) = t.strip_suffix("pm") {
        (n, Some(true))
    } else {
        (t.as_str(), None)
    };
    let (h, m) = match num.split_once([':', '.']) {
        Some((h, m)) if m.len() == 2 => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        Some(_) => return None,
        None => (num.parse::<u32>().ok()?, 0),
    };
    if m >= 60 {
        return None;
    }
    let h = match half {
        Some(pm) => {
            if !(1..=12).contains(&h) {
                return None;
            }
            match (h, pm) {
                (12, false) => 0,
                (12, true) => 12,
                (h, true) => h + 12,
                (h, false) => h,
            }
        }
        None if (1..=6).contains(&h) && !num.contains([':', '.']) => h + 12,
        None if h < 24 => h,
        None => return None,
    };
    Some((h, m))
}

/// How long a new event lasts, as offered on the fridge: (label, minutes).
pub const LENGTHS: &[(&str, i64)] = &[
    ("30 min", 30),
    ("1 hour", 60),
    ("2 hours", 120),
    ("3 hours", 180),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_like_people_say_them() {
        assert_eq!(clock12(16, 30), "4:30 pm");
        assert_eq!(clock12(0, 0), "12 am");
        assert_eq!(clock12(12, 0), "12 pm");
        assert_eq!(span((16, 30), (17, 15)), "4:30 – 5:15 pm");
        assert_eq!(span((11, 0), (13, 0)), "11 am – 1 pm");
    }

    #[test]
    fn typed_times() {
        assert_eq!(parse_clock("4:30pm"), Some((16, 30)));
        assert_eq!(parse_clock("4.30 PM"), Some((16, 30)));
        assert_eq!(parse_clock("16:30"), Some((16, 30)));
        assert_eq!(parse_clock("9am"), Some((9, 0)));
        assert_eq!(parse_clock("12am"), Some((0, 0)));
        assert_eq!(parse_clock("12 pm"), Some((12, 0)));
        assert_eq!(parse_clock("3"), Some((15, 0)));
        assert_eq!(parse_clock("9"), Some((9, 0)));
        assert_eq!(parse_clock("8:00"), Some((8, 0)));
        assert_eq!(parse_clock("13pm"), None);
        assert_eq!(parse_clock("9:7"), None);
        assert_eq!(parse_clock("soon"), None);
    }

    #[test]
    fn all_day_events_cover_their_days() {
        let e = Event {
            calendar: "c".into(),
            id: "1".into(),
            title: "Camp".into(),
            location: None,
            all_day: true,
            start_day: Some("2026-12-30".into()),
            end_day: Some("2027-01-02".into()),
            start_ms: 0,
            end_ms: 0,
            person: None,
        };
        assert!(e.covers_day(&day_key(2026, 11, 31)));
        assert!(e.covers_day("2027-01-01"));
        assert!(!e.covers_day("2027-01-02"));
        assert!(!e.covers_day("2026-12-29"));
    }
}
