//! The forecast for the fridge screen, from [Open-Meteo](https://open-meteo.com)
//! (free, no key). Only the house's rounded position is sent.
//!
//! [`Client::forecast`] asks for the current conditions, the next hours
//! and five days, in the place's own time zone, and turns them into the
//! small [`Weather`] the app draws. [`Client::places`] looks a place up by
//! name, for setting where the house is.

use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";
pub const GEOCODE_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";
/// Hours ahead the app shows.
const HOURS: usize = 12;

/// Where the house is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// "Perth".
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    /// "Western Australia, Australia", to tell namesakes apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

impl Place {
    pub fn check(&self) -> Result<()> {
        anyhow::ensure!(!self.name.trim().is_empty(), "a place needs a name");
        anyhow::ensure!(
            (-90.0..=90.0).contains(&self.latitude) && (-180.0..=180.0).contains(&self.longitude),
            "latitude or longitude out of range"
        );
        Ok(())
    }
}

/// What the app shows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Weather {
    pub place: String,
    pub fetched_ms: i64,
    pub now: Now,
    /// From the current hour on.
    pub hours: Vec<Hour>,
    /// Today first.
    pub days: Vec<Day>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Now {
    /// °C.
    pub temp: f64,
    /// WMO weather code (see `argus_web::home::condition`).
    pub code: u8,
    pub is_day: bool,
    /// km/h.
    pub wind: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hour {
    /// Unix ms at the start of the hour.
    pub t_ms: i64,
    pub temp: f64,
    pub code: u8,
    /// Chance of rain, %.
    pub rain: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Day {
    /// Unix ms at local midnight.
    pub t_ms: i64,
    pub code: u8,
    pub max: f64,
    pub min: f64,
    pub rain: Option<f64>,
    pub sunrise_ms: Option<i64>,
    pub sunset_ms: Option<i64>,
}

/// Open-Meteo's reply, with `timeformat=unixtime`.
#[derive(Deserialize)]
struct Raw {
    current: RawCurrent,
    hourly: RawHourly,
    daily: RawDaily,
}

#[derive(Deserialize)]
struct RawCurrent {
    temperature_2m: f64,
    weather_code: u8,
    #[serde(default)]
    is_day: Option<u8>,
    #[serde(default)]
    wind_speed_10m: Option<f64>,
}

#[derive(Deserialize)]
struct RawHourly {
    time: Vec<i64>,
    temperature_2m: Vec<Option<f64>>,
    weather_code: Vec<Option<u8>>,
    #[serde(default)]
    precipitation_probability: Vec<Option<f64>>,
}

#[derive(Deserialize)]
struct RawDaily {
    time: Vec<i64>,
    weather_code: Vec<Option<u8>>,
    temperature_2m_max: Vec<Option<f64>>,
    temperature_2m_min: Vec<Option<f64>>,
    #[serde(default)]
    precipitation_probability_max: Vec<Option<f64>>,
    #[serde(default)]
    sunrise: Vec<Option<i64>>,
    #[serde(default)]
    sunset: Vec<Option<i64>>,
}

/// Turns Open-Meteo's reply into [`Weather`], keeping the hours from the
/// one `now_ms` falls in.
pub fn parse_forecast(body: &[u8], place: &str, now_ms: i64) -> Result<Weather> {
    let raw: Raw = serde_json::from_slice(body).context("reading the forecast")?;
    let at = |v: &Vec<Option<f64>>, i: usize| v.get(i).copied().flatten();
    let hour_now = now_ms / 3_600_000 * 3_600_000;
    let hours = raw
        .hourly
        .time
        .iter()
        .enumerate()
        .filter(|(_, t)| **t * 1000 >= hour_now)
        .filter_map(|(i, t)| {
            Some(Hour {
                t_ms: t * 1000,
                temp: at(&raw.hourly.temperature_2m, i)?,
                code: raw.hourly.weather_code.get(i).copied().flatten()?,
                rain: at(&raw.hourly.precipitation_probability, i),
            })
        })
        .take(HOURS)
        .collect();
    let days = raw
        .daily
        .time
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            Some(Day {
                t_ms: t * 1000,
                code: raw.daily.weather_code.get(i).copied().flatten()?,
                max: at(&raw.daily.temperature_2m_max, i)?,
                min: at(&raw.daily.temperature_2m_min, i)?,
                rain: at(&raw.daily.precipitation_probability_max, i),
                sunrise_ms: raw
                    .daily
                    .sunrise
                    .get(i)
                    .copied()
                    .flatten()
                    .map(|s| s * 1000),
                sunset_ms: raw.daily.sunset.get(i).copied().flatten().map(|s| s * 1000),
            })
        })
        .collect();
    Ok(Weather {
        place: place.to_owned(),
        fetched_ms: now_ms,
        now: Now {
            temp: raw.current.temperature_2m,
            code: raw.current.weather_code,
            is_day: raw.current.is_day != Some(0),
            wind: raw.current.wind_speed_10m,
        },
        hours,
        days,
    })
}

