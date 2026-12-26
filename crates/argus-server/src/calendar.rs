//! The family calendar, kept in Google Calendar.
//!
//! Google stays the source of truth: everyone keeps using Google Calendar
//! on their phones, and Argus reads the calendars it has been given every
//! [`SYNC_MS`] (and right after it changes one), keeps the next weeks in
//! memory for the fridge, and writes new and changed events straight back
//! to Google.
//!
//! Argus signs in as a Google *service account*: a robot Google account
//! with a key file. The family shares each calendar with the robot's email
//! address ("Make changes to events"), the way they would share it with a
//! person. A service account's key doesn't expire the way a test app's
//! sign-in does (those last 7 days), so the fridge keeps working. The key
//! is uploaded in the app and kept in `calendar/google.json` in the
//! storage root, readable only by Argus's user.
//!
//! Each calendar can belong to a person, whose colour it takes on the
//! fridge; a calendar with no one is the family's.
//!
//! HTTP:
//! * `GET /api/calendar` (any token): connected?, the robot's email, the
//!   calendars, when they were last read, and the last error.
//! * `PUT /api/calendar/key` (main token): the service account's JSON key
//!   file. Argus checks it with Google before keeping it.
//!   `DELETE /api/calendar/key` forgets it and the calendars.
//! * `POST /api/calendar/calendars` `{id}` (main token): add a calendar
//!   (an email address for someone's main calendar). Google must already
//!   show it to the robot. `PUT /api/calendar/calendars/{id}`
//!   `{person, name}` and `DELETE` (main token).
//! * `GET /api/calendar/events?from=ms&to=ms` (any token): the events.
//! * `POST /api/calendar/events`, `PUT /api/calendar/events/{calendar}/{id}`,
//!   `DELETE /api/calendar/events/{calendar}/{id}` (any token: the family
//!   adds plans from the fridge and their phones).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Google Calendar's API.
pub const API_URL: &str = "https://www.googleapis.com/calendar/v3";
/// Where a service account trades its signed note for an access token.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Read access and changing events; nothing else.
const SCOPE: &str = "https://www.googleapis.com/auth/calendar";
/// How often the calendars are read again.
pub const SYNC_MS: i64 = 2 * 60 * 1000;
/// The events kept: from a week ago to this far ahead.
pub const BEHIND_MS: i64 = 7 * 86_400_000;
pub const AHEAD_MS: i64 = 60 * 86_400_000;
/// At most this many calendars.
const MAX_CALENDARS: usize = 24;

/// The parts of a service account key file Argus uses.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceKey {
    pub client_email: String,
    pub private_key: String,
    #[serde(default = "token_url")]
    pub token_uri: String,
    #[serde(default)]
    pub project_id: Option<String>,
}

fn token_url() -> String {
    TOKEN_URL.into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calendar {
    /// Google's calendar id: an email address for someone's main calendar.
    pub id: String,
    pub name: String,
    /// The person it belongs to; none is the family's.
    #[serde(default)]
    pub person: Option<String>,
    /// Whether Google lets Argus change events in it.
    #[serde(default)]
    pub can_write: bool,
}

/// One event, as the app needs it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub calendar: String,
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// For all-day events, the first day ("2026-12-18") and the day after
    /// the last; their times are those days' UTC midnights.
    pub all_day: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_day: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_day: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Filled from the calendar when sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
}

/// A new event, or changes to one (unset fields are left alone).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct EventEdit {
    #[serde(default)]
    pub calendar: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    /// Notes on the event.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub all_day: Option<bool>,
    /// For timed events.
    #[serde(default)]
    pub start_ms: Option<i64>,
    #[serde(default)]
    pub end_ms: Option<i64>,
    /// For all-day events: first day, and the day after the last.
    #[serde(default)]
    pub start_day: Option<String>,
    #[serde(default)]
    pub end_day: Option<String>,
}

/// Changes to a calendar's place in Argus.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CalendarEdit {
    #[serde(default)]
    pub name: Option<String>,
    /// `null` clears it.
    #[serde(default, deserialize_with = "present")]
    pub person: Option<Option<String>>,
}

fn present<'de, D, T>(d: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    key: Option<ServiceKey>,
    #[serde(default)]
    calendars: Vec<Calendar>,
}

