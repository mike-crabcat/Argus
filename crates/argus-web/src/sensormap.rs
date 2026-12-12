//! Sensors on the floor plan: what `GET /api/sensors` returns, and the
//! plain logic the map draws from (tested natively; the drawing is in
//! `web::plan`). A room's reading is the average of its sensors' fresh
//! readings; with none fresh, of its stale ones (shown grey with their
//! age); with none at all, the room shows a dash.

use std::collections::HashMap;

use argus_plan::{Id, Level, Point};
use argus_sensors::{Band, Freshness, Reading, Thresholds};
use serde::Deserialize;

/// `GET /api/sensors`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SensorList {
    #[serde(default)]
    pub version: u64,
    /// The server's clock, Unix ms.
    #[serde(default)]
    pub now_ms: i64,
    #[serde(default)]
    pub thresholds: Thresholds,
    #[serde(default)]
    pub band: Band,
    #[serde(default)]
    pub sensors: Vec<Sensor>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Sensor {
    pub ieee: String,
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub kinds: Vec<String>,
    pub reading: Option<Reading>,
    pub updated_ms: Option<i64>,
    pub available: Option<bool>,
    #[serde(default = "unknown")]
    pub status: Freshness,
}

fn unknown() -> Freshness {
    Freshness::Unknown
}

impl SensorList {
    pub fn get(&self, ieee: &str) -> Option<&Sensor> {
        self.sensors.iter().find(|s| s.ieee == ieee)
    }
}

impl Sensor {
    pub fn can(&self, kind: &str) -> bool {
        self.kinds.iter().any(|k| k == kind)
    }

    /// "Aqara WSDCGQ11LM".
    pub fn model_line(&self) -> String {
        match (&self.vendor, &self.model) {
            (Some(v), Some(m)) => format!("{v} {m}"),
            (None, Some(m)) => m.clone(),
            (Some(v), None) => v.clone(),
            (None, None) => self.kind.clone(),
        }
    }

    /// Its latest values in a line: "23.8° · 54% · 1013 hPa · battery 100%",
    /// "closed · battery 91%". Empty before its first report.
    pub fn summary(&self) -> String {
        let Some(r) = &self.reading else {
            return String::new();
        };
        let mut out: Vec<String> = Vec::new();
        if let Some(t) = r.temperature {
            out.push(fmt_temp(t));
        }
        if let Some(h) = r.humidity {
            out.push(format!("{h:.0}%"));
        }
        if let Some(p) = r.pressure {
            out.push(format!("{p:.0} hPa"));
        }
        if let Some(c) = r.contact {
            out.push(if c { "closed" } else { "open" }.into());
        }
        if let Some(o) = r.occupancy {
            out.push(if o { "motion" } else { "clear" }.into());
        }
        if let Some(w) = r.water_leak {
            out.push(if w { "LEAK" } else { "dry" }.into());
        }
        if let Some(on) = r.on {
            out.push(if on { "on" } else { "off" }.into());
        }
        if let Some(p) = r.power {
            out.push(format!("{p:.0} W"));
        }
        if let Some(b) = r.battery {
            out.push(format!("battery {b:.0}%"));
        }
        out.join(" · ")
    }

    /// The one value a marker shows on the map for a non-climate device:
    /// "closed", "motion", "on"...
    pub fn state_word(&self) -> Option<&'static str> {
        let r = self.reading.as_ref()?;
        if let Some(c) = r.contact {
            return Some(if c { "closed" } else { "open" });
        }
        if let Some(o) = r.occupancy {
            return Some(if o { "motion" } else { "clear" });
        }
        if let Some(w) = r.water_leak {
            return Some(if w { "leak" } else { "dry" });
        }
        r.on.map(|on| if on { "on" } else { "off" })
    }
}

/// "23.8°".
pub fn fmt_temp(t: f64) -> String {
    format!("{t:.1}°")
}

/// Which value the map shows on rooms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Temperature,
    Humidity,
}