#[derive(Deserialize)]
struct RawPlaces {
    #[serde(default)]
    results: Vec<RawPlace>,
}

#[derive(Deserialize)]
struct RawPlace {
    name: String,
    latitude: f64,
    longitude: f64,
    #[serde(default)]
    admin1: Option<String>,
    /// The council or county.
    #[serde(default)]
    admin2: Option<String>,
    #[serde(default)]
    country: Option<String>,
    /// GeoNames' kind of place: "PPL…" for towns and suburbs, "MT" for a
    /// mountain.
    #[serde(default)]
    feature_code: Option<String>,
}

impl RawPlace {
    /// Somewhere people live, not a hill, park or airfield of the same name
    /// (nor a town that is gone).
    fn is_town(&self) -> bool {
        self.feature_code.as_deref().is_none_or(|c| {
            c.starts_with("PPL") && !matches!(c, "PPLH" | "PPLQ" | "PPLW" | "PPLCH")
        })
    }
}

/// The towns and suburbs in the geocoder's reply. Ones that would read the
/// same ("Mount Lawley, Western Australia, Australia") get their council
/// too, so the right one can be picked.
pub fn parse_places(body: &[u8]) -> Result<Vec<Place>> {
    let raw: RawPlaces = serde_json::from_slice(body).context("reading places")?;
    let towns: Vec<RawPlace> = raw.results.into_iter().filter(RawPlace::is_town).collect();
    let twin: Vec<bool> = towns
        .iter()
        .map(|p| {
            let same =
                |q: &&RawPlace| q.name == p.name && q.admin1 == p.admin1 && q.country == p.country;
            towns.iter().filter(same).count() > 1
        })
        .collect();
    Ok(towns
        .into_iter()
        .zip(twin)
        .map(|(p, twin)| {
            let region = [p.admin2.filter(|_| twin), p.admin1, p.country]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            Place {
                name: p.name,
                latitude: p.latitude,
                longitude: p.longitude,
                region: (!region.is_empty()).then_some(region),
            }
        })
        .collect())
}

/// Talks to Open-Meteo (or, in tests, whatever the URLs point at).
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    forecast_url: String,
    geocode_url: String,
}

impl Default for Client {
    fn default() -> Self {
        Client::new(FORECAST_URL, GEOCODE_URL)
    }
}

impl Client {
    pub fn new(forecast_url: &str, geocode_url: &str) -> Self {
        Client {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .user_agent("argus")
                .build()
                .expect("an HTTP client"),
            forecast_url: forecast_url.to_owned(),
            geocode_url: geocode_url.to_owned(),
        }
    }

    async fn get(&self, url: url::Url) -> Result<bytes::Bytes> {
        let resp = self.http.get(url).send().await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        anyhow::ensure!(
            status.is_success(),
            "Open-Meteo said {status}: {}",
            String::from_utf8_lossy(&body[..body.len().min(200)])
        );
        Ok(body)
    }

    pub async fn forecast(&self, place: &Place, now_ms: i64) -> Result<Weather> {
        let mut url = url::Url::parse(&self.forecast_url)?;
        url.query_pairs_mut()
            // Two decimals is about a kilometre: enough for the weather.
            .append_pair("latitude", &format!("{:.2}", place.latitude))
            .append_pair("longitude", &format!("{:.2}", place.longitude))
            .append_pair(
                "current",
                "temperature_2m,weather_code,is_day,wind_speed_10m",
            )
            .append_pair(
                "hourly",
                "temperature_2m,weather_code,precipitation_probability",
            )
            .append_pair(
                "daily",
                "weather_code,temperature_2m_max,temperature_2m_min,\
                 precipitation_probability_max,sunrise,sunset",
            )
            .append_pair("timezone", "auto")
            .append_pair("timeformat", "unixtime")
            .append_pair("forecast_days", "5");
        let body = self.get(url).await.context("fetching the forecast")?;
        parse_forecast(&body, &place.name, now_ms)
    }