/// What `GET /api/calendar` says.
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub connected: bool,
    pub email: Option<String>,
    pub calendars: Vec<Calendar>,
    pub synced_ms: Option<i64>,
    pub error: Option<String>,
}

/// Talks to Google: the token and the API. Both addresses can be pointed
/// elsewhere for tests (the token address comes from the key file).
pub struct Google {
    http: reqwest::Client,
    api: String,
}

impl Default for Google {
    fn default() -> Self {
        Google::new(API_URL)
    }
}

/// Reads a PEM private key ("-----BEGIN PRIVATE KEY-----") into its DER.
fn pem_der(pem: &str) -> Result<Vec<u8>> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("-----") && !l.is_empty())
        .collect();
    let der = STANDARD
        .decode(body)
        .context("the private key isn't readable")?;
    anyhow::ensure!(!der.is_empty(), "the key file has no private key");
    Ok(der)
}

/// The signed note (a JWT) a service account trades for a token.
pub fn signed_note(key: &ServiceKey, now_s: i64) -> Result<String> {
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    let pair = RsaKeyPair::from_pkcs8(&pem_der(&key.private_key)?)
        .map_err(|e| anyhow!("the private key isn't an RSA key Google made ({e})"))?;
    let head = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({
        "iss": key.client_email,
        "scope": SCOPE,
        "aud": key.token_uri,
        "iat": now_s,
        "exp": now_s + 3600,
    });
    let body = URL_SAFE_NO_PAD.encode(claims.to_string());
    let msg = format!("{head}.{body}");
    let mut sig = vec![0; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        msg.as_bytes(),
        &mut sig,
    )
    .map_err(|_| anyhow!("couldn't sign with the key"))?;
    Ok(format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// Checks a key file's text and keeps the parts Argus needs.
pub fn parse_key(text: &str) -> Result<ServiceKey> {
    let v: Value = serde_json::from_str(text.trim())
        .context("that isn't a key file (expected the JSON file Google gave you)")?;
    if let Some(t) = v.get("type").and_then(Value::as_str)
        && t != "service_account"
    {
        bail!("that key is a {t:?}, not a service account key");
    }
    let key: ServiceKey =
        serde_json::from_value(v).context("the key file is missing client_email or private_key")?;
    anyhow::ensure!(
        key.client_email.contains('@'),
        "the key file's client_email isn't an email address"
    );
    // Fails early on a key that can't sign.
    signed_note(&key, 0)?;
    Ok(key)
}

/// Google's error message from a response body, if it has one.
fn google_error(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    v.pointer("/error/message")
        .or_else(|| v.get("error_description"))
        .or_else(|| v.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(&body[..body.len().min(200)]).into_owned())
}

/// An answer from Google that wasn't a success.
#[derive(Debug)]
pub struct GoogleError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for GoogleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Google said {}: {}", self.status, self.message)
    }
}

impl std::error::Error for GoogleError {}

