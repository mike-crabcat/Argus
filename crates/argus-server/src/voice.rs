//! Talking to Argus: push-to-talk on the fridge and on phones, through
//! OpenAI's Realtime API (speech in, speech out, one model).
//!
//! The browser opens a WebRTC call: it sends its offer to
//! `POST /api/voice/call`, and Argus forwards it to OpenAI with the API
//! key, which never leaves the server, and with the session: who is
//! talking (the phone's person, or "the fridge"), what time it is in the
//! house, the family, and the tools. The answer goes back to the browser,
//! and sound then flows directly between the browser and OpenAI.
//!
//! When the model wants something done ("add milk to the shopping list"),
//! the browser passes the call to `POST /api/voice/tool`, which runs it
//! here against the lists, reminders, calendar, weather and house, as the
//! person speaking, and hands the answer back to the model.
//!
//! Voice can't open or close the garage (yet): children and guests will
//! need to be told apart first.
//!
//! Settings (the key, the model and the voice) are kept in
//! `<storage>/voice.json`, readable only by Argus's user, and changed from
//! Set up with the main token.
//!
//! HTTP:
//! * `GET /api/voice` (any token): set up?, model, voice, the choices.
//! * `PUT /api/voice/settings` (main token): `{api_key, model, voice}`;
//!   an empty key turns voice off.
//! * `POST /api/voice/call` (any token): SDP offer in, SDP answer out;
//!   `x-argus-voice: realtime|live` says which API the call is on.
//!   `?warm=1` (a background warm-up) is refused with GPT-Live, which
//!   bills a waiting call by the minute.
//! * `POST /api/voice/tool` (any token): `{name, arguments}` →
//!   `{output}`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// OpenAI's API.
pub const API_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_MODEL: &str = "gpt-realtime-2.1";
pub const DEFAULT_VOICE: &str = "marin";
/// The models offered in Set up: the full one, the cheaper mini, and
/// GPT-Live (OpenAI's newer conversational model, which hands tools to a
/// helper model and can see video).
pub const MODELS: &[&str] = &["gpt-realtime-2.1", "gpt-realtime-2.1-mini", LIVE_MODEL];
/// GPT-Live, the one with video.
pub const LIVE_MODEL: &str = "gpt-live-1.2";
/// The model GPT-Live hands tool work to (billed separately).
pub const LIVE_HELPER: &str = "gpt-6-luna";

/// Whether `model` is a GPT-Live model (its own API: `/v1/live/...`).
pub fn is_live(model: &str) -> bool {
    model.starts_with("gpt-live")
}
pub const VOICES: &[&str] = &[
    "marin", "cedar", "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_voice")]
    pub voice: String,
    /// Calls go through Argus, whose echo filter takes Argus's own voice
    /// out of the phone's mic, so people can talk over it on loudspeaker
    /// (a trial; off, the browser mutes its mic while Argus talks).
    #[serde(default)]
    pub relay: bool,
}

fn default_model() -> String {
    DEFAULT_MODEL.into()
}

