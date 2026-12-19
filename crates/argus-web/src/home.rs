//! The household and the fridge's Today screen: what `GET /api/home` and
//! `GET /api/weather` return, and the plain logic the screen draws from
//! (tested natively; the drawing is in `web::fridge`).

use serde::{Deserialize, Serialize};

/// `GET /api/home`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct HomeInfo {
    #[serde(default)]
    pub people: Vec<Person>,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub cameras: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub colour: String,
    #[serde(default)]
    pub role: String,
}

impl Person {
    /// "M" for Mike: the letter in their colour dot.
    pub fn initial(&self) -> String {
        self.name
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_default()
    }
}

/// The roles in the order the app offers them, with their labels.
pub const ROLES: &[(&str, &str)] = &[("adult", "Adult"), ("child", "Child"), ("guest", "Guest")];

pub fn role_label(role: &str) -> &'static str {
    ROLES
        .iter()
        .find(|(k, _)| *k == role)
        .map_or("Adult", |(_, l)| l)
}

/// The colour names the server accepts, as RGB that sits well on the dark
/// background (muted, one lightness).
pub const PALETTE: &[(&str, [u8; 3])] = &[
    ("blue", [0x8A, 0xB4, 0xF8]),
    ("green", [0x7F, 0xC8, 0x9A]),
    ("amber", [0xE3, 0xB5, 0x5C]),
    ("coral", [0xEF, 0x8A, 0x7A]),
    ("violet", [0xB3, 0x9D, 0xF2]),
    ("teal", [0x6C, 0xC5, 0xC8]),
    ("pink", [0xEB, 0x93, 0xC1]),
    ("slate", [0xA3, 0xAB, 0xBA]),
];