impl Layer {
    pub fn kind(self) -> &'static str {
        match self {
            Layer::Temperature => "temperature",
            Layer::Humidity => "humidity",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Layer::Temperature => "Temperature",
            Layer::Humidity => "Humidity",
        }
    }

    /// "23.8°" or "54%".
    pub fn fmt(self, v: f64) -> String {
        match self {
            Layer::Temperature => fmt_temp(v),
            Layer::Humidity => format!("{v:.0}%"),
        }
    }
}

/// What a room shows for a layer.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomReading {
    /// The average of its sensors' readings (fresh ones, else stale); None
    /// when none has one.
    pub value: Option<f64>,
    /// The other climate value under it (humidity under temperature and
    /// the other way round), averaged the same way.
    pub second: Option<f64>,
    /// Fresh if any sensor is; else stale if any; else offline or unknown.
    pub status: Freshness,
    /// The newest reading's time, Unix ms.
    pub updated_ms: Option<i64>,
    /// The devices in the room, by IEEE address.
    pub devices: Vec<String>,
}

fn rank(f: Freshness) -> u8 {
    match f {
        Freshness::Fresh => 3,
        Freshness::Stale => 2,
        Freshness::Offline => 1,
        Freshness::Unknown => 0,
    }
}

fn avg(v: &[f64]) -> Option<f64> {
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

/// The readings for each room on `level` that holds a sensor able to
/// report `layer`, by room id.
pub fn room_readings(level: &Level, list: &SensorList, layer: Layer) -> HashMap<Id, RoomReading> {
    let other = match layer {
        Layer::Temperature => "humidity",
        Layer::Humidity => "temperature",
    };
    let mut by_room: HashMap<Id, Vec<&Sensor>> = HashMap::new();
    for p in &level.sensors {
        let Some(s) = list.get(&p.device) else {
            continue;
        };
        if !s.can(layer.kind()) {
            continue;
        }
        if let Some(r) = level.room_at(p.at) {
            by_room.entry(r.id).or_default().push(s);
        }
    }
    by_room
        .into_iter()
        .map(|(room, sensors)| {
            let best = sensors.iter().map(|s| s.status).max_by_key(|f| rank(*f));
            let status = best.unwrap_or(Freshness::Unknown);
            // Readings only from the freshest sensors that have one.
            let usable: Vec<&&Sensor> = sensors
                .iter()
                .filter(|s| {
                    s.status == status && matches!(s.status, Freshness::Fresh | Freshness::Stale)
                })
                .collect();
            let vals = |k: &str| -> Vec<f64> {
                usable
                    .iter()
                    .filter_map(|s| s.reading.as_ref()?.get(k))
                    .collect()
            };
            let rr = RoomReading {
                value: avg(&vals(layer.kind())),
                second: avg(&vals(other)),
                status,
                updated_ms: sensors.iter().filter_map(|s| s.updated_ms).max(),
                devices: sensors.iter().map(|s| s.ieee.clone()).collect(),
            };
            (room, rr)
        })
        .collect()
}

/// Sensors on `level` outside every room (a patio, the garden): (where,
/// the device).
pub fn outdoor<'a>(level: &'a Level, list: &'a SensorList) -> Vec<(Point, &'a Sensor)> {
    level
        .sensors
        .iter()
        .filter(|p| level.room_at(p.at).is_none())
        .filter_map(|p| Some((p.at, list.get(&p.device)?)))
        .collect()
}