fn default_voice() -> String {
    DEFAULT_VOICE.into()
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            api_key: None,
            model: default_model(),
            voice: default_voice(),
            relay: false,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SettingsEdit {
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub relay: Option<bool>,
}

/// The voice settings and the way to OpenAI.
pub struct Voice {
    path: PathBuf,
    settings: Mutex<Settings>,
    http: reqwest::Client,
    api: String,
}

impl Voice {
    pub fn open(root: &Path, api: &str) -> Result<Self> {
        let path = root.join("voice.json");
        let settings = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("reading {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Voice {
            path,
            settings: Mutex::new(settings),
            // Keep the connection to OpenAI open between calls, so starting
            // one doesn't pay for a fresh TLS handshake.
            http: reqwest::Client::builder()
                .pool_idle_timeout(Duration::from_secs(600))
                .tcp_keepalive(Duration::from_secs(30))
                .timeout(Duration::from_secs(20))
                .user_agent("argus")
                .build()?,
            api: api.trim_end_matches('/').to_owned(),
        })
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// What anyone may see: not the key.
    pub fn status(&self) -> Value {
        let s = self.settings();
        json!({
            "configured": s.api_key.is_some(),
            "model": s.model,
            "voice": s.voice,
            "relay": s.relay,
            "models": MODELS,
            "voices": VOICES,
        })
    }

    pub fn edit(&self, e: &SettingsEdit) -> Result<Value> {
        let mut cur = self.settings.lock().unwrap();
        let mut next = cur.clone();
        if let Some(k) = &e.api_key {
            let k = k.trim();
            if k.is_empty() {
                next.api_key = None;
            } else {
                anyhow::ensure!(
                    k.starts_with("sk-") && k.len() > 20 && !k.contains(char::is_whitespace),
                    "that doesn't look like an OpenAI API key (they start with sk-)"
                );
                next.api_key = Some(k.to_owned());
            }
        }
        if let Some(m) = &e.model {
            anyhow::ensure!(
                MODELS.contains(&m.as_str()),
                "Argus doesn't know the model {m}"
            );
            next.model = m.clone();
        }
        if let Some(v) = &e.voice {
            anyhow::ensure!(VOICES.contains(&v.as_str()), "no voice called {v}");
            next.voice = v.clone();
        }
        if let Some(r) = e.relay {
            next.relay = r;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&next)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &self.path)?;
        *cur = next;
        drop(cur);
        Ok(self.status())
    }

    /// Starts a call relayed through Argus (see [`crate::voicerelay`]):
    /// Argus calls OpenAI itself and answers the browser's offer.
    pub async fn relay_call(&self, offer: &str, session: &Value, live: bool) -> Result<String> {
        let key = self
            .settings()
            .api_key
            .context("voice isn't set up: add an OpenAI key in Set up")?;
        anyhow::ensure!(offer.starts_with("v="), "that isn't a WebRTC offer");
        let endpoint = if live {
            crate::livecall::Endpoint::Live
        } else {
            crate::livecall::Endpoint::Realtime
        };
        let up = crate::livecall::LiveCall::open_on(
            endpoint, &self.http, &self.api, &key, session, None,
        )
        .await?;
        crate::voicerelay::answer(
            offer,
            up,
            crate::dooraudio::EchoSettings {
                enabled: true,
                delay_ms: None,
                noise_suppression: true,
            },
        )
        .await
    }

    /// Starts a GPT-Live call: `POST /v1/live/sessions` with the offer and
    /// the session as JSON; returns OpenAI's SDP answer.
    pub async fn live_call(&self, offer: &str, session: &Value) -> Result<String> {
        let key = self
            .settings()
            .api_key
            .context("voice isn't set up: add an OpenAI key in Set up")?;
        anyhow::ensure!(offer.starts_with("v="), "that isn't a WebRTC offer");
        let body = json!({"session": session, "transport": {"type": "webrtc", "sdp": offer}});
        let resp = self
            .http
            .post(format!("{}/live/sessions", self.api))
            .bearer_auth(key)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .context("reaching OpenAI")?;
        let status = resp.status();
        let text = resp.text().await?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(text.as_str());
            bail!("OpenAI said {status}: {}", &msg[..msg.len().min(300)]);
        }
        v.pointer("/transport/sdp")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .context("OpenAI's answer had no SDP")
    }

    /// Starts a call: sends the browser's offer and the session to OpenAI,
    /// returns OpenAI's answer.
    pub async fn call(&self, offer: &str, session: &Value) -> Result<String> {
        let s = self.settings();
        let key = s
            .api_key
            .context("voice isn't set up: add an OpenAI key in Set up")?;
        anyhow::ensure!(offer.starts_with("v="), "that isn't a WebRTC offer");
        // A multipart form with the offer and the session, by hand.
        let boundary = "argus-voice-7d1f0c9b";
        let mut body = String::new();
        for (name, kind, value) in [
            ("sdp", "application/sdp", offer.to_owned()),
            ("session", "application/json", session.to_string()),
        ] {
            body.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\
                 Content-Type: {kind}\r\n\r\n{value}\r\n"
            ));
        }
        body.push_str(&format!("--{boundary}--\r\n"));
        let resp = self
            .http
            .post(format!("{}/realtime/calls", self.api))
            .bearer_auth(key)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .context("reaching OpenAI")?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let msg = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(text.as_str());
            bail!("OpenAI said {status}: {}", &msg[..msg.len().min(300)]);
        }
        Ok(text)
    }
}

/// Who is talking, and on what.
#[derive(Clone, Debug, Default)]
pub struct Speaker {
    /// The person's id and name, if the phone belongs to someone.
    pub person: Option<(String, String)>,
    /// "fridge" or "phone"; None for the computer.
    pub device: Option<String>,
    /// Who Argus recognised by voice on a shared device (the fridge):
    /// id, name, and whether it's sure (or only "probably").
    pub heard: Option<(String, String, bool)>,
    /// Another agent asking on someone's behalf (its id): what it does is
    /// signed with this, and it is never "me".
    pub assistant: Option<String>,
    /// Voices have been taught, so the shared device can tell who's who.
    pub voices: bool,
}

impl Speaker {
    /// Who "me" is: the phone's owner, or who the fridge recognised.
    pub fn me(&self) -> Option<(&str, &str)> {
        self.person
            .as_ref()
            .map(|p| (p.0.as_str(), p.1.as_str()))
            .or_else(|| self.heard.as_ref().map(|h| (h.0.as_str(), h.1.as_str())))
    }

    /// What Argus heard as JSON for `who_is_talking`.
    pub fn json(&self) -> Value {
        match (&self.person, &self.heard) {
            (Some((_, n)), _) => json!({"name": n, "how": "it's their phone"}),
            (None, Some((_, n, sure))) => json!({
                "name": n,
                "how": if *sure { "recognised by voice" } else { "probably, by voice; check if it matters" },
            }),
            (None, None) if self.voices => json!({
                "name": null,
                "how": "Argus didn't recognise the voice; ask their name if it matters",
            }),
            (None, None) => json!({
                "name": null,
                "how": "nobody has taught Argus their voice yet; ask their name if it matters",
            }),
        }
    }
}