    pub async fn places(&self, q: &str) -> Result<Vec<Place>> {
        let mut url = url::Url::parse(&self.geocode_url)?;
        url.query_pairs_mut()
            .append_pair("name", q.trim())
            // Room for the ones that aren't towns.
            .append_pair("count", "15")
            .append_pair("language", "en")
            .append_pair("format", "json");
        let body = self.get(url).await.context("looking up the place")?;
        parse_places(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORECAST: &str = r#"{
      "latitude": -31.95, "longitude": 115.86, "utc_offset_seconds": 28800,
      "current": {"time": 1766055600, "interval": 900, "temperature_2m": 27.4,
                  "weather_code": 1, "is_day": 1, "wind_speed_10m": 18.2},
      "hourly": {
        "time": [1766052000, 1766055600, 1766059200, 1766062800],
        "temperature_2m": [26.0, 27.0, 28.1, null],
        "weather_code": [0, 1, 2, 3],
        "precipitation_probability": [0, 5, null, 20]
      },
      "daily": {
        "time": [1765987200, 1766073600],
        "weather_code": [1, 61],
        "temperature_2m_max": [31.2, 24.0],
        "temperature_2m_min": [17.5, 15.1],
        "precipitation_probability_max": [5, 80],
        "sunrise": [1766006400, 1766092800],
        "sunset": [1766057400, 1766143800]
      }
    }"#;

    #[test]
    fn parses_forecast_from_the_current_hour() {
        // 11:30 UTC on 2025-12-18: the 11:00 hour (1766055600) is current.
        let now = 1_766_057_400_000;
        let w = parse_forecast(FORECAST.as_bytes(), "Perth", now).unwrap();
        assert_eq!(w.now.temp, 27.4);
        assert!(w.now.is_day);
        assert_eq!(w.now.wind, Some(18.2));
        // The past hour is dropped, the one with no temperature too.
        assert_eq!(w.hours.len(), 2);
        assert_eq!(w.hours[0].t_ms, 1_766_055_600_000);
        assert_eq!(w.hours[1].rain, None);
        assert_eq!(w.days.len(), 2);
        assert_eq!(w.days[1].code, 61);
        assert_eq!(w.days[1].rain, Some(80.0));
        assert_eq!(w.days[0].sunset_ms, Some(1_766_057_400_000));
    }

    #[test]
    fn parses_places() {
        let body = r#"{"results":[
          {"name":"Perth","latitude":-31.95224,"longitude":115.8614,
           "country":"Australia","admin1":"Western Australia","timezone":"Australia/Perth"},
          {"name":"Perth","latitude":56.39522,"longitude":-3.43139,"country":"United Kingdom"}
        ]}"#;
        let p = parse_places(body.as_bytes()).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].region.as_deref(), Some("Western Australia, Australia"));
        assert_eq!(p[1].region.as_deref(), Some("United Kingdom"));
        assert!(parse_places(b"{}").unwrap().is_empty());
    }

    #[test]
    fn places_are_towns_not_hills() {
        // What Open-Meteo says for "Mount Lawley": a hill in the Kimberley
        // first, then the Perth suburb.
        let body = r#"{"results":[
          {"name":"Mount Lawley","latitude":-15.72385,"longitude":127.4285,"feature_code":"MT",
           "country":"Australia","admin1":"Western Australia","admin2":"Wyndham-East Kimberley"},
          {"name":"Mount Lawley","latitude":-31.93439,"longitude":115.8716,"feature_code":"PPLX",
           "country":"Australia","admin1":"Western Australia","admin2":"Vincent"}
        ]}"#;
        let p = parse_places(body.as_bytes()).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].latitude, -31.93439);
        assert_eq!(p[0].region.as_deref(), Some("Western Australia, Australia"));
    }

    #[test]
    fn towns_that_read_the_same_say_their_council() {
        let body = r#"{"results":[
          {"name":"Highgate","latitude":18.27,"longitude":-76.89,"feature_code":"PPL",
           "country":"Jamaica","admin1":"Surrey","admin2":"Port Maria"},
          {"name":"Highgate","latitude":18.09,"longitude":-76.95,"feature_code":"PPL",
           "country":"Jamaica","admin1":"Surrey","admin2":"Sligoville"},
          {"name":"Highgate","latitude":-31.94,"longitude":115.87,"feature_code":"PPLX",
           "country":"Australia","admin1":"Western Australia","admin2":"Vincent"}
        ]}"#;
        let p = parse_places(body.as_bytes()).unwrap();
        let regions: Vec<_> = p.iter().filter_map(|p| p.region.as_deref()).collect();
        assert_eq!(
            regions,
            [
                "Port Maria, Surrey, Jamaica",
                "Sligoville, Surrey, Jamaica",
                "Western Australia, Australia"
            ]
        );
    }

    #[test]
    fn places_must_be_on_earth() {
        let mut p = Place {
            name: "X".into(),
            latitude: 91.0,
            longitude: 0.0,
            region: None,
        };
        assert!(p.check().is_err());
        p.latitude = -31.9;
        assert!(p.check().is_ok());
    }
}