fn rfc3339(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn day_ms(day: &str) -> Option<i64> {
    let d = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

/// One side of a Google event: `{dateTime}` or `{date}`.
fn when(v: &Value) -> Option<(i64, Option<String>)> {
    if let Some(t) = v.get("dateTime").and_then(Value::as_str) {
        return Some((
            DateTime::parse_from_rfc3339(t).ok()?.timestamp_millis(),
            None,
        ));
    }
    let d = v.get("date").and_then(Value::as_str)?;
    Some((day_ms(d)?, Some(d.to_owned())))
}

/// Reads one event from Google's JSON; cancelled ones are skipped.
pub fn parse_event(calendar: &str, v: &Value) -> Option<Event> {
    if v.get("status").and_then(Value::as_str) == Some("cancelled") {
        return None;
    }
    let (start_ms, start_day) = when(v.get("start")?)?;
    let (end_ms, end_day) = when(v.get("end")?)?;
    Some(Event {
        calendar: calendar.to_owned(),
        id: v.get("id")?.as_str()?.to_owned(),
        title: v
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("(No title)")
            .to_owned(),
        location: v
            .get("location")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned),
        all_day: start_day.is_some(),
        start_day,
        end_day,
        start_ms,
        end_ms: end_ms.max(start_ms),
        person: None,
    })
}

/// The Google JSON for an event's times, title and place.
fn event_body(e: &EventEdit, full: bool) -> Result<Value> {
    let mut body = serde_json::Map::new();
    if let Some(t) = &e.title {
        let t = t.trim();
        anyhow::ensure!(!t.is_empty(), "the event needs a title");
        anyhow::ensure!(t.chars().count() <= 200, "that title is too long");
        body.insert("summary".into(), json!(t));
    } else if full {
        bail!("the event needs a title");
    }
    if let Some(l) = &e.location {
        body.insert("location".into(), json!(l.trim()));
    }
    if let Some(d) = &e.description {
        body.insert("description".into(), json!(d.trim()));
    }
    let all_day = e.all_day.unwrap_or(false);
    if all_day {
        if let Some(s) = &e.start_day {
            let a = day_ms(s).context("start_day should look like 2026-12-18")?;
            let end = e.end_day.clone().unwrap_or_else(|| {
                NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .map(|d| (d + chrono::Days::new(1)).to_string())
                    .unwrap_or_default()
            });
            let b = day_ms(&end).context("end_day should look like 2026-12-19")?;
            anyhow::ensure!(b > a, "the event ends before it starts");
            body.insert("start".into(), json!({ "date": s }));
            body.insert("end".into(), json!({ "date": end }));
        } else if full {
            bail!("an all-day event needs start_day");
        }
    } else if let Some(a) = e.start_ms {
        let b = e.end_ms.unwrap_or(a + 3_600_000);
        anyhow::ensure!(b > a, "the event ends before it starts");
        anyhow::ensure!(b - a <= 31 * 86_400_000, "that event is too long");
        body.insert("start".into(), json!({ "dateTime": rfc3339(a) }));
        body.insert("end".into(), json!({ "dateTime": rfc3339(b) }));
    } else if full {
        bail!("the event needs start_ms");
    }
    Ok(Value::Object(body))
}

impl Google {
    pub fn new(api: &str) -> Self {
        Google {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent("argus")
                .build()
                .expect("an HTTP client"),
            api: api.trim_end_matches('/').to_owned(),
        }
    }

    /// Trades the key for an access token: (token, expires at ms).
    pub async fn token(&self, key: &ServiceKey, now_ms: i64) -> Result<(String, i64)> {
        let note = signed_note(key, now_ms / 1000)?;
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
            .append_pair("assertion", &note)
            .finish();
        let resp = self
            .http
            .post(&key.token_uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .context("reaching Google")?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(GoogleError {
                status: status.as_u16(),
                message: google_error(&body),
            }
            .into());
        }
        let v: Value = serde_json::from_slice(&body)?;
        let token = v
            .get("access_token")
            .and_then(Value::as_str)
            .context("Google sent no token")?;
        let secs = v.get("expires_in").and_then(Value::as_i64).unwrap_or(3600);
        Ok((token.to_owned(), now_ms + secs * 1000))
    }

    async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        url: url::Url,
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut req = self.http.request(method, url).bearer_auth(token);
        if let Some(b) = body {
            req = req
                .header("content-type", "application/json")
                .body(b.to_string());
        }
        let resp = req.send().await.context("reaching Google")?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if !status.is_success() {
            return Err(GoogleError {
                status: status.as_u16(),
                message: google_error(&bytes),
            }
            .into());
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn url(&self, parts: &[&str]) -> Result<url::Url> {
        let mut url = url::Url::parse(&self.api)?;
        url.path_segments_mut()
            .map_err(|_| anyhow!("bad API address"))?
            .extend(parts);
        Ok(url)
    }

    /// Puts a calendar in the robot's list (it must already be shared
    /// with it) and says what it's called and whether Argus can write.
    pub async fn add_calendar(&self, token: &str, id: &str) -> Result<Calendar> {
        let url = self.url(&["users", "me", "calendarList"])?;
        let entry = match self
            .call(
                token,
                reqwest::Method::POST,
                url,
                Some(&json!({ "id": id })),
            )
            .await
        {
            Ok(v) => v,
            // Already in the list.
            Err(e)
                if e.downcast_ref::<GoogleError>()
                    .is_some_and(|g| g.status == 409) =>
            {
                let url = self.url(&["users", "me", "calendarList", id])?;
                self.call(token, reqwest::Method::GET, url, None).await?
            }
            Err(e) => return Err(e),
        };
        let role = entry
            .get("accessRole")
            .and_then(Value::as_str)
            .unwrap_or("");
        Ok(Calendar {
            id: entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned(),
            name: entry
                .get("summaryOverride")
                .or_else(|| entry.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned(),
            person: None,
            can_write: matches!(role, "writer" | "owner"),
        })
    }

    /// A calendar's events between two times, repeats spelled out.
    pub async fn events(
        &self,
        token: &str,
        calendar: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<Event>> {
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        for _ in 0..20 {
            let mut url = self.url(&["calendars", calendar, "events"])?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("singleEvents", "true")
                    .append_pair("orderBy", "startTime")
                    .append_pair("timeMin", &rfc3339(from))
                    .append_pair("timeMax", &rfc3339(to))
                    .append_pair("maxResults", "2500");
                if let Some(p) = &page {
                    q.append_pair("pageToken", p);
                }
            }
            let v = self.call(token, reqwest::Method::GET, url, None).await?;
            if let Some(items) = v.get("items").and_then(Value::as_array) {
                out.extend(items.iter().filter_map(|i| parse_event(calendar, i)));
            }
            page = v
                .get("nextPageToken")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if page.is_none() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn create(&self, token: &str, calendar: &str, body: &Value) -> Result<Event> {
        let url = self.url(&["calendars", calendar, "events"])?;
        let v = self
            .call(token, reqwest::Method::POST, url, Some(body))
            .await?;
        parse_event(calendar, &v).context("Google sent back an event Argus can't read")
    }

    pub async fn update(
        &self,
        token: &str,
        calendar: &str,
        id: &str,
        body: &Value,
    ) -> Result<Event> {
        let url = self.url(&["calendars", calendar, "events", id])?;
        let v = self
            .call(token, reqwest::Method::PATCH, url, Some(body))
            .await?;
        parse_event(calendar, &v).context("Google sent back an event Argus can't read")
    }

    pub async fn delete(&self, token: &str, calendar: &str, id: &str) -> Result<()> {
        let url = self.url(&["calendars", calendar, "events", id])?;
        match self.call(token, reqwest::Method::DELETE, url, None).await {
            Ok(_) => Ok(()),
            // Already gone.
            Err(e)
                if e.downcast_ref::<GoogleError>()
                    .is_some_and(|g| g.status == 410) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

#[derive(Default)]
struct Live {
    events: Vec<Event>,
    synced_ms: Option<i64>,
    error: Option<String>,
    token: Option<(String, i64)>,
}

/// The calendar store, the events read from Google, and the sync loop.
pub struct Calendars {
    path: PathBuf,
    file: Mutex<File>,
    live: Mutex<Live>,
    google: Google,
    wake: tokio::sync::Notify,
    /// One sync at a time.
    syncing: tokio::sync::Mutex<()>,
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

impl Calendars {
    pub fn open(root: &Path, google: Google) -> Result<Self> {
        let dir = root.join("calendar");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join("google.json");
        let file = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("reading {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Calendars {
            path,
            file: Mutex::new(file),
            live: Mutex::new(Live::default()),
            google,
            wake: tokio::sync::Notify::new(),
            syncing: tokio::sync::Mutex::new(()),
        })
    }

    fn save(&self, file: &File) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(file)?)?;
        // The key is a password: only Argus's user may read it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn key(&self) -> Option<ServiceKey> {
        self.file.lock().unwrap().key.clone()
    }

    pub fn calendars(&self) -> Vec<Calendar> {
        self.file.lock().unwrap().calendars.clone()
    }

    pub fn status(&self) -> Status {
        let f = self.file.lock().unwrap();
        let l = self.live.lock().unwrap();
        Status {
            connected: f.key.is_some(),
            email: f.key.as_ref().map(|k| k.client_email.clone()),
            calendars: f.calendars.clone(),
            synced_ms: l.synced_ms,
            error: l.error.clone(),
        }
    }

    /// A token for Google, reusing the last one until near its end.
    async fn token(&self) -> Result<String> {
        let key = self.key().context("Google Calendar isn't connected")?;
        let now = now_ms();
        if let Some((t, until)) = &self.live.lock().unwrap().token
            && *until - 60_000 > now
        {
            return Ok(t.clone());
        }
        let (t, until) = self.google.token(&key, now).await?;
        self.live.lock().unwrap().token = Some((t.clone(), until));
        Ok(t)
    }

    /// Checks a key with Google, then keeps it (the calendars are kept
    /// only if it's the same robot).
    pub async fn set_key(&self, text: &str) -> Result<Status> {
        let key = parse_key(text)?;
        let token = self.google.token(&key, now_ms()).await?;
        {
            let mut f = self.file.lock().unwrap();
            let same = f
                .key
                .as_ref()
                .is_some_and(|k| k.client_email == key.client_email);
            let mut next = f.clone();
            if !same {
                next.calendars.clear();
            }
            next.key = Some(key);
            self.save(&next)?;
            *f = next;
        }
        {
            let mut l = self.live.lock().unwrap();
            *l = Live {
                token: Some(token),
                ..Live::default()
            };
        }
        self.wake.notify_one();
        Ok(self.status())
    }

    pub fn forget(&self) -> Result<()> {
        let mut f = self.file.lock().unwrap();
        self.save(&File::default())?;
        *f = File::default();
        *self.live.lock().unwrap() = Live::default();
        Ok(())
    }

    pub async fn add_calendar(&self, id: &str) -> Result<Calendar> {
        let id = id.trim();
        anyhow::ensure!(!id.is_empty() && id.len() <= 300, "which calendar?");
        let token = self.token().await?;
        let cal = match self.google.add_calendar(&token, id).await {
            Ok(c) => c,
            Err(e)
                if e.downcast_ref::<GoogleError>()
                    .is_some_and(|g| g.status == 404) =>
            {
                let email = self.key().map(|k| k.client_email).unwrap_or_default();
                bail!("Argus can't see that calendar yet. Share it with {email} first.")
            }
            Err(e) => return Err(e),
        };
        {
            let mut f = self.file.lock().unwrap();
            let mut next = f.clone();
            match next.calendars.iter_mut().find(|c| c.id == cal.id) {
                Some(c) => {
                    c.can_write = cal.can_write;
                }
                None => {
                    anyhow::ensure!(
                        next.calendars.len() < MAX_CALENDARS,
                        "that's as many calendars as Argus keeps"
                    );
                    next.calendars.push(cal.clone());
                }
            }
            self.save(&next)?;
            *f = next;
        }
        self.wake.notify_one();
        Ok(self
            .calendars()
            .into_iter()
            .find(|c| c.id == cal.id)
            .unwrap_or(cal))
    }

    /// Names a calendar or says whose it is. `person` must already be
    /// checked against the household.
    pub fn edit_calendar(&self, id: &str, edit: &CalendarEdit) -> Result<Option<Calendar>> {
        let mut f = self.file.lock().unwrap();
        let mut next = f.clone();
        let Some(c) = next.calendars.iter_mut().find(|c| c.id == id) else {
            return Ok(None);
        };
        if let Some(n) = &edit.name {
            let n = n.trim();
            anyhow::ensure!(
                !n.is_empty() && n.chars().count() <= 60,
                "give it a short name"
            );
            c.name = n.to_owned();
        }
        if let Some(p) = &edit.person {
            c.person = p.clone();
        }
        let out = c.clone();
        self.save(&next)?;
        *f = next;
        Ok(Some(out))
    }

    pub fn remove_calendar(&self, id: &str) -> Result<bool> {
        let mut f = self.file.lock().unwrap();
        let mut next = f.clone();
        let before = next.calendars.len();
        next.calendars.retain(|c| c.id != id);
        if next.calendars.len() == before {
            return Ok(false);
        }
        self.save(&next)?;
        *f = next;
        self.live
            .lock()
            .unwrap()
            .events
            .retain(|e| e.calendar != id);
        Ok(true)
    }

    /// Someone was removed from the household: their calendars become
    /// the family's.
    pub fn forget_person(&self, person: &str) -> Result<()> {
        let mut f = self.file.lock().unwrap();
        if !f
            .calendars
            .iter()
            .any(|c| c.person.as_deref() == Some(person))
        {
            return Ok(());
        }
        let mut next = f.clone();
        for c in &mut next.calendars {
            if c.person.as_deref() == Some(person) {
                c.person = None;
            }
        }
        self.save(&next)?;
        *f = next;
        Ok(())
    }

    /// The events that overlap `from..to`, soonest first, with whose they
    /// are.
    pub fn events(&self, from: i64, to: i64) -> Vec<Event> {
        let owners: std::collections::HashMap<String, Option<String>> = self
            .calendars()
            .into_iter()
            .map(|c| (c.id, c.person))
            .collect();
        let l = self.live.lock().unwrap();
        let mut out: Vec<Event> = l
            .events
            .iter()
            .filter(|e| {
                // All-day times are UTC midnights; allow a day either way.
                let slack = if e.all_day { 86_400_000 } else { 0 };
                e.start_ms < to + slack && e.end_ms > from - slack
            })
            .filter_map(|e| {
                let person = owners.get(&e.calendar)?.clone();
                Some(Event {
                    person,
                    ..e.clone()
                })
            })
            .collect();
        out.sort_by_key(|e| (e.start_ms, !e.all_day));
        out
    }

    /// Reads every calendar again. A calendar that fails keeps its last
    /// events, and the error is shown in Set up.
    pub async fn sync(&self) -> Result<()> {
        let _one = self.syncing.lock().await;
        let calendars = self.calendars();
        if self.key().is_none() {
            return Ok(());
        }
        let token = match self.token().await {
            Ok(t) => t,
            Err(e) => {
                self.live.lock().unwrap().error = Some(e.to_string());
                return Err(e);
            }
        };
        let now = now_ms();
        let (from, to) = (now - BEHIND_MS, now + AHEAD_MS);
        let mut errors = Vec::new();
        for c in &calendars {
            match self.google.events(&token, &c.id, from, to).await {
                Ok(list) => {
                    let mut l = self.live.lock().unwrap();
                    l.events.retain(|e| e.calendar != c.id);
                    l.events.extend(list);
                }
                Err(e) => errors.push(format!("{}: {e}", c.name)),
            }
        }
        let ids: std::collections::HashSet<&str> =
            calendars.iter().map(|c| c.id.as_str()).collect();
        let mut l = self.live.lock().unwrap();
        l.events.retain(|e| ids.contains(e.calendar.as_str()));
        l.synced_ms = Some(now);
        l.error = (!errors.is_empty()).then(|| errors.join("; "));
        if let Some(e) = &l.error {
            tracing::warn!("calendar sync: {e}");
        }
        Ok(())
    }

    fn writable(&self, calendar: &str) -> Result<()> {
        let c = self
            .calendars()
            .into_iter()
            .find(|c| c.id == calendar)
            .context("Argus doesn't have that calendar")?;
        anyhow::ensure!(
            c.can_write,
            "Argus can only read {}. Share it with \"Make changes to events\".",
            c.name
        );
        Ok(())
    }

    fn keep(&self, e: &Event) {
        let mut l = self.live.lock().unwrap();
        l.events
            .retain(|x| !(x.calendar == e.calendar && x.id == e.id));
        l.events.push(e.clone());
    }

    pub async fn create(&self, edit: &EventEdit) -> Result<Event> {
        let calendar = edit.calendar.clone().context("which calendar?")?;
        self.writable(&calendar)?;
        let body = event_body(edit, true)?;
        let token = self.token().await?;
        let e = self.google.create(&token, &calendar, &body).await?;
        self.keep(&e);
        self.wake.notify_one();
        Ok(self.with_person(e))
    }

    pub async fn update(&self, calendar: &str, id: &str, edit: &EventEdit) -> Result<Event> {
        self.writable(calendar)?;
        let body = event_body(edit, false)?;
        let token = self.token().await?;
        let e = self.google.update(&token, calendar, id, &body).await?;
        self.keep(&e);
        self.wake.notify_one();
        Ok(self.with_person(e))
    }

    pub async fn delete(&self, calendar: &str, id: &str) -> Result<()> {
        self.writable(calendar)?;
        let token = self.token().await?;
        self.google.delete(&token, calendar, id).await?;
        self.live
            .lock()
            .unwrap()
            .events
            .retain(|x| !(x.calendar == calendar && x.id == id));
        self.wake.notify_one();
        Ok(())
    }

    fn with_person(&self, e: Event) -> Event {
        let person = self
            .calendars()
            .into_iter()
            .find(|c| c.id == e.calendar)
            .and_then(|c| c.person);
        Event { person, ..e }
    }

    /// Reads the calendars every [`SYNC_MS`], and soon after a change.
    pub fn spawn(self: std::sync::Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                if let Err(e) = self.sync().await {
                    tracing::warn!("calendar: {e:#}");
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(SYNC_MS as u64)) => {}
                    _ = self.wake.notified() => {
                        // Let a burst of changes settle.
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                }
            }
        })
    }
}

pub mod http {
    //! The calendar routes (see the module docs).

    use std::sync::Arc;

    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::json;

    use super::{CalendarEdit, Calendars, EventEdit, GoogleError};
    use crate::http::{AppState, Role};

    type Refusal = (StatusCode, &'static str);

    fn calendars(st: &AppState) -> Result<&Arc<Calendars>, Refusal> {
        st.calendar
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "the calendar is not enabled"))
    }

    fn admin(role: Role) -> Result<(), Refusal> {
        match role {
            Role::Admin => Ok(()),
            Role::Device => Err((
                StatusCode::FORBIDDEN,
                "only the main token can set up the calendar",
            )),
        }
    }

    /// Google's refusals are the asker's problem; the rest are ours.
    fn failed(e: anyhow::Error) -> Response {
        let status = match e.downcast_ref::<GoogleError>() {
            Some(g) if g.status == 404 => StatusCode::NOT_FOUND,
            Some(g) if g.status < 500 => StatusCode::BAD_REQUEST,
            Some(_) => StatusCode::BAD_GATEWAY,
            None => StatusCode::BAD_REQUEST,
        };
        (status, format!("{e:#}")).into_response()
    }

    pub async fn status(State(st): State<AppState>) -> Response {
        match calendars(&st) {
            Ok(c) => Json(c.status()).into_response(),
            Err(r) => r.into_response(),
        }
    }

    pub async fn put_key(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        body: String,
    ) -> Response {
        let c = match admin(role).and_then(|_| calendars(&st)) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        match c.set_key(&body).await {
            Ok(s) => Json(s).into_response(),
            Err(e) => failed(e),
        }
    }

    pub async fn delete_key(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
    ) -> Response {
        let c = match admin(role).and_then(|_| calendars(&st)) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        match c.forget() {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    #[derive(serde::Deserialize)]
    pub struct AddCalendar {
        id: String,
    }

    pub async fn add_calendar(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(add): Json<AddCalendar>,
    ) -> Response {
        let c = match admin(role).and_then(|_| calendars(&st)) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        match c.add_calendar(&add.id).await {
            Ok(cal) => (StatusCode::CREATED, Json(json!({ "calendar": cal }))).into_response(),
            Err(e) => failed(e),
        }
    }

    pub async fn edit_calendar(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(id): Path<String>,
        Json(edit): Json<CalendarEdit>,
    ) -> Response {
        let c = match admin(role).and_then(|_| calendars(&st)) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        if let Some(Some(p)) = &edit.person
            && !st.home.as_ref().is_some_and(|h| h.person(p).is_some())
        {
            return (StatusCode::BAD_REQUEST, "no such person").into_response();
        }
        match c.edit_calendar(&id, &edit) {
            Ok(Some(cal)) => Json(json!({ "calendar": cal })).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    }

    pub async fn remove_calendar(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Path(id): Path<String>,
    ) -> Response {
        let c = match admin(role).and_then(|_| calendars(&st)) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        match c.remove_calendar(&id) {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => StatusCode::NOT_FOUND.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    #[derive(serde::Deserialize)]
    pub struct Window {
        from: Option<i64>,
        to: Option<i64>,
    }

    pub async fn events(State(st): State<AppState>, Query(w): Query<Window>) -> Response {
        let c = match calendars(&st) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        let now = chrono::Utc::now().timestamp_millis();
        let from = w.from.unwrap_or(now - 86_400_000);
        let to = w.to.unwrap_or(from + 8 * 86_400_000);
        Json(json!({ "events": c.events(from, to) })).into_response()
    }

    pub async fn create(State(st): State<AppState>, Json(edit): Json<EventEdit>) -> Response {
        let c = match calendars(&st) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        match c.create(&edit).await {
            Ok(e) => (StatusCode::CREATED, Json(json!({ "event": e }))).into_response(),
            Err(e) => failed(e),
        }
    }

    pub async fn update(
        State(st): State<AppState>,
        Path((calendar, id)): Path<(String, String)>,
        Json(edit): Json<EventEdit>,
    ) -> Response {
        let c = match calendars(&st) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        match c.update(&calendar, &id, &edit).await {
            Ok(e) => Json(json!({ "event": e })).into_response(),
            Err(e) => failed(e),
        }
    }

    pub async fn delete(
        State(st): State<AppState>,
        Path((calendar, id)): Path<(String, String)>,
    ) -> Response {
        let c = match calendars(&st) {
            Ok(c) => c,
            Err(r) => return r.into_response(),
        };
        match c.delete(&calendar, &id).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => failed(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_timed_all_day_and_cancelled_events() {
        let timed = json!({
            "id": "a1", "status": "confirmed", "summary": "Swimming",
            "location": "Pool",
            "start": {"dateTime": "2026-12-18T16:30:00+08:00"},
            "end": {"dateTime": "2026-12-18T17:15:00+08:00"}
        });
        let e = parse_event("mum@example.com", &timed).unwrap();
        assert!(!e.all_day);
        assert_eq!(e.title, "Swimming");
        assert_eq!(e.location.as_deref(), Some("Pool"));
        assert_eq!(e.end_ms - e.start_ms, 45 * 60_000);
        assert_eq!(e.start_ms, 1_797_582_600_000);

        let day = json!({
            "id": "b2", "summary": "",
            "start": {"date": "2026-12-24"}, "end": {"date": "2026-12-26"}
        });
        let e = parse_event("c", &day).unwrap();
        assert!(e.all_day);
        assert_eq!(e.title, "(No title)");
        assert_eq!(e.start_day.as_deref(), Some("2026-12-24"));
        assert_eq!(e.end_ms - e.start_ms, 2 * 86_400_000);

        let gone = json!({"id": "c3", "status": "cancelled"});
        assert!(parse_event("c", &gone).is_none());
    }

    #[test]
    fn event_bodies_check_their_times() {
        let e = EventEdit {
            title: Some(" Dentist ".into()),
            start_ms: Some(1_797_582_600_000),
            ..EventEdit::default()
        };
        let b = event_body(&e, true).unwrap();
        assert_eq!(b["summary"], "Dentist");
        assert_eq!(b["start"]["dateTime"], "2026-12-18T08:30:00Z");
        assert_eq!(b["end"]["dateTime"], "2026-12-18T09:30:00Z");

        let d = EventEdit {
            title: Some("Christmas".into()),
            all_day: Some(true),
            start_day: Some("2026-12-25".into()),
            ..EventEdit::default()
        };
        let b = event_body(&d, true).unwrap();
        assert_eq!(b["end"]["date"], "2026-12-26");

        let backwards = EventEdit {
            title: Some("x".into()),
            start_ms: Some(10_000_000),
            end_ms: Some(5_000_000),
            ..EventEdit::default()
        };
        assert!(event_body(&backwards, true).is_err());
        assert!(event_body(&EventEdit::default(), true).is_err());
        // A change can be just the title.
        let b = event_body(
            &EventEdit {
                title: Some("Later".into()),
                ..EventEdit::default()
            },
            false,
        )
        .unwrap();
        assert!(b.get("start").is_none());
    }

    #[test]
    fn key_files_are_checked() {
        assert!(parse_key("not json").is_err());
        assert!(parse_key(r#"{"type":"authorized_user"}"#).is_err());
        assert!(
            parse_key(
                r#"{"type":"service_account","client_email":"a@b","private_key":"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----"}"#
            )
            .is_err()
        );
    }
}