/// Words for a WMO weather code (as the fridge shows them).
pub fn sky_words(code: u8) -> &'static str {
    match code {
        0 => "clear",
        1 => "mostly clear",
        2 => "partly cloudy",
        3 => "overcast",
        45 | 48 => "foggy",
        51..=57 => "drizzle",
        61 | 80 => "light rain",
        63 | 81 => "rain",
        65 | 82 => "heavy rain",
        66 | 67 => "freezing rain",
        71..=77 | 85 | 86 => "snow",
        95 => "thunderstorms",
        96 | 99 => "storms with hail",
        _ => "cloudy",
    }
}

/// The tools the model can call, in the Realtime API's shape.
pub fn tools() -> Value {
    let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({
            "type": "function",
            "name": name,
            "description": desc,
            "parameters": {"type": "object", "properties": props, "required": required},
        })
    };
    let list = json!({"type": "string", "description": "Which list; leave out for the first list (usually Shopping)."});
    let items = json!({"type": "array", "items": {"type": "string"}});
    let person = json!({"type": "string", "description": "A family member's name, or \"me\" for whoever is talking; leave out for everyone or the family."});
    json!([
        f(
            "read_list",
            "What's on a list (not yet ticked off).",
            json!({"list": list}),
            &[]
        ),
        f(
            "add_to_list",
            "Add things to a list.",
            json!({"items": items, "list": list}),
            &["items"]
        ),
        f(
            "tick_off",
            "Tick things off a list (bought or done).",
            json!({"items": items, "list": list}),
            &["items"]
        ),
        f(
            "remove_from_list",
            "Take things off a list that were added by mistake.",
            json!({"items": items, "list": list}),
            &["items"]
        ),
        f(
            "list_reminders",
            "The reminders still to do.",
            json!({}),
            &[]
        ),
        f(
            "add_reminder",
            "Set a reminder. It pings the person's phone (everyone's if for the family) and shows on the fridge.",
            json!({
                "text": {"type": "string"},
                "when": {"type": "string", "description": "Local time, YYYY-MM-DDTHH:MM"},
                "person": person,
                "repeat": {"type": "string", "enum": ["never", "daily", "weekdays", "weekly", "monthly"]},
            }),
            &["text", "when"],
        ),
        f(
            "complete_reminder",
            "Tick a reminder off.",
            json!({"text": {"type": "string", "description": "Words from the reminder"}}),
            &["text"]
        ),
        f(
            "get_agenda",
            "The family calendar for some days.",
            json!({
                "date": {"type": "string", "description": "First day, YYYY-MM-DD; leave out for today"},
                "days": {"type": "integer", "minimum": 1, "maximum": 14},
            }),
            &[],
        ),
        f(
            "add_event",
            "Put something on the family's Google Calendar.",
            json!({
                "title": {"type": "string"},
                "start": {"type": "string", "description": "Local start, YYYY-MM-DDTHH:MM; or YYYY-MM-DD for all day"},
                "duration_minutes": {"type": "integer", "minimum": 5, "maximum": 1440},
                "person": person,
            }),
            &["title", "start"],
        ),
        f(
            "who_is_talking",
            "Who Argus thinks is talking right now (by their phone, or by voice on the fridge).",
            json!({}),
            &[]
        ),
        f(
            "get_weather",
            "The weather now and the next days at the house.",
            json!({}),
            &[]
        ),
        f(
            "house_status",
            "The garage door and room temperatures.",
            json!({}),
            &[]
        ),
    ])
}

/// The session sent with each call: model, voice, instructions, tools.
pub fn session(settings: &Settings, instructions: String) -> Value {
    json!({
        "type": "realtime",
        "model": settings.model,
        "instructions": instructions,
        "audio": {
            "input": {
                "transcription": {"model": "gpt-4o-mini-transcribe"},
                // The tablet or phone plays Argus out loud a hand's width
                // from its own mic: far-field noise reduction, and a VAD
                // that needs a clear voice. The browser also mutes the mic
                // while Argus talks (see static/voice.js), so its own voice
                // can't cut it off.
                "noise_reduction": {"type": "far_field"},
                "turn_detection": {
                    "type": "server_vad",
                    "threshold": 0.6,
                    "silence_duration_ms": 600,
                },
            },
            "output": {"voice": settings.voice},
        },
        "tools": tools(),
        "tool_choice": "auto",
    })
}

/// The GPT-Live session for a call from the app or the fridge. GPT-Live
/// does the talking; the tools go to a helper model ([`LIVE_HELPER`]),
/// which is told the same things about the house. The browser runs the
/// helper's tool calls through `POST /api/voice/tool`, as with Realtime.
pub fn live_session(settings: &Settings, instructions: String) -> Value {
    json!({
        "model": LIVE_MODEL,
        "instructions": format!(
            "{instructions}\n\
             Anything about lists, reminders, the calendar, the weather or the house goes \
             to your helper, which has the tools; say a few words while it works if it \
             takes a moment."
        ),
        "audio": {"output": {"voice": settings.voice}},
        "delegation": {
            "type": "responses",
            "responses": {
                "model": LIVE_HELPER,
                "instructions": format!(
                    "You do the work behind Argus's voice: use the tools to answer or to \
                     change lists, reminders and the calendar, then reply in a sentence the \
                     voice can say. Never guess what a tool would say.\n\n{instructions}"
                ),
                "tools": live_tools(),
                "tool_choice": "auto",
                "parallel_tool_calls": true,
            },
        },
    })
}

