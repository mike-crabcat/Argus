//! The household: the people Argus knows, and the settings the fridge
//! screen needs (where the house is, for the weather; night hours; which
//! camera is the doorbell). Kept in `home.json` in the storage root and
//! changed only from the app, with the main token.
//!
//! People have a role: adults can do everything the app offers, children
//! and guests will get less as voice arrives (they can't open the garage by
//! voice, for one). Devices point at a person (see [`crate::devices`]).
//!
//! HTTP:
//! * `GET /api/home` (any token): people, settings and the camera names.
//! * `PUT /api/home/settings` (main token): place, night hours, doorbell.
//! * `POST /api/home/people`, `PUT /api/home/people/{id}`,
//!   `DELETE /api/home/people/{id}` (main token).
//! * `GET /api/home/places?q=Perth` (main token): places by name, for
//!   setting where the house is (Open-Meteo's geocoder).
//! * `GET /api/weather` (any token): the forecast for the house, cached
//!   for [`WEATHER_TTL_MS`] (see [`crate::weather`]).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::weather::{Place, Weather};

/// How long a forecast is reused before asking again.
pub const WEATHER_TTL_MS: i64 = 15 * 60 * 1000;
/// After a failed fetch, wait this long before trying again.
const WEATHER_RETRY_MS: i64 = 2 * 60 * 1000;
/// At most this many people.
const MAX_PEOPLE: usize = 24;

/// The colours a person can have; the app maps each to a shade that fits
/// the design. The first unused one is the default for a new person.
pub const COLOURS: &[&str] = &[
    "blue", "green", "amber", "coral", "violet", "teal", "pink", "slate",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersonRole {
    #[default]
    Adult,
    Child,
    Guest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub colour: String,
    #[serde(default)]
    pub role: PersonRole,
    pub created_ms: i64,
}

/// Quiet hours: the fridge screen goes dark and shows only the clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Night {
    pub enabled: bool,
    /// "22:00", local time.
    pub from: String,
    /// "06:00".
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Where the house is, for the weather.
    #[serde(default)]
    pub place: Option<Place>,
    #[serde(default)]
    pub night: Night,
    /// The camera whose people pop up on the fridge.
    #[serde(default)]
    pub doorbell: Option<String>,
}

/// `PUT /api/home/settings`: missing fields stay as they are; `null`
/// clears the place or the doorbell.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SettingsEdit {
    #[serde(default, deserialize_with = "present")]
    pub place: Option<Option<Place>>,
    pub night: Option<Night>,
    #[serde(default, deserialize_with = "present")]
    pub doorbell: Option<Option<String>>,
}

/// A field that is present (even as `null`) is `Some`.
fn present<'de, D, T>(d: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::deserialize(d)?))
}

/// A new person, or a change to one (missing fields stay).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PersonEdit {
    pub name: Option<String>,
    pub colour: Option<String>,
    pub role: Option<PersonRole>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    people: Vec<Person>,
    #[serde(default)]
    settings: Settings,
}

/// A forecast (or why there isn't one): when, and for which place.
type Cached = (i64, Place, Result<Weather, String>);

