//! Home sensors for Argus.
//!
//! * [`Reading`]: what a device last reported, in fixed units, taken from
//!   Zigbee2MQTT's state messages ([`normalise`]), so a SONOFF and an
//!   Aqara thermometer look the same to the rest of Argus;
//! * [`Freshness`]: whether a reading is recent enough to trust;
//! * [`Band`]: the comfort band that decides how the map tints a room;
//! * [`history`] (feature `store`): readings kept in SQLite, for the map's
//!   24 hour line and later rules.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(feature = "store")]
pub mod history;

/// What a device reported, in fixed units. Anything it doesn't report is
/// None.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    /// °C.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Relative humidity, %.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub humidity: Option<f64>,
    /// hPa.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure: Option<f64>,
    /// %.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery: Option<f64>,
    /// Zigbee link quality, 0 to 255.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linkquality: Option<f64>,
    /// A door or window contact: true when closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<bool>,
    /// A motion or presence sensor: true while it sees someone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupancy: Option<bool>,
    /// A leak sensor: true when wet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub water_leak: Option<bool>,
    /// A switch, plug or light: true when on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// W.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<f64>,
}

/// The values a [`Reading`] can hold, by name (as in the history and the
/// API).
pub const KINDS: &[&str] = &[
    "temperature",
    "humidity",
    "pressure",
    "battery",
    "linkquality",
    "contact",
    "occupancy",
    "water_leak",
    "on",
    "power",
];

impl Reading {
    /// One value by name ([`KINDS`]); on/off values are 1 or 0.
    pub fn get(&self, kind: &str) -> Option<f64> {
        let b = |v: Option<bool>| v.map(|b| if b { 1.0 } else { 0.0 });
        match kind {
            "temperature" => self.temperature,
            "humidity" => self.humidity,
            "pressure" => self.pressure,
            "battery" => self.battery,
            "linkquality" => self.linkquality,
            "contact" => b(self.contact),
            "occupancy" => b(self.occupancy),
            "water_leak" => b(self.water_leak),
            "on" => b(self.on),
            "power" => self.power,
            _ => None,
        }
    }

    /// Whether `kind` is an on/off value.
    pub fn is_switch(kind: &str) -> bool {
        matches!(kind, "contact" | "occupancy" | "water_leak" | "on")
    }

    pub fn is_empty(&self) -> bool {
        KINDS.iter().all(|k| self.get(k).is_none())
    }
}

/// The unit Zigbee2MQTT gives for `property` in a device's `exposes`.
fn unit_of<'a>(exposes: &'a Value, property: &str) -> Option<&'a str> {
    let list = exposes.as_array()?;
    for e in list {
        if e["property"] == property
            && let Some(u) = e["unit"].as_str()
        {
            return Some(u);
        }
        if let Some(u) = unit_of(&e["features"], property) {
            return Some(u);
        }
    }
    None
}

/// The properties a device's `exposes` lists, nested ones included.
fn properties(exposes: &Value, out: &mut Vec<String>) {
    let Some(list) = exposes.as_array() else {
        return;
    };
    for e in list {
        if let Some(p) = e["property"].as_str() {
            out.push(p.to_owned());
        }
        properties(&e["features"], out);
    }
}

/// Which [`KINDS`] a device can report, from its `exposes`, so the app
/// knows a thermometer is one before its first reading.
pub fn kinds(exposes: &Value) -> Vec<&'static str> {
    let mut props = Vec::new();
    properties(exposes, &mut props);
    KINDS
        .iter()
        .copied()
        .filter(|k| {
            let p = if *k == "on" { "state" } else { k };
            props.iter().any(|x| x == p)
        })
        .collect()
}

/// A device's state message (`{"temperature": 23.8, "humidity": 54.1,
/// ...}`) in fixed units, using the units its `exposes` gives.
pub fn normalise(exposes: &Value, state: &Value) -> Reading {
    let num = |k: &str| {
        state
            .get(k)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
    };
    let flag = |k: &str| state.get(k).and_then(Value::as_bool);
    let temperature = num("temperature").map(|t| match unit_of(exposes, "temperature") {
        Some("°F") => (t - 32.0) * 5.0 / 9.0,
        _ => t,
    });
    let pressure = num("pressure").map(|p| match unit_of(exposes, "pressure") {
        Some("kPa") => p * 10.0,
        Some("Pa") => p / 100.0,
        _ => p,
    });
    let on = match state.get("state").and_then(Value::as_str) {
        Some(s) if s.eq_ignore_ascii_case("on") => Some(true),
        Some(s) if s.eq_ignore_ascii_case("off") => Some(false),
        _ => None,
    };
    Reading {
        temperature,
        humidity: num("humidity"),
        pressure,
        battery: num("battery"),
        linkquality: num("linkquality"),
        contact: flag("contact"),
        occupancy: flag("occupancy").or_else(|| flag("presence")),
        water_leak: flag("water_leak"),
        on,
        power: num("power"),
    }
}

/// When the device says it last reported (Zigbee2MQTT's `last_seen`, with
/// `advanced.last_seen: epoch`), Unix ms.
pub fn last_seen(state: &Value) -> Option<i64> {
    state.get("last_seen")?.as_i64().filter(|t| *t > 0)
}

/// How long a reading stays trustworthy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thresholds {
    /// Older than this: stale (shown grey with its age).
    pub stale_ms: i64,
    /// Older than this: offline.
    pub offline_ms: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            stale_ms: 75 * 60 * 1000,
            offline_ms: 6 * 3600 * 1000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    Stale,
    Offline,
    /// Nothing heard yet.
    Unknown,
}