/// The tools in the shape Responses takes (the same as Realtime's, with
/// `strict` off: the schemas have optional fields).
pub fn live_tools() -> Value {
    let mut t = tools();
    if let Some(a) = t.as_array_mut() {
        for f in a {
            f["strict"] = json!(false);
        }
    }
    t
}

/// What the model is told at the start of each call.
pub fn instructions(
    now_ms: i64,
    tz: Tz,
    speaker: &Speaker,
    people: &[crate::home::Person],
    lists: &[String],
) -> String {
    let now = tz
        .timestamp_millis_opt(now_ms)
        .single()
        .map(|t| t.format("%A %-d %B %Y, %-I:%M %p").to_string())
        .unwrap_or_default();
    let family = if people.is_empty() {
        "Nobody has been added to the household yet.".to_string()
    } else {
        let names: Vec<String> = people
            .iter()
            .map(|p| format!("{} ({:?})", p.name, p.role).to_lowercase())
            .collect();
        format!("The family: {}.", names.join(", "))
    };
    let who = match (&speaker.person, speaker.device.as_deref()) {
        (Some((_, name)), _) => format!("You're talking with {name}, on their phone."),
        (None, Some("fridge")) if speaker.voices => {
            "You're on the kitchen tablet on the fridge; anyone in the family may be \
             talking. Argus recognises voices: when someone says \"me\" or \"my\", pass \
             person \"me\" and Argus fills in who it is; the tool's answer says who it \
             chose, so say the name back (\"Done, that's on your reminders, Sarah\"). \
             Use who_is_talking if you need to know. If Argus can't tell, ask their name."
                .into()
        }
        (None, Some("fridge")) => {
            "You're on the kitchen tablet on the fridge; anyone in the family may be \
             talking. Ask their name only when it matters (whose reminder or event)."
                .into()
        }
        (None, Some(_)) => "You're on a family phone; you don't know whose.".into(),
        (None, None) => "You're on the household computer.".into(),
    };
    format!(
        "You are Argus, the friendly voice of this family's home. Speak naturally and \
         briefly: one or two short sentences, warm, no lists read aloud unless asked. \
         Use Australian English.\n\
         It is {} in the house ({}).\n{family}\n{who}\n\
         The lists are: {}.\n\
         Use the tools for anything about lists, reminders, the calendar, the weather or \
         the house; never guess. Give times to tools as local times like 2026-12-21T19:00. \
         When something is done, say so in a few words (\"Added milk.\"). You can't open or \
         close the garage door or see the cameras yet; say so kindly if asked.",
        now,
        tz.name(),
        if lists.is_empty() {
            "none yet".to_string()
        } else {
            lists.join(", ")
        },
    )
}

/// "2026-12-21T19:00" (or with seconds) in the house's time zone → ms.
pub fn local_ms(s: &str, tz: Tz) -> Option<i64> {
    let s = s.trim().trim_end_matches('Z');
    let n = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S"))
        .ok()?;
    tz.from_local_datetime(&n)
        .earliest()
        .map(|t| t.timestamp_millis())
}

/// Matches spoken words to things on a list or reminders: exact, then
/// contained either way, case ignored.
pub fn best_match<'a>(
    want: &str,
    among: impl Iterator<Item = (&'a str, &'a str)> + Clone,
) -> Option<&'a str> {
    let w = want.trim().to_lowercase();
    if w.is_empty() {
        return None;
    }
    among
        .clone()
        .find(|(_, t)| t.to_lowercase() == w)
        .or_else(|| {
            among.clone().find(|(_, t)| {
                let t = t.to_lowercase();
                t.contains(&w) || w.contains(&t)
            })
        })
        .map(|(id, _)| id)
}

pub mod tool {
    //! Running a tool call as the person speaking.

    use super::*;
    use crate::http::AppState;

    pub(crate) fn person_id(
        st: &AppState,
        speaker: &Speaker,
        name: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else {
            return Ok(None);
        };
        let lower = name.to_lowercase();
        if matches!(lower.as_str(), "me" | "i" | "my" | "myself" | "mine") {
            return speaker
                .me()
                .map(|(id, _)| Some(id.to_owned()))
                .context("Argus can't tell who's talking; ask their name and use it");
        }
        if matches!(lower.as_str(), "family" | "everyone" | "all" | "us") {
            return Ok(None);
        }
        let people = st.home.as_ref().map(|h| h.people()).unwrap_or_default();
        people
            .iter()
            .find(|p| p.name.to_lowercase() == lower)
            .or_else(|| {
                people
                    .iter()
                    .find(|p| p.name.to_lowercase().starts_with(&lower))
            })
            .map(|p| Some(p.id.clone()))
            .with_context(|| format!("there's nobody called {name} in the household"))
    }

    pub(crate) fn person_name(st: &AppState, id: Option<&str>) -> Option<String> {
        st.home.as_ref()?.person(id?).map(|p| p.name)
    }

