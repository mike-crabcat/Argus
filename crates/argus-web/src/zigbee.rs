//! The Zigbee panel's data: what `GET /api/zigbee` returns, and the plain
//! formatting the panel shows (tested natively; the panel itself is in
//! `web::zigbee`).

use serde::Deserialize;
use serde_json::Value;

/// How long the Pair button opens the network for (Zigbee2MQTT's limit).
pub const PAIR_SECONDS: u32 = 254;

/// `GET /api/zigbee`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub version: u64,
    /// The server's clock, Unix ms, for the pairing countdown.
    #[serde(default)]
    pub now_ms: i64,
    pub bridge: Bridge,
    #[serde(default)]
    pub devices: Vec<Device>,
    #[serde(default)]
    pub joins: Vec<Join>,
    #[serde(default)]
    pub last_failure: Option<Failure>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Bridge {
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub permit_join: bool,
    /// When pairing ends, Unix ms (server clock).
    pub permit_join_end: Option<i64>,
    pub version: Option<String>,
    pub channel: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Device {
    pub ieee: String,
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub interview_completed: bool,
    pub power_source: Option<String>,
    pub state: Option<Value>,
    pub state_ms: Option<i64>,
    pub available: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Join {
    pub ieee: String,
    pub name: String,
    /// "joined", "interviewing", "paired", "failed" or "left".
    pub status: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub description: Option<String>,
    pub supported: Option<bool>,
    pub joined_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Failure {
    pub request: String,
    pub error: String,
    pub at_ms: i64,
}

/// How a device is doing, for its status dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Online,
    Offline,
    /// Paired but Zigbee2MQTT hasn't finished asking what it is.
    Interviewing,
    /// No availability report yet.
    Unknown,
}

impl Device {
    pub fn health(&self) -> Health {
        if !self.interview_completed {
            return Health::Interviewing;
        }
        match self.available {
            Some(true) => Health::Online,
            Some(false) => Health::Offline,
            None => Health::Unknown,
        }
    }

    /// "IKEA LED1623G12 · bulb", or what is known of it.
    pub fn what(&self) -> String {
        what(
            self.vendor.as_deref(),
            self.model.as_deref(),
            self.description.as_deref(),
            self.supported,
        )
    }

    /// Short readings from its latest state: battery, link quality and the
    /// main thing it measures or switches.
    pub fn readings(&self) -> Vec<String> {
        readings(self.state.as_ref())
    }

    /// Battery powered (it sleeps, so it can be slow to answer).
    pub fn on_battery(&self) -> bool {
        self.power_source
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("battery"))
    }
}

impl Join {
    pub fn what(&self) -> String {
        what(
            self.vendor.as_deref(),
            self.model.as_deref(),
            self.description.as_deref(),
            self.supported.unwrap_or(true),
        )
    }

    /// What the panel says about where it is in pairing.
    pub fn stage(&self) -> &'static str {
        match self.status.as_str() {
            "joined" => "Joined, waiting for interview",
            "interviewing" => "Interviewing",
            "paired" => "Paired",
            "failed" => "Interview failed; reset it and try again",
            "left" => "Left the network",
            _ => "",
        }
    }

    /// Still on its way in.
    pub fn in_progress(&self) -> bool {
        matches!(self.status.as_str(), "joined" | "interviewing")
    }
}

fn what(vendor: Option<&str>, model: Option<&str>, desc: Option<&str>, supported: bool) -> String {
    let mut head: Vec<&str> = [vendor, model].into_iter().flatten().collect();
    if head.is_empty() {
        head.push("Unknown device");
    }
    let mut s = head.join(" ");
    if let Some(d) = desc.filter(|d| !d.is_empty()) {
        s.push_str(" · ");
        s.push_str(d);
    }
    if !supported {
        s.push_str(" · not supported by Zigbee2MQTT");
    }
    s
}

/// A few readings from a device's state, most useful first.
pub fn readings(state: Option<&Value>) -> Vec<String> {
    let Some(Value::Object(o)) = state else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let num = |k: &str| o.get(k).and_then(Value::as_f64);
    if let Some(s) = o.get("state").and_then(Value::as_str) {
        out.push(s.to_ascii_lowercase());
    }
    if let Some(c) = o.get("contact").and_then(Value::as_bool) {
        out.push(if c { "closed" } else { "open" }.into());
    }
    if let Some(m) = o.get("occupancy").and_then(Value::as_bool) {
        out.push(if m { "motion" } else { "clear" }.into());
    }
    if let Some(w) = o.get("water_leak").and_then(Value::as_bool) {
        out.push(if w { "leak" } else { "dry" }.into());
    }
    if let Some(t) = num("temperature") {
        out.push(format!("{t:.1} °C"));
    }
    if let Some(h) = num("humidity") {
        out.push(format!("{h:.0}% RH"));
    }
    if let Some(p) = num("power") {
        out.push(format!("{p:.0} W"));
    }
    if let Some(b) = num("battery") {
        out.push(format!("battery {b:.0}%"));
    }
    if let Some(l) = num("linkquality") {
        out.push(format!("link {l:.0}"));
    }
    out
}