/// The household store and the weather cache.
pub struct Home {
    path: PathBuf,
    state: Mutex<File>,
    cameras: Vec<String>,
    weather: crate::weather::Client,
    /// (fetched or failed at, for which place, the forecast or the error).
    cache: tokio::sync::Mutex<Option<Cached>>,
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
    /// Whether `minute` (after local midnight) is inside the quiet hours.
    /// The span may wrap past midnight; from == to means never.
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

fn clean_name(name: &str) -> Result<String> {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    anyhow::ensure!(!name.is_empty(), "a person needs a name");
    anyhow::ensure!(
        name.chars().count() <= 40,
        "names are at most 40 characters"
    );
    Ok(name)
}

fn check_colour(c: &str) -> Result<()> {
    anyhow::ensure!(
        COLOURS.contains(&c),
        "colour must be one of {}",
        COLOURS.join(", ")
    );
    Ok(())
}

fn random_id() -> Result<String> {
    let mut buf = [0u8; 6];
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

impl Home {
    /// Loads `home.json` in `root` (or starts empty). `cameras` are the
    /// configured camera names, for the doorbell choice.
    pub fn open(
        root: &Path,
        cameras: Vec<String>,
        weather: crate::weather::Client,
    ) -> Result<Self> {
        let path = root.join("home.json");
        let file = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice::<File>(&b)
                .with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Home {
            path,
            state: Mutex::new(file),
            cameras,
            weather,
            cache: tokio::sync::Mutex::new(None),
        })
    }

    fn save(&self, file: &File) -> Result<()> {
        let body = serde_json::to_vec_pretty(file)?;
        let tmp = self.path.with_extension("json.partial");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn people(&self) -> Vec<Person> {
        self.state.lock().unwrap().people.clone()
    }

    pub fn person(&self, id: &str) -> Option<Person> {
        self.state
            .lock()
            .unwrap()
            .people
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    pub fn settings(&self) -> Settings {
        self.state.lock().unwrap().settings.clone()
    }

    pub fn cameras(&self) -> &[String] {
        &self.cameras
    }

    pub fn add_person(&self, edit: &PersonEdit, now_ms: i64) -> Result<Person> {
        let name = clean_name(edit.name.as_deref().unwrap_or(""))?;
        let mut st = self.state.lock().unwrap();
        anyhow::ensure!(st.people.len() < MAX_PEOPLE, "at most {MAX_PEOPLE} people");
        anyhow::ensure!(
            !st.people.iter().any(|p| p.name.eq_ignore_ascii_case(&name)),
            "there is already someone called {name}"
        );
        let colour = match &edit.colour {
            Some(c) => {
                check_colour(c)?;
                c.clone()
            }
            None => COLOURS
                .iter()
                .find(|c| !st.people.iter().any(|p| p.colour == **c))
                .unwrap_or(&COLOURS[st.people.len() % COLOURS.len()])
                .to_string(),
        };
        let person = Person {
            id: random_id()?,
            name,
            colour,
            role: edit.role.unwrap_or_default(),
            created_ms: now_ms,
        };
        st.people.push(person.clone());
        self.save(&st)?;
        Ok(person)
    }

    /// `None` if there is no such person.
    pub fn edit_person(&self, id: &str, edit: &PersonEdit) -> Result<Option<Person>> {
        let mut st = self.state.lock().unwrap();
        let name = edit.name.as_deref().map(clean_name).transpose()?;
        if let Some(n) = &name {
            anyhow::ensure!(
                !st.people
                    .iter()
                    .any(|p| p.id != id && p.name.eq_ignore_ascii_case(n)),
                "there is already someone called {n}"
            );
        }
        if let Some(c) = &edit.colour {
            check_colour(c)?;
        }
        let Some(p) = st.people.iter_mut().find(|p| p.id == id) else {
            return Ok(None);
        };
        if let Some(n) = name {
            p.name = n;
        }
        if let Some(c) = &edit.colour {
            p.colour = c.clone();
        }
        if let Some(r) = edit.role {
            p.role = r;
        }
        let out = p.clone();
        self.save(&st)?;
        Ok(Some(out))
    }

    /// False if there was no such person.
    pub fn remove_person(&self, id: &str) -> Result<bool> {
        let mut st = self.state.lock().unwrap();
        let before = st.people.len();
        st.people.retain(|p| p.id != id);
        if st.people.len() == before {
            return Ok(false);
        }
        self.save(&st)?;
        Ok(true)
    }

    pub fn edit_settings(&self, edit: &SettingsEdit) -> Result<Settings> {
        let mut st = self.state.lock().unwrap();
        let mut s = st.settings.clone();
        if let Some(place) = &edit.place {
            if let Some(p) = place {
                p.check()?;
            }
            s.place = place.clone();
        }
        if let Some(n) = &edit.night {
            anyhow::ensure!(
                parse_hm(&n.from).is_some() && parse_hm(&n.to).is_some(),
                "night hours are HH:MM, like 22:00"
            );
            s.night = n.clone();
        }
        if let Some(d) = &edit.doorbell {
            if let Some(cam) = d {
                anyhow::ensure!(
                    self.cameras.iter().any(|c| c == cam),
                    "no camera called {cam}"
                );
            }
            s.doorbell = d.clone();
        }
        st.settings = s.clone();
        self.save(&st)?;
        Ok(s)
    }

    /// Places matching `q`, for the settings.
    pub async fn places(&self, q: &str) -> Result<Vec<Place>> {
        self.weather.places(q).await
    }

    /// The forecast for the house: cached, refetched after
    /// [`WEATHER_TTL_MS`] or when the place changes. `Ok(None)` when no
    /// place is set.
    pub async fn weather(&self, now_ms: i64) -> Result<Option<Weather>, String> {
        let Some(place) = self.settings().place else {
            return Ok(None);
        };
        let mut cache = self.cache.lock().await;
        if let Some((at, p, r)) = &*cache
            && *p == place
        {
            let fresh = match r {
                Ok(_) => now_ms - at < WEATHER_TTL_MS,
                Err(_) => now_ms - at < WEATHER_RETRY_MS,
            };
            if fresh {
                return r.clone().map(Some);
            }
        }
        let r = self
            .weather
            .forecast(&place, now_ms)
            .await
            .map_err(|e| format!("{e:#}"));
        if let Err(e) = &r {
            tracing::warn!("weather: {e}");
            // Keep showing the last good forecast for a while.
            if let Some((at, p, Ok(w))) = &*cache
                && *p == place
                && now_ms - at < 6 * 3600 * 1000
            {
                let w = w.clone();
                *cache = Some((now_ms, place, Ok(w.clone())));
                return Ok(Some(w));
            }
        }
        *cache = Some((now_ms, place, r.clone()));
        r.map(Some)
    }
}

pub mod http {
    //! The household routes (see the module docs).

    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;

    use super::{Home, PersonEdit, SettingsEdit};
    use crate::http::{AppState, Role};

    type Refusal = (StatusCode, &'static str);

    fn home(st: &AppState) -> Result<&std::sync::Arc<Home>, Refusal> {
        st.home
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "home is not enabled"))
    }

    fn admin(role: Role) -> Result<(), Refusal> {
        match role {
            Role::Admin => Ok(()),
            Role::Device => Err((
                StatusCode::FORBIDDEN,
                "only the main token can change the household",
            )),
        }
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    pub async fn get(State(st): State<AppState>) -> Response {
        let h = match home(&st) {
            Ok(h) => h,
            Err(r) => return r.into_response(),
        };
        Json(json!({
            "people": h.people(),
            "settings": h.settings(),
            "cameras": h.cameras(),
            "colours": super::COLOURS,
        }))
        .into_response()
    }

    pub async fn put_settings(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(edit): Json<SettingsEdit>,
    ) -> Response {
        let h = match admin(role).and_then(|_| home(&st)) {
            Ok(h) => h,
            Err(r) => return r.into_response(),
        };
        match h.edit_settings(&edit) {
            Ok(s) => Json(json!({ "settings": s })).into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    }

    pub async fn add_person(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(edit): Json<PersonEdit>,
    ) -> Response {
        let h = match admin(role).and_then(|_| home(&st)) {
            Ok(h) => h,
            Err(r) => return r.into_response(),
        };
        match h.add_person(&edit, now_ms()) {
            Ok(p) => (StatusCode::CREATED, Json(json!({ "person": p }))).into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    }

    pub async fn edit_person(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(id): Path<String>,
        Json(edit): Json<PersonEdit>,
    ) -> Response {
        let h = match admin(role).and_then(|_| home(&st)) {
            Ok(h) => h,
            Err(r) => return r.into_response(),
        };
        match h.edit_person(&id, &edit) {
            Ok(Some(p)) => Json(json!({ "person": p })).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    }

    pub async fn remove_person(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(id): Path<String>,
    ) -> Response {
        let h = match admin(role).and_then(|_| home(&st)) {
            Ok(h) => h,
            Err(r) => return r.into_response(),
        };
        match h.remove_person(&id) {
            Ok(true) => {
                if let Some(d) = &st.devices
                    && let Err(e) = d.forget_person(&id)
                {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
                if let Some(c) = &st.calendar
                    && let Err(e) = c.forget_person(&id)
                {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
                if let Some(r) = &st.reminders
                    && let Err(e) = r.forget_person(&id)
                {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
                if let Some(f) = &st.faces
                    && let Err(e) = f.forget(&id)
                {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
                if let Some(v) = &st.voices
                    && let Err(e) = v.forget(&id)
                {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
                StatusCode::NO_CONTENT.into_response()
            }
            Ok(false) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    #[derive(serde::Deserialize)]
    pub struct PlaceQuery {
        q: String,
    }

    pub async fn places(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Query(q): Query<PlaceQuery>,
    ) -> Response {
        let h = match admin(role).and_then(|_| home(&st)) {
            Ok(h) => h,
            Err(r) => return r.into_response(),
        };
        if q.q.trim().chars().count() < 2 {
            return Json(json!({ "places": [] })).into_response();
        }
        match h.places(&q.q).await {
            Ok(p) => Json(json!({ "places": p })).into_response(),
            Err(e) => (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
        }
    }

    pub async fn weather(State(st): State<AppState>) -> Response {
        let h = match home(&st) {
            Ok(h) => h,
            Err(r) => return r.into_response(),
        };
        match h.weather(now_ms()).await {
            Ok(Some(w)) => Json(w).into_response(),
            Ok(None) => (StatusCode::NOT_FOUND, "set where the house is first").into_response(),
            Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(dir: &Path) -> Home {
        Home::open(
            dir,
            vec!["doorbell".into(), "garage".into()],
            crate::weather::Client::new("http://127.0.0.1:9", "http://127.0.0.1:9"),
        )
        .unwrap()
    }

    fn named(n: &str) -> PersonEdit {
        PersonEdit {
            name: Some(n.into()),
            ..Default::default()
        }
    }

    #[test]
    fn people_get_distinct_colours_and_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let h = home(dir.path());
        let a = h.add_person(&named(" Mike "), 1).unwrap();
        let b = h.add_person(&named("Sam"), 2).unwrap();
        assert_eq!(a.name, "Mike");
        assert_eq!(a.colour, "blue");
        assert_eq!(b.colour, "green");
        assert!(h.add_person(&named("mike"), 3).is_err(), "same name");
        assert!(h.add_person(&named("  "), 3).is_err(), "no name");
        let e = h
            .edit_person(
                &b.id,
                &PersonEdit {
                    role: Some(PersonRole::Child),
                    colour: Some("coral".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!((e.role, e.colour.as_str()), (PersonRole::Child, "coral"));
        assert!(
            h.edit_person(
                &b.id,
                &PersonEdit {
                    colour: Some("plaid".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(h.edit_person("nobody", &named("X")).unwrap().is_none());
        drop(h);
        let h = home(dir.path());
        assert_eq!(h.people().len(), 2);
        assert!(h.remove_person(&a.id).unwrap());
        assert!(!h.remove_person(&a.id).unwrap());
        assert_eq!(h.people().len(), 1);
    }

    #[test]
    fn settings_check_cameras_and_hours() {
        let dir = tempfile::tempdir().unwrap();
        let h = home(dir.path());
        assert!(h.settings().night.enabled);
        let edit: SettingsEdit = serde_json::from_str(r#"{"doorbell":"doorbell"}"#).unwrap();
        assert_eq!(
            h.edit_settings(&edit).unwrap().doorbell.as_deref(),
            Some("doorbell")
        );
        let bad: SettingsEdit = serde_json::from_str(r#"{"doorbell":"porch"}"#).unwrap();
        assert!(h.edit_settings(&bad).is_err());
        let clear: SettingsEdit = serde_json::from_str(r#"{"doorbell":null}"#).unwrap();
        assert_eq!(h.edit_settings(&clear).unwrap().doorbell, None);
        let bad: SettingsEdit =
            serde_json::from_str(r#"{"night":{"enabled":true,"from":"25:00","to":"06:00"}}"#)
                .unwrap();
        assert!(h.edit_settings(&bad).is_err());
        let place: SettingsEdit = serde_json::from_str(
            r#"{"place":{"name":"Perth","latitude":-31.95,"longitude":115.86}}"#,
        )
        .unwrap();
        let s = h.edit_settings(&place).unwrap();
        assert_eq!(s.place.unwrap().name, "Perth");
        // Untouched fields stay.
        let none: SettingsEdit = serde_json::from_str("{}").unwrap();
        assert!(h.edit_settings(&none).unwrap().place.is_some());
    }

    #[test]
    fn night_hours_wrap_midnight() {
        let n = Night::default();
        assert!(n.contains(23 * 60));
        assert!(n.contains(0));
        assert!(n.contains(5 * 60 + 59));
        assert!(!n.contains(6 * 60));
        assert!(!n.contains(12 * 60));
        let day = Night {
            enabled: true,
            from: "13:00".into(),
            to: "14:30".into(),
        };
        assert!(day.contains(14 * 60));
        assert!(!day.contains(14 * 60 + 30));
        assert!(
            !Night {
                enabled: false,
                ..Night::default()
            }
            .contains(0)
        );
        assert_eq!(parse_hm("7:05"), Some(425));
        assert_eq!(parse_hm("07:5"), None);
        assert_eq!(parse_hm("24:00"), None);
    }
}