/// How fresh a reading from `updated_ms` is at `now_ms`. Zigbee2MQTT
/// saying the device is unavailable makes it offline at once.
pub fn freshness(
    updated_ms: Option<i64>,
    available: Option<bool>,
    now_ms: i64,
    t: Thresholds,
) -> Freshness {
    if available == Some(false) {
        return Freshness::Offline;
    }
    let Some(at) = updated_ms else {
        return Freshness::Unknown;
    };
    let age = now_ms - at;
    if age > t.offline_ms {
        Freshness::Offline
    } else if age > t.stale_ms {
        Freshness::Stale
    } else {
        Freshness::Fresh
    }
}

/// The comfort band: rooms inside it stay untinted on the map.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Band {
    /// Below this, °C: cold.
    pub cold_below: f64,
    /// Above this, °C: warm.
    pub warm_above: f64,
    /// Above this, °C: hot.
    pub hot_above: f64,
}

impl Default for Band {
    fn default() -> Self {
        Band {
            cold_below: 19.0,
            warm_above: 25.0,
            hot_above: 30.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tint {
    Cold,
    Warm,
    Hot,
}

impl Band {
    /// The tint for a room at `t` °C; None inside the band.
    pub fn tint(&self, t: f64) -> Option<Tint> {
        if t < self.cold_below {
            Some(Tint::Cold)
        } else if t > self.hot_above {
            Some(Tint::Hot)
        } else if t > self.warm_above {
            Some(Tint::Warm)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn aqara_exposes() -> Value {
        // Zigbee2MQTT's exposes for an Aqara WSDCGQ11LM, trimmed.
        json!([
            {"type": "numeric", "name": "battery", "property": "battery", "unit": "%"},
            {"type": "numeric", "name": "temperature", "property": "temperature", "unit": "°C"},
            {"type": "numeric", "name": "humidity", "property": "humidity", "unit": "%"},
            {"type": "numeric", "name": "pressure", "property": "pressure", "unit": "hPa"},
            {"type": "numeric", "name": "voltage", "property": "voltage", "unit": "mV"},
            {"type": "numeric", "name": "linkquality", "property": "linkquality", "unit": "lqi"}
        ])
    }

    #[test]
    fn aqara_thermometer() {
        let r = normalise(
            &aqara_exposes(),
            &json!({"temperature": 23.81, "humidity": 54.1, "pressure": 1013.2,
                    "battery": 100, "voltage": 3005, "linkquality": 120}),
        );
        assert_eq!(r.temperature, Some(23.81));
        assert_eq!(r.humidity, Some(54.1));
        assert_eq!(r.pressure, Some(1013.2));
        assert_eq!(r.battery, Some(100.0));
        assert_eq!(r.contact, None);
        assert_eq!(
            kinds(&aqara_exposes()),
            [
                "temperature",
                "humidity",
                "pressure",
                "battery",
                "linkquality"
            ]
        );
    }

    #[test]
    fn units_are_converted() {
        let ex = json!([
            {"type": "numeric", "property": "temperature", "unit": "°F"},
            {"type": "numeric", "property": "pressure", "unit": "kPa"}
        ]);
        let r = normalise(&ex, &json!({"temperature": 77.0, "pressure": 101.3}));
        assert!((r.temperature.unwrap() - 25.0).abs() < 1e-9);
        assert!((r.pressure.unwrap() - 1013.0).abs() < 1e-9);
    }

    #[test]
    fn switches_and_contacts() {
        let ex = json!([
            {"type": "switch", "features": [{"type": "binary", "property": "state"}]},
            {"type": "binary", "property": "contact"},
            {"type": "numeric", "property": "power", "unit": "W"}
        ]);
        assert_eq!(kinds(&ex), ["contact", "on", "power"]);
        let r = normalise(
            &ex,
            &json!({"state": "ON", "contact": false, "power": 12.5}),
        );
        assert_eq!(r.on, Some(true));
        assert_eq!(r.contact, Some(false));
        assert_eq!(r.get("on"), Some(1.0));
        assert_eq!(r.get("contact"), Some(0.0));
        assert_eq!(r.power, Some(12.5));
    }

    #[test]
    fn junk_is_ignored() {
        let r = normalise(
            &json!([]),
            &json!({"temperature": "warm", "state": "TOGGLE"}),
        );
        assert!(r.is_empty());
        assert_eq!(
            last_seen(&json!({"last_seen": 1765500000000i64})),
            Some(1765500000000)
        );
        assert_eq!(
            last_seen(&json!({"last_seen": "2026-12-12T05:00:00Z"})),
            None
        );
    }

    #[test]
    fn freshness_ages() {
        let t = Thresholds::default();
        let now = 10 * 3600 * 1000;
        let min = 60 * 1000;
        assert_eq!(
            freshness(Some(now - 10 * min), None, now, t),
            Freshness::Fresh
        );
        assert_eq!(
            freshness(Some(now - 80 * min), None, now, t),
            Freshness::Stale
        );
        assert_eq!(
            freshness(Some(now - 7 * 60 * min), None, now, t),
            Freshness::Offline
        );
        assert_eq!(
            freshness(Some(now), Some(false), now, t),
            Freshness::Offline
        );
        assert_eq!(freshness(None, Some(true), now, t), Freshness::Unknown);
    }

    #[test]
    fn band_tints() {
        let b = Band::default();
        assert_eq!(b.tint(18.4), Some(Tint::Cold));
        assert_eq!(b.tint(19.0), None);
        assert_eq!(b.tint(23.8), None);
        assert_eq!(b.tint(25.0), None);
        assert_eq!(b.tint(26.9), Some(Tint::Warm));
        assert_eq!(b.tint(30.0), Some(Tint::Warm));
        assert_eq!(b.tint(34.1), Some(Tint::Hot));
    }
}