/// Seconds of pairing left, by the server's clock. `server_offset_ms` is
/// the server's clock minus ours.
pub fn pairing_left(bridge: &Bridge, now_ms: f64, server_offset_ms: f64) -> Option<u32> {
    if !bridge.permit_join {
        return None;
    }
    // Zigbee2MQTT 1.x had no end time: open, but for how long is unknown.
    let Some(end) = bridge.permit_join_end else {
        return Some(0);
    };
    let left = (end as f64 - (now_ms + server_offset_ms)) / 1000.0;
    (left > 0.0).then(|| left.ceil() as u32)
}

/// "4:14".
pub fn clock(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The same checks the server makes on a new name, so the panel can say
/// what's wrong before sending it.
pub fn name_problem(name: &str, ieee: &str, others: &[Device]) -> Option<&'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Some("Give it a name.");
    }
    if name.len() > 64 {
        return Some("At most 64 characters.");
    }
    if name.contains(['#', '+', '/']) || name.chars().any(char::is_control) {
        return Some("No / # or + in names.");
    }
    if name.eq_ignore_ascii_case("bridge") || name.starts_with("0x") {
        return Some("That name is reserved.");
    }
    if others.iter().any(|d| d.name == name && d.ieee != ieee) {
        return Some("Another device has that name.");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        serde_json::from_str(
            r#"{"version":7,"now_ms":1000000,
                "bridge":{"online":true,"permit_join":true,"permit_join_end":1060000,
                          "version":"2.6.0","coordinator":null,"channel":25},
                "devices":[{"ieee":"0xa1","name":"Front door","type":"EndDevice",
                    "model":"MCCGQ11LM","vendor":"Aqara","description":"Door and window contact sensor",
                    "supported":true,"interview_completed":true,"power_source":"Battery",
                    "exposes":[],"state":{"contact":false,"battery":90,"linkquality":120},
                    "state_ms":999000,"available":true}],
                "joins":[{"ieee":"0xb2","name":"0xb2","status":"interviewing","model":null,
                    "vendor":null,"description":null,"supported":null,
                    "joined_ms":990000,"updated_ms":995000}],
                "last_failure":null}"#,
        )
        .unwrap()
    }

    #[test]
    fn parses_the_status() {
        let s = status();
        assert_eq!(s.version, 7);
        let d = &s.devices[0];
        assert_eq!(d.health(), Health::Online);
        assert!(d.on_battery());
        assert_eq!(d.what(), "Aqara MCCGQ11LM · Door and window contact sensor");
        assert_eq!(d.readings(), ["open", "battery 90%", "link 120"]);
        let j = &s.joins[0];
        assert!(j.in_progress());
        assert_eq!(j.what(), "Unknown device");
        assert_eq!(j.stage(), "Interviewing");
        // An older server without the new fields still parses.
        let old: Status =
            serde_json::from_str(r#"{"bridge":{"online":false},"devices":[]}"#).unwrap();
        assert!(old.joins.is_empty() && !old.bridge.online);
    }

    #[test]
    fn counts_down_by_the_server_clock() {
        let s = status();
        // Our clock is 5 s behind the server's.
        let offset = 5000.0;
        assert_eq!(pairing_left(&s.bridge, 995_000.0, offset), Some(60));
        assert_eq!(pairing_left(&s.bridge, 1_054_500.0, offset), Some(1));
        assert_eq!(pairing_left(&s.bridge, 1_056_000.0, offset), None);
        let mut b = s.bridge.clone();
        b.permit_join = false;
        assert_eq!(pairing_left(&b, 0.0, 0.0), None);
        b.permit_join = true;
        b.permit_join_end = None;
        assert_eq!(pairing_left(&b, 0.0, 0.0), Some(0));
        assert_eq!(clock(254), "4:14");
        assert_eq!(clock(9), "0:09");
    }

    #[test]
    fn readings_and_health() {
        let v: Value = serde_json::from_str(
            r#"{"state":"ON","temperature":21.37,"humidity":48.6,"power":7.2,"linkquality":80}"#,
        )
        .unwrap();
        assert_eq!(
            readings(Some(&v)),
            ["on", "21.4 °C", "49% RH", "7 W", "link 80"]
        );
        assert!(readings(None).is_empty());
        let mut d = status().devices[0].clone();
        d.available = Some(false);
        assert_eq!(d.health(), Health::Offline);
        d.available = None;
        assert_eq!(d.health(), Health::Unknown);
        d.interview_completed = false;
        assert_eq!(d.health(), Health::Interviewing);
        d.vendor = None;
        d.model = None;
        d.description = None;
        d.supported = false;
        assert_eq!(d.what(), "Unknown device · not supported by Zigbee2MQTT");
    }

    #[test]
    fn checks_names_like_the_server() {
        let devs = status().devices;
        assert_eq!(name_problem("Kitchen light", "0xb2", &devs), None);
        assert_eq!(
            name_problem("Front door", "0xa1", &devs),
            None,
            "its own name"
        );
        assert!(name_problem("Front door", "0xb2", &devs).is_some());
        for bad in ["", "  ", "a/b", "x#", "bridge", "0x1234", &"a".repeat(65)] {
            assert!(name_problem(bad, "0xb2", &devs).is_some(), "{bad:?}");
        }
    }
}