    fn pick_list(st: &AppState, name: Option<&str>) -> Result<crate::lists::List> {
        let lists = st.lists.as_ref().context("lists aren't on")?.all().0;
        let want = name
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty());
        let found = match want {
            None => lists.first().cloned(),
            Some(w) => lists
                .iter()
                .find(|l| l.name.to_lowercase() == w)
                .or_else(|| {
                    lists.iter().find(|l| {
                        let n = l.name.to_lowercase();
                        n.contains(&w) || w.contains(&n)
                    })
                })
                .cloned(),
        };
        found.with_context(|| {
            let names: Vec<_> = lists.iter().map(|l| l.name.as_str()).collect();
            format!(
                "there's no list like that; the lists are {}",
                names.join(", ")
            )
        })
    }

    fn items(args: &Value) -> Vec<String> {
        match args.get("items") {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Some(Value::String(s)) => crate::lists::split_items(s),
            _ => Vec::new(),
        }
    }

    fn tz(st: &AppState) -> Tz {
        st.reminders
            .as_ref()
            .map(|r| r.tz())
            .unwrap_or(chrono_tz::UTC)
    }

    pub(crate) fn when_words(ms: i64, tz: Tz) -> String {
        tz.timestamp_millis_opt(ms)
            .single()
            .map(|t| t.format("%a %-d %b %-I:%M %p").to_string())
            .unwrap_or_default()
    }

    /// Where a person's new events go: their calendar, else the family's,
    /// else any that Argus can write to.
    pub(crate) fn pick_calendar(
        c: &crate::calendar::Calendars,
        person: Option<&str>,
    ) -> Result<crate::calendar::Calendar> {
        let mut cals = c.calendars();
        cals.retain(|x| x.can_write);
        cals.iter()
            .find(|x| x.person.as_deref() == person)
            .or_else(|| cals.iter().find(|x| x.person.is_none()))
            .or_else(|| cals.first())
            .cloned()
            .context("Argus can't add to any calendar yet")
    }

    /// Runs one tool; the answer is JSON for the model to speak from.
    pub async fn run(
        st: &AppState,
        speaker: &Speaker,
        name: &str,
        args: &Value,
        now: i64,
    ) -> Result<Value> {
        let by = speaker
            .assistant
            .clone()
            .or_else(|| speaker.me().map(|p| p.0.to_owned()));
        let tz = tz(st);
        let s = |k: &str| args.get(k).and_then(Value::as_str);
        match name {
            "who_is_talking" => Ok(speaker.json()),
            "read_list" => {
                let l = pick_list(st, s("list"))?;
                let open: Vec<&str> = l
                    .items
                    .iter()
                    .filter(|i| !i.done)
                    .map(|i| i.text.as_str())
                    .collect();
                Ok(json!({ "list": l.name, "items": open }))
            }
            "add_to_list" => {
                let l = pick_list(st, s("list"))?;
                let things = items(args);
                anyhow::ensure!(!things.is_empty(), "add what?");
                let added = st
                    .lists
                    .as_ref()
                    .context("lists aren't on")?
                    .add_items(&l.id, &things.join(", "), by, now)?
                    .context("that list has gone")?;
                let names: Vec<&str> = added.iter().map(|i| i.text.as_str()).collect();
                Ok(json!({ "list": l.name, "added": names }))
            }
            "tick_off" | "remove_from_list" => {
                let l = pick_list(st, s("list"))?;
                let lists = st.lists.as_ref().context("lists aren't on")?;
                let (mut done, mut missing) = (Vec::new(), Vec::new());
                for want in items(args) {
                    let open = l
                        .items
                        .iter()
                        .filter(|i| name == "remove_from_list" || !i.done)
                        .map(|i| (i.id.as_str(), i.text.as_str()));
                    match best_match(&want, open) {
                        Some(id) => {
                            let text = l
                                .items
                                .iter()
                                .find(|i| i.id == id)
                                .map(|i| i.text.clone())
                                .unwrap_or_default();
                            if name == "tick_off" {
                                let edit = crate::lists::ItemEdit {
                                    done: Some(true),
                                    ..Default::default()
                                };
                                lists.edit_item(&l.id, id, &edit, now)?;
                            } else {
                                lists.remove_item(&l.id, id)?;
                            }
                            done.push(text);
                        }
                        None => missing.push(want),
                    }
                }
                Ok(json!({ "list": l.name, "done": done, "not_on_the_list": missing }))
            }
            "list_reminders" => {
                let r = st.reminders.as_ref().context("reminders aren't on")?;
                let open: Vec<Value> = r
                    .list(now)
                    .0
                    .iter()
                    .take(20)
                    .map(|x| {
                        json!({
                            "text": x.text,
                            "when": when_words(x.due_ms, tz),
                            "for": person_name(st, x.person.as_deref()).unwrap_or("everyone".into()),
                            "repeat": x.repeat,
                            "due_now": x.due_ms <= now,
                        })
                    })
                    .collect();
                Ok(json!({ "reminders": open }))
            }
            "add_reminder" => {
                let r = st.reminders.as_ref().context("reminders aren't on")?;
                let due = s("when")
                    .and_then(|w| local_ms(w, tz))
                    .context("when should it be? (a local time like 2026-12-21T19:00)")?;
                anyhow::ensure!(due > now - 60_000, "that time has already passed");
                let person = match s("person") {
                    Some(p) => person_id(st, speaker, Some(p))?,
                    None => None,
                };
                let repeat = s("repeat")
                    .map(|x| serde_json::from_value(json!(x)))
                    .transpose()
                    .context("repeat is never, daily, weekdays, weekly or monthly")?;
                let x = r.add(
                    &crate::reminders::ReminderEdit {
                        text: s("text").map(str::to_owned),
                        due_ms: Some(due),
                        person: Some(person),
                        repeat,
                        done: None,
                    },
                    by,
                    now,
                )?;
                Ok(json!({
                    "set": x.text,
                    "when": when_words(x.due_ms, tz),
                    "for": person_name(st, x.person.as_deref()).unwrap_or("everyone".into()),
                }))
            }
            "complete_reminder" => {
                let r = st.reminders.as_ref().context("reminders aren't on")?;
                let open = r.list(now).0;
                let id = best_match(
                    s("text").unwrap_or(""),
                    open.iter().map(|x| (x.id.as_str(), x.text.as_str())),
                )
                .context("no reminder like that")?;
                let x = r
                    .edit(
                        id,
                        &crate::reminders::ReminderEdit {
                            done: Some(true),
                            ..Default::default()
                        },
                        now,
                    )?
                    .context("that reminder has gone")?;
                Ok(json!({
                    "done": x.text,
                    "next": (x.done_ms.is_none()).then(|| when_words(x.due_ms, tz)),
                }))
            }
            "get_agenda" => {
                let c = st.calendar.as_ref().context("the calendar isn't on")?;
                anyhow::ensure!(
                    c.status().connected,
                    "Google Calendar isn't connected yet (Set up, on the computer)"
                );
                let day = match s("date") {
                    Some(d) => NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d")
                        .context("date should look like 2026-12-21")?,
                    None => tz
                        .timestamp_millis_opt(now)
                        .single()
                        .context("clock")?
                        .date_naive(),
                };
                let days = args
                    .get("days")
                    .and_then(Value::as_i64)
                    .unwrap_or(1)
                    .clamp(1, 14);
                let start = local_ms(&format!("{day}T00:00"), tz).context("that day")?;
                let end = local_ms(
                    &format!("{}T00:00", day + chrono::Days::new(days as u64)),
                    tz,
                )
                .context("that day")?;
                let events: Vec<Value> = c
                    .events(start, end)
                    .into_iter()
                    .filter(|e| {
                        !e.all_day
                            || e.start_day.as_deref().is_some_and(|d| {
                                d < &*format!("{}", day + chrono::Days::new(days as u64))
                            })
                    })
                    .take(40)
                    .map(|e| {
                        json!({
                            "title": e.title,
                            "when": if e.all_day {
                                format!("all day {}", e.start_day.clone().unwrap_or_default())
                            } else {
                                when_words(e.start_ms, tz)
                            },
                            "until": (!e.all_day).then(|| when_words(e.end_ms, tz)),
                            "where": e.location,
                            "whose": person_name(st, e.person.as_deref()).unwrap_or("family".into()),
                        })
                    })
                    .collect();
                Ok(json!({ "from": day.to_string(), "days": days, "events": events }))
            }
            "add_event" => {
                let c = st.calendar.as_ref().context("the calendar isn't on")?;
                let person = match s("person") {
                    Some(p) => person_id(st, speaker, Some(p))?,
                    None => None,
                };
                let cal = pick_calendar(c, person.as_deref())?;
                let start = s("start").context("when does it start?")?.trim();
                let mut edit = crate::calendar::EventEdit {
                    calendar: Some(cal.id.clone()),
                    title: s("title").map(str::to_owned),
                    ..Default::default()
                };
                if start.len() == 10 {
                    NaiveDate::parse_from_str(start, "%Y-%m-%d").context("that date")?;
                    edit.all_day = Some(true);
                    edit.start_day = Some(start.to_owned());
                } else {
                    let a = local_ms(start, tz).context("start should be like 2026-12-21T19:00")?;
                    let mins = args
                        .get("duration_minutes")
                        .and_then(Value::as_i64)
                        .unwrap_or(60);
                    edit.start_ms = Some(a);
                    edit.end_ms = Some(a + mins * 60_000);
                }
                let e = c.create(&edit).await?;
                Ok(json!({
                    "added": e.title,
                    "when": if e.all_day { e.start_day.unwrap_or_default() } else { when_words(e.start_ms, tz) },
                    "calendar": cal.name,
                }))
            }
            "get_weather" => {
                let h = st.home.as_ref().context("the household isn't on")?;
                let w = h
                    .weather(now)
                    .await
                    .map_err(anyhow::Error::msg)?
                    .context("the house's place isn't set, so there's no weather")?;
                let days: Vec<Value> = w
                    .days
                    .iter()
                    .take(5)
                    .map(|d| {
                        json!({
                            "day": tz.timestamp_millis_opt(d.t_ms + 12 * 3_600_000).single().map(|t| t.format("%A").to_string()),
                            "sky": sky_words(d.code),
                            "max": d.max.round(),
                            "min": d.min.round(),
                            "rain_chance": d.rain,
                        })
                    })
                    .collect();
                Ok(json!({
                    "place": w.place,
                    "now": {"temp": w.now.temp.round(), "sky": sky_words(w.now.code)},
                    "days": days,
                }))
            }
            "house_status" => {
                let garage = st.garage.as_ref().map(|g| {
                    let v = g.status();
                    json!({
                        "set_up": v.get("configured").cloned().unwrap_or(json!(false)),
                        "state": v.get("phase").cloned().unwrap_or(Value::Null),
                    })
                });
                let rooms: Vec<Value> = st
                    .sensors
                    .as_ref()
                    .map(|x| {
                        x.list(now)
                            .into_iter()
                            .filter_map(|v| {
                                let t = v.reading.as_ref()?.temperature?;
                                Some(json!({ "room": v.name, "temp": (t * 10.0).round() / 10.0 }))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!({ "garage": garage, "rooms": rooms }))
            }
            other => bail!("Argus has no tool called {other}"),
        }
    }
}

pub mod http {
    //! The voice routes (see the module docs).

    use std::sync::Arc;

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use serde_json::{Value, json};

    use super::{SettingsEdit, Speaker, Voice};
    use crate::http::{AppState, DeviceId, Role};

    fn voice(st: &AppState) -> Result<&Arc<Voice>, (StatusCode, &'static str)> {
        st.voice
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "voice is not enabled"))
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    /// Who's asking: the phone's person, and what kind of device.
    pub fn speaker(st: &AppState, device: Option<axum::Extension<DeviceId>>) -> Speaker {
        let key = device
            .as_ref()
            .map_or_else(|| "main".to_owned(), |d| d.0.0.clone());
        let mut who = device_speaker(st, device);
        if who.person.is_none()
            && let Some(v) = st.voices.as_ref().filter(|v| v.listening())
        {
            who.voices = true;
            who.heard = heard(st, v.heard(&key, now_ms()));
        }
        who
    }

    /// What a device heard, as [`Speaker::heard`].
    fn heard(st: &AppState, h: Option<crate::voices::Heard>) -> Option<(String, String, bool)> {
        let h = h?;
        let name = h.name.clone().or_else(|| {
            st.home
                .as_ref()?
                .person(h.person.as_deref()?)
                .map(|p| p.name)
        });
        let sure = match h.level {
            crate::voices::Level::Sure => true,
            crate::voices::Level::Probably => false,
            crate::voices::Level::Unknown => return None,
        };
        Some((h.person?, name?, sure))
    }

    fn device_speaker(st: &AppState, device: Option<axum::Extension<DeviceId>>) -> Speaker {
        let Some(d) = device.and_then(|d| st.devices.as_ref()?.get(&d.0.0)) else {
            return Speaker::default();
        };
        let person = d
            .person
            .as_deref()
            .and_then(|p| st.home.as_ref()?.person(p))
            .map(|p| (p.id, p.name));
        let kind = serde_json::to_value(d.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned));
        Speaker {
            person,
            device: kind,
            ..Default::default()
        }
    }

    pub async fn status(State(st): State<AppState>) -> Response {
        match voice(&st) {
            Ok(v) => Json(v.status()).into_response(),
            Err(r) => r.into_response(),
        }
    }

    pub async fn put_settings(
        State(st): State<AppState>,
        axum::Extension(role): axum::Extension<Role>,
        Json(e): Json<SettingsEdit>,
    ) -> Response {
        if role != Role::Admin {
            return (
                StatusCode::FORBIDDEN,
                "only the main token can set up voice",
            )
                .into_response();
        }
        let v = match voice(&st) {
            Ok(v) => v,
            Err(r) => return r.into_response(),
        };
        match v.edit(&e) {
            Ok(s) => Json(s).into_response(),
            Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        }
    }

    pub async fn call(
        State(st): State<AppState>,
        device: Option<axum::Extension<DeviceId>>,
        axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
        offer: String,
    ) -> Response {
        let v = match voice(&st) {
            Ok(v) => v,
            Err(r) => return r.into_response(),
        };
        let live = super::is_live(&v.settings().model);
        // GPT-Live bills a waiting call by the minute: no warm-ups. The
        // header tells the browser which kind of call this is.
        if live && q.get("warm").is_some_and(|w| w == "1") {
            return (
                StatusCode::CONFLICT,
                [("x-argus-voice", "live")],
                "GPT-Live calls aren't warmed up",
            )
                .into_response();
        }
        let who = speaker(&st, device);
        let people = st.home.as_ref().map(|h| h.people()).unwrap_or_default();
        let lists: Vec<String> = st
            .lists
            .as_ref()
            .map(|l| l.all().0.into_iter().map(|l| l.name).collect())
            .unwrap_or_default();
        let tz = st
            .reminders
            .as_ref()
            .map(|r| r.tz())
            .unwrap_or(chrono_tz::UTC);
        let settings = v.settings();
        let instructions = super::instructions(now_ms(), tz, &who, &people, &lists);
        let session = if live {
            super::live_session(&settings, instructions)
        } else {
            super::session(&settings, instructions)
        };
        let answer = if settings.relay {
            v.relay_call(&offer, &session, live).await
        } else if live {
            v.live_call(&offer, &session).await
        } else {
            v.call(&offer, &session).await
        };
        let kind = if live { "live" } else { "realtime" };
        let relay = if settings.relay { "1" } else { "0" };
        match answer {
            Ok(answer) => (
                [
                    ("content-type", "application/sdp"),
                    ("x-argus-voice", kind),
                    ("x-argus-relay", relay),
                ],
                answer,
            )
                .into_response(),
            Err(e) => (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
        }
    }

    #[derive(serde::Deserialize)]
    pub struct ToolCall {
        name: String,
        /// The model sends its arguments as a JSON string.
        #[serde(default)]
        arguments: Value,
    }

    pub async fn tool(
        State(st): State<AppState>,
        device: Option<axum::Extension<DeviceId>>,
        Json(c): Json<ToolCall>,
    ) -> Response {
        let key = device
            .as_ref()
            .map_or_else(|| "main".to_owned(), |d| d.0.0.clone());
        let mut who = speaker(&st, device);
        // The sentence that asked for this may still be being recognised.
        if who.voices
            && let Some(v) = &st.voices
        {
            let h = v
                .heard_now(&key, now_ms(), std::time::Duration::from_millis(1500))
                .await;
            who.heard = heard(&st, h);
        }
        let args = match &c.arguments {
            Value::String(s) => serde_json::from_str(s).unwrap_or(json!({})),
            Value::Null => json!({}),
            v => v.clone(),
        };
        let out = match super::tool::run(&st, &who, &c.name, &args, now_ms()).await {
            Ok(v) => v,
            // The model hears what went wrong, and can say so.
            Err(e) => json!({ "error": format!("{e:#}") }),
        };
        tracing::info!(tool = %c.name, ok = out.get("error").is_none(), "voice tool");
        Json(json!({ "output": out.to_string() })).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_calls_hand_the_tools_to_the_helper() {
        let s = Settings {
            model: LIVE_MODEL.into(),
            ..Settings::default()
        };
        assert!(is_live(&s.model) && !is_live(DEFAULT_MODEL));
        let v = live_session(&s, "It is Monday.".into());
        assert_eq!(v["model"], LIVE_MODEL);
        assert_eq!(v["audio"]["output"]["voice"], DEFAULT_VOICE);
        let d = &v["delegation"];
        assert_eq!(d["type"], "responses");
        assert_eq!(d["responses"]["model"], LIVE_HELPER);
        assert!(
            d["responses"]["instructions"]
                .as_str()
                .unwrap()
                .contains("It is Monday.")
        );
        let names: Vec<&str> = d["responses"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"read_list"));
        // GPT-Live's own session has no tools: the helper has them.
        assert!(v.get("tools").is_none());
    }

    #[test]
    fn local_times_and_matching() {
        let perth = chrono_tz::Australia::Perth;
        assert_eq!(local_ms("2026-12-21T19:00", perth), Some(1_797_850_800_000));
        assert!(local_ms("tomorrow", perth).is_none());
        let items = [("1", "Milk"), ("2", "Sausages for the BBQ"), ("3", "Eggs")];
        assert_eq!(best_match("milk", items.iter().copied()), Some("1"));
        assert_eq!(best_match("sausages", items.iter().copied()), Some("2"));
        assert_eq!(best_match("bread", items.iter().copied()), None);
    }

    #[test]
    fn settings_check_keys_and_models() {
        let dir = tempfile::tempdir().unwrap();
        let v = Voice::open(dir.path(), API_URL).unwrap();
        assert_eq!(v.status()["configured"], false);
        assert!(
            v.edit(&SettingsEdit {
                api_key: Some("hello".into()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            v.edit(&SettingsEdit {
                model: Some("gpt-9".into()),
                ..Default::default()
            })
            .is_err()
        );
        let s = v
            .edit(&SettingsEdit {
                api_key: Some(" sk-proj-abcdefghijklmnopqrstuvwxyz ".into()),
                model: Some("gpt-realtime-2.1-mini".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(s["configured"], true);
        assert!(s.get("api_key").is_none());
        let again = Voice::open(dir.path(), API_URL).unwrap();
        assert_eq!(again.settings().model, "gpt-realtime-2.1-mini");
        v.edit(&SettingsEdit {
            api_key: Some(String::new()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(v.status()["configured"], false);
    }

    #[test]
    fn the_model_is_told_who_and_when() {
        let perth = chrono_tz::Australia::Perth;
        let sarah = crate::home::Person {
            id: "p2".into(),
            name: "Sarah".into(),
            colour: "green".into(),
            role: crate::home::PersonRole::Adult,
            created_ms: 0,
        };
        let who = Speaker {
            person: Some(("p2".into(), "Sarah".into())),
            device: Some("phone".into()),
            ..Default::default()
        };
        let t = instructions(
            1_797_637_200_000,
            perth,
            &who,
            &[sarah],
            &["Shopping".into()],
        );
        assert!(t.contains("Saturday 19 December 2026, 7:40 AM"), "{t}");
        assert!(t.contains("talking with Sarah"));
        assert!(t.contains("sarah (adult)"));
        assert!(t.contains("The lists are: Shopping."));
        let s = session(&Settings::default(), t);
        assert_eq!(s["model"], DEFAULT_MODEL);
        assert_eq!(s["audio"]["output"]["voice"], DEFAULT_VOICE);
        assert!(s["tools"].as_array().unwrap().len() >= 10);
    }
}