/// Devices not on any level of the plan yet, in the list's order.
pub fn unplaced<'a>(plan: &argus_plan::Plan, list: &'a SensorList) -> Vec<&'a Sensor> {
    list.sensors
        .iter()
        .filter(|s| plan.sensor_of(&s.ieee).is_none())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use argus_plan::fixture::demo_house;
    use argus_plan::{Command, pt};

    fn list() -> SensorList {
        serde_json::from_value(serde_json::json!({
            "version": 3,
            "now_ms": 1000,
            "thresholds": {"stale_ms": 4500000, "offline_ms": 21600000},
            "band": {"cold_below": 19.0, "warm_above": 25.0, "hot_above": 30.0},
            "sensors": [
                {"ieee": "a", "name": "Mikes Office Temp", "type": "EndDevice",
                 "model": "WSDCGQ11LM", "vendor": "Aqara",
                 "kinds": ["temperature", "humidity", "pressure", "battery"],
                 "reading": {"temperature": 23.8, "humidity": 54.0, "pressure": 1013.2, "battery": 100.0},
                 "updated_ms": 900, "available": true, "status": "fresh"},
                {"ieee": "b", "name": "Office 2", "kinds": ["temperature"],
                 "reading": {"temperature": 24.2}, "updated_ms": 800, "status": "fresh"},
                {"ieee": "c", "name": "Old one", "kinds": ["temperature"],
                 "reading": {"temperature": 30.0}, "updated_ms": 1, "status": "stale"},
                {"ieee": "d", "name": "Front door", "kinds": ["contact", "battery"],
                 "reading": {"contact": true, "battery": 91.0}, "status": "fresh"},
                {"ieee": "e", "name": "Patio", "kinds": ["temperature"],
                 "reading": {"temperature": 34.1}, "status": "fresh"},
                {"ieee": "f", "name": "New", "kinds": ["temperature"], "status": "unknown"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn summaries() {
        let l = list();
        assert_eq!(
            l.get("a").unwrap().summary(),
            "23.8° · 54% · 1013 hPa · battery 100%"
        );
        assert_eq!(l.get("d").unwrap().summary(), "closed · battery 91%");
        assert_eq!(l.get("d").unwrap().state_word(), Some("closed"));
        assert_eq!(l.get("f").unwrap().summary(), "");
        assert_eq!(l.get("a").unwrap().model_line(), "Aqara WSDCGQ11LM");
    }

    #[test]
    fn rooms_average_their_freshest_sensors() {
        let mut p = demo_house();
        let lv = p.levels[0].id;
        let rooms = p.levels[0].rooms.clone();
        let (r0, r1) = (&rooms[0], &rooms[1]);
        let place = |d: &str, at| Command::PlaceSensor {
            level: lv,
            id: None,
            device: d.into(),
            at,
            label: None,
        };
        p.apply(&place("a", r0.at)).unwrap();
        p.apply(&place("b", r0.at + pt(100.0, 0.0))).unwrap();
        p.apply(&place("c", r0.at + pt(0.0, 100.0))).unwrap();
        p.apply(&place("f", r1.at)).unwrap();
        p.apply(&place("d", r1.at + pt(50.0, 0.0))).unwrap();
        p.apply(&place("e", pt(-1e6, 0.0))).unwrap();
        let l = list();
        let rr = room_readings(&p.levels[0], &l, Layer::Temperature);
        let office = &rr[&r0.id];
        assert_eq!(office.status, Freshness::Fresh);
        // a and b (fresh), not c (stale).
        assert!((office.value.unwrap() - 24.0).abs() < 1e-9);
        assert_eq!(office.second, Some(54.0));
        assert_eq!(office.updated_ms, Some(900));
        assert_eq!(office.devices.len(), 3);
        // A room with only a sensor that hasn't reported: a dash. The door
        // contact doesn't count.
        let other = &rr[&r1.id];
        assert_eq!(other.value, None);
        assert_eq!(other.status, Freshness::Unknown);
        assert_eq!(other.devices, ["f"]);
        // Humidity: only the room whose sensor reports it.
        let hum = room_readings(&p.levels[0], &l, Layer::Humidity);
        assert_eq!(hum.len(), 1);
        assert_eq!(hum[&r0.id].value, Some(54.0));
        assert_eq!(hum[&r0.id].second, Some(23.8));
        // Outdoors and unplaced.
        let out = outdoor(&p.levels[0], &l);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1.ieee, "e");
        assert!(unplaced(&p, &l).is_empty());
    }

    #[test]
    fn stale_only_rooms_use_stale_readings() {
        let mut p = demo_house();
        let lv = p.levels[0].id;
        let r0 = p.levels[0].rooms[0].clone();
        p.apply(&Command::PlaceSensor {
            level: lv,
            id: None,
            device: "c".into(),
            at: r0.at,
            label: None,
        })
        .unwrap();
        let rr = room_readings(&p.levels[0], &list(), Layer::Temperature);
        assert_eq!(rr[&r0.id].status, Freshness::Stale);
        assert_eq!(rr[&r0.id].value, Some(30.0));
        assert_eq!(unplaced(&p, &list()).len(), 5);
    }
}