pub fn colour_rgb(name: &str) -> [u8; 3] {
    PALETTE
        .iter()
        .find(|(k, _)| *k == name)
        .map_or(PALETTE[0].1, |(_, c)| *c)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub place: Option<Place>,
    #[serde(default)]
    pub night: Night,
    #[serde(default)]
    pub doorbell: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

impl Place {
    /// "Perth, Western Australia, Australia".
    pub fn label(&self) -> String {
        match &self.region {
            Some(r) => format!("{}, {r}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Night {
    pub enabled: bool,
    pub from: String,
    pub to: String,
}

impl Default for Night {
    fn default() -> Self {
        Night {
            enabled: true,
            from: "22:00".into(),
            to: "06:00".into(),
        }
    }
}

/// "22:00" → minutes after midnight.
pub fn parse_hm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

impl Night {
    /// Whether `minute` after local midnight is in the quiet hours (the
    /// same rule as the server's).
    pub fn contains(&self, minute: u32) -> bool {
        let (Some(a), Some(b)) = (parse_hm(&self.from), parse_hm(&self.to)) else {
            return false;
        };
        if !self.enabled || a == b {
            return false;
        }
        if a < b {
            (a..b).contains(&minute)
        } else {
            minute >= a || minute < b
        }
    }
}

/// `GET /api/places`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PlaceList {
    #[serde(default)]
    pub places: Vec<Place>,
}

/// `GET /api/weather`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Weather {
    pub place: String,
    pub fetched_ms: i64,
    pub now: Now,
    #[serde(default)]
    pub hours: Vec<Hour>,
    #[serde(default)]
    pub days: Vec<Day>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Now {
    pub temp: f64,
    pub code: u8,
    #[serde(default = "yes")]
    pub is_day: bool,
    pub wind: Option<f64>,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Hour {
    pub t_ms: i64,
    pub temp: f64,
    pub code: u8,
    pub rain: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Day {
    pub t_ms: i64,
    pub code: u8,
    pub max: f64,
    pub min: f64,
    pub rain: Option<f64>,
    pub sunrise_ms: Option<i64>,
    pub sunset_ms: Option<i64>,
}

/// What the sky is doing, for the icon the screen draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sky {
    Clear,
    PartlyCloudy,
    Cloudy,
    Fog,
    Drizzle,
    Rain,
    Storm,
    Snow,
}

/// A WMO weather code as words and a [`Sky`].
pub fn condition(code: u8) -> (&'static str, Sky) {
    match code {
        0 => ("Clear", Sky::Clear),
        1 => ("Mostly clear", Sky::Clear),
        2 => ("Partly cloudy", Sky::PartlyCloudy),
        3 => ("Overcast", Sky::Cloudy),
        45 | 48 => ("Fog", Sky::Fog),
        51 | 53 | 55 | 56 | 57 => ("Drizzle", Sky::Drizzle),
        61 | 80 => ("Light rain", Sky::Rain),
        63 | 81 => ("Rain", Sky::Rain),
        65 | 82 => ("Heavy rain", Sky::Rain),
        66 | 67 => ("Freezing rain", Sky::Rain),
        71 | 73 | 75 | 77 | 85 | 86 => ("Snow", Sky::Snow),
        95 => ("Thunderstorms", Sky::Storm),
        96 | 99 => ("Storms with hail", Sky::Storm),
        _ => ("Cloudy", Sky::Cloudy),
    }
}

/// "24°" (whole degrees: the fridge is read from across the room).
pub fn deg(t: f64) -> String {
    format!("{:.0}°", t)
}

/// The rain line under today's forecast, if rain is likely enough to say:
/// "70% chance of rain".
pub fn rain_line(chance: Option<f64>) -> Option<String> {
    let c = chance?;
    (c >= 20.0).then(|| format!("{c:.0}% chance of rain"))
}

/// A doorbell event the fridge should pop up for.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DoorEvent {
    pub id: i64,
    pub camera: String,
    pub start_ms: i64,
    #[serde(default)]
    pub label: Option<String>,
    /// Who Argus thinks it is, once it has looked.
    #[serde(default)]
    pub who: Option<EventWho>,
}

/// Who an event's person is (`who` in `/api/events`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EventWho {
    pub person: Option<String>,
    /// The person's name, when Argus knew it.
    #[serde(default)]
    pub name: Option<String>,
    /// "sure", "probably" or "unknown".
    pub level: String,
    #[serde(default)]
    pub confirmed: bool,
    /// Media key of the face, if one was seen.
    #[serde(default)]
    pub face: Option<String>,
}

impl EventWho {
    /// The person, if Argus is at least fairly sure.
    pub fn named(&self) -> Option<(&str, bool)> {
        let p = self.person.as_deref()?;
        match self.level.as_str() {
            "sure" => Some((p, true)),
            "probably" => Some((p, false)),
            _ => None,
        }
    }
}

/// "Sarah is at the front door", "Probably Sarah at the front door" or
/// "Someone's at the door", for a visitor Argus may know.
pub fn visitor_title(name: Option<&str>, sure: bool) -> String {
    match (name, sure) {
        (Some(n), true) => format!("{n} is at the front door"),
        (Some(n), false) => format!("Probably {n} at the front door"),
        (None, _) => "Someone's at the door".into(),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct EventList {
    #[serde(default)]
    pub events: Vec<DoorEvent>,
}

/// How long after an event starts the fridge still pops it up.
pub const DOOR_FRESH_MS: i64 = 60_000;

/// A doorbell camera event the fridge pops up for: a person seen there,
/// or the button pressed ("ring").
pub fn is_visitor(e: &DoorEvent) -> bool {
    matches!(e.label.as_deref(), Some("person" | "ring"))
}

/// The newest visitor at the door that hasn't popped up yet: newer than
/// `seen` (the last event id shown) and started in the last
/// [`DOOR_FRESH_MS`].
pub fn new_visitor(events: &[DoorEvent], seen: Option<i64>, now_ms: i64) -> Option<&DoorEvent> {
    events
        .iter()
        .filter(|e| is_visitor(e))
        .filter(|e| seen.is_none_or(|s| e.id > s))
        .filter(|e| now_ms - e.start_ms <= DOOR_FRESH_MS)
        .max_by_key(|e| e.id)
}

/// A friendly greeting for the hour: "Good morning".
pub fn greeting(hour: u32) -> &'static str {
    match hour {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    }
}

pub const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
pub const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// "Friday 18 December" from a weekday (0 = Sunday), day and month (0 =
/// January).
pub fn long_date(weekday: u32, day: u32, month: u32) -> String {
    format!(
        "{} {day} {}",
        WEEKDAYS[weekday as usize % 7],
        MONTHS[month as usize % 12]
    )
}

/// "9 pm", "12 am" for the hourly strip.
pub fn short_hour(hour: u32) -> String {
    let h = hour % 24;
    let (n, ap) = match h {
        0 => (12, "am"),
        1..=11 => (h, "am"),
        12 => (12, "pm"),
        _ => (h - 12, "pm"),
    };
    format!("{n} {ap}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn night_hours() {
        let n = Night::default();
        assert!(n.contains(22 * 60));
        assert!(n.contains(3 * 60));
        assert!(!n.contains(6 * 60));
        assert!(!n.contains(21 * 60 + 59));
        let off = Night {
            enabled: false,
            ..Night::default()
        };
        assert!(!off.contains(23 * 60));
    }

    #[test]
    fn conditions_and_words() {
        assert_eq!(condition(0), ("Clear", Sky::Clear));
        assert_eq!(condition(63).1, Sky::Rain);
        assert_eq!(condition(95).1, Sky::Storm);
        assert_eq!(condition(200).1, Sky::Cloudy);
        assert_eq!(deg(23.6), "24°");
        assert_eq!(rain_line(Some(10.0)), None);
        assert_eq!(rain_line(Some(70.0)).as_deref(), Some("70% chance of rain"));
        assert_eq!(short_hour(0), "12 am");
        assert_eq!(short_hour(13), "1 pm");
        assert_eq!(short_hour(12), "12 pm");
        assert_eq!(long_date(5, 18, 11), "Friday 18 December");
        assert_eq!(greeting(7), "Good morning");
        assert_eq!(greeting(21), "Good evening");
    }

    #[test]
    fn visitors_pop_up_once_and_only_while_fresh() {
        let ev = |id, start_ms, label: &str| DoorEvent {
            id,
            camera: "doorbell".into(),
            start_ms,
            label: Some(label.into()),
            who: None,
        };
        let events = vec![
            ev(1, 0, "person"),
            ev(2, 50_000, "vehicle"),
            ev(3, 55_000, "person"),
        ];
        assert_eq!(new_visitor(&events, None, 60_000).map(|e| e.id), Some(3));
        let rung = [ev(1, 0, "person"), ev(4, 50_000, "ring")];
        assert_eq!(new_visitor(&rung, Some(1), 60_000).map(|e| e.id), Some(4));
        assert_eq!(new_visitor(&events, Some(3), 60_000), None);
        // Too old by now.
        assert_eq!(new_visitor(&events, None, 200_000), None);
    }

    #[test]
    fn people_and_colours() {
        let p = Person {
            id: "a".into(),
            name: "émile".into(),
            colour: "green".into(),
            role: "child".into(),
        };
        assert_eq!(p.initial(), "É");
        assert_eq!(colour_rgb("green"), [0x7F, 0xC8, 0x9A]);
        assert_eq!(colour_rgb("plaid"), PALETTE[0].1);
        assert_eq!(role_label("child"), "Child");
        assert_eq!(role_label("?"), "Adult");
    }

    #[test]
    fn parses_weather() {
        let w: Weather = serde_json::from_str(
            r#"{"place":"Perth","fetched_ms":1,"now":{"temp":27.4,"code":1,"is_day":true,"wind":12.0},
                "hours":[{"t_ms":1,"temp":26.0,"code":2,"rain":null}],
                "days":[{"t_ms":1,"code":61,"max":31.0,"min":18.0,"rain":70.0,"sunrise_ms":null,"sunset_ms":null}]}"#,
        )
        .unwrap();
        assert_eq!(w.days[0].max, 31.0);
        assert_eq!(w.hours[0].rain, None);
    }
}
