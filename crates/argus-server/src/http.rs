//! HTTP API, live frame stream and the browser app.
//!
//! * `GET /api/cameras`: cameras, their streams, codec strings and sizes.
//! * `GET /api/cameras/{camera}/still`: a small, recent JPEG of a
//!   camera, with its age in `x-argus-age-ms`.
//! * `GET /api/live/{camera}/{stream}`: WebSocket carrying the
//!   [`argus_proto`] messages: a config text message, then binary frames
//!   starting with a keyframe. The client may send pings to sync clocks.
//! * `GET /api/recordings?stream=sub&from=MS&to=MS`: recorded spans per
//!   camera, for a timeline.
//! * `GET /api/events?from=MS&to=MS&cameras=a,b`: events (camera, start,
//!   end, source, label), for the map.
//! * `GET /api/events/search?q=...&from=MS&to=MS&cameras=a,b&smart=1`:
//!   events by summary, label and camera, with their stills
//!   (`/api/media/events/{id}/{n}.jpg`).
//! * `GET /api/seek?t=MS&stream=sub&cameras=a,b`: for each camera, the init
//!   segment and the GOP containing `t` (chunk key and byte range).
//! * `GET /api/media/{key}`: an init segment or chunk file, with `Range`.
//! * `GET /api/replay?t=MS&stream=sub&cameras=a,b`: WebSocket, synced replay
//!   of several cameras (see [`crate::replay`]).
//! * `GET /api/info`: who the caller is (`admin` or `device`), the
//!   configured `public_url`, and for a device token the device (its kind,
//!   `phone` or `fridge`, and its person), for the viewer.
//! * `GET /api/devices`, `POST /api/devices` (`{"name": ...}`),
//!   `PUT /api/devices/{id}` (`{"name", "kind", "person"}`, each optional),
//!   `DELETE /api/devices/{id}`: phones added by QR code (main token only).
//! * `POST /api/devices/pair` (`{"code": ..., "name": ...}`): approves the
//!   app showing that pairing code (main token only).
//! * `POST /api/pair` (`{"name": ...}`), `GET /api/pair/{secret}`: a
//!   signed-out app gets a pairing code to show, then asks until it is
//!   approved and collects its token. No token needed (see
//!   [`crate::devices`]).
//! * `GET /api/plan`, `PUT /api/plan`, `POST /api/plan/commands`,
//!   `POST /api/plan/assets`, `GET /api/plan/assets/{id}`: the floor plan
//!   (see [`crate::plan`] and docs/plan-commands.md).
//! * `POST /api/plan/import` (`{asset, level}`) with `GET
//!   /api/plan/import/{job}` to follow it, `POST /api/plan/ask`
//!   (`{text, level}`): the agent drafts plan commands (main token only;
//!   nothing is saved until the editor sends them).
//! * `/api/push/...`, `/api/alerts/...`, `/api/brief`: notifications,
//!   alert rules and the daily brief (see [`crate::alerts_api`]).
//! * `GET /api/agent/status`: whether a model is set up; spending for the
//!   main token.
//! * `PUT /api/agent/plan-model` (`{model}`): the model for floor plan
//!   work, if not the configured one (main token only).
//! * `GET /api/agent/spend?days=30&day=YYYY-MM-DD`: model spend per local
//!   day, by feature and camera (main token only; see [`crate::spend`]).
//! * `GET /api/storage`: what recordings take on disk and in object storage,
//!   and the room left; `PUT` (`{full_days}`) sets for how long everything
//!   is kept at full resolution (main token only; see [`crate::storage`]).
//! * `/api/zigbee/...`: Argus's Zigbee network (see [`crate::zigbee`]).
//! * `/api/sensors/...`: sensor readings and history (see [`crate::sensors`]).
//! * `/api/home/...`, `GET /api/weather`: the household and the forecast
//!   for the fridge screen (see [`crate::home`]).
//! * `/api/lists/...`, `/api/reminders/...`: the family's lists and
//!   reminders (see [`crate::lists`], [`crate::reminders`]).
//! * `/api/voice/...`: talking to Argus (see [`crate::voice`]).
//! * `/api/wake/...`: the "Hi Argus" wake word (see [`crate::wake`]).
//! * `GET /api/doorbell`: doorbell presses (see [`crate::doorbell`]).
//! * `/api/greeter/...`: answering the door (see [`crate::greeter`]).
//! * `/api/zones/...`: what counts as an event on each camera: kinds,
//!   zones and limits (see [`crate::zones`]).
//! * `/api/calendar/...`: the family calendar, kept in Google (see
//!   [`crate::calendar`]).
//! * `/api/garage/...`: the garage door: state, open, close, stop (any
//!   token; see [`crate::garage`]).
//! * `/api/assistants/...`: other agents that may use this house (main
//!   token only; see [`crate::assistants`]).
//! * `POST /api/mcp`: the MCP server those agents use, with their own keys
//!   (see [`crate::mcp`]).
//! * Anything else: static files from `[http] web_root` (the browser app),
//!   if configured. These need no token; the API does.
//!
//! Auth: with a token configured, every API request needs
//! `Authorization: Bearer <token>`, or `?token=<token>` (browsers can't set
//! headers on WebSockets). The main token is the admin; a device token
//! (see [`crate::devices`]) can view everything but not manage devices.
//!
//! Each viewer has a bounded queue. If it fills (slow network, background
//! tab), frames are dropped until the next keyframe, so the viewer resumes
//! cleanly and never holds up recording or other viewers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use argus_proto::{ClientText, FrameHeader, ServerText};
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use bytes::{BufMut, Bytes, BytesMut};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info};

use crate::live::{Live, LiveStream};
use crate::recorder::StreamEvent;

/// Frames a viewer may have queued before it starts dropping to the next
/// keyframe: a few seconds of video.
pub const CLIENT_QUEUE: usize = 90;

#[derive(Clone)]
pub struct AppState {
    pub live: Arc<Live>,
    pub token: Option<Arc<str>>,
    /// Directory with the built browser app, served at `/`.
    pub web_root: Option<Arc<PathBuf>>,
    /// Recordings, for replay. None disables the replay routes.
    pub recordings: Option<Recordings>,
    /// Per-device tokens. None: only the main token works.
    pub devices: Option<Arc<crate::devices::Devices>>,
    /// The address phones reach this server at (`[http] public_url`).
    pub public_url: Option<Arc<str>>,
    /// The floor plan. None disables the plan routes.
    pub plan: Option<Arc<crate::plan::PlanStore>>,
    /// The model, if `[agent]` is configured.
    pub agent: Option<Arc<crate::agent::AgentHandle>>,
    /// Notifications, alert rules and briefs.
    pub alerts: Option<Arc<crate::alerts_api::AlertsState>>,
    /// Where to get a camera's picture now, by camera name (for
    /// calibration). None, or a camera missing: no snapshots.
    pub snapshots:
        Option<Arc<std::collections::HashMap<String, Arc<dyn crate::stills::StillSource>>>>,
    /// Argus's Zigbee network. None disables the zigbee routes.
    pub zigbee: Option<Arc<crate::zigbee::Zigbee>>,
    /// Sensor readings and history (with Zigbee).
    pub sensors: Option<Arc<crate::sensors::Sensors>>,
    /// The garage door. None: `GET /api/garage` says it isn't configured.
    pub garage: Option<Arc<crate::garage::Garage>>,
    /// The household: people, fridge settings, weather. None disables
    /// the home routes.
    pub home: Option<Arc<crate::home::Home>>,
    /// The family calendar (Google). None disables the calendar routes.
    pub calendar: Option<Arc<crate::calendar::Calendars>>,
    /// The family's lists. None disables the list routes.
    pub lists: Option<Arc<crate::lists::Lists>>,
    /// Reminders. None disables the reminder routes.
    pub reminders: Option<Arc<crate::reminders::Reminders>>,
    /// Talking to Argus (OpenAI Realtime). None disables the voice routes.
    pub voice: Option<Arc<crate::voice::Voice>>,
    /// Doorbell presses. None disables `/api/doorbell`.
    pub doorbell: Option<Arc<crate::doorbell::Doorbell>>,
    /// Answering the door. None disables `/api/greeter`.
    pub greeter: Option<Arc<crate::greeter::Greeter>>,
    /// The wake word. None disables its routes.
    pub wake: Option<Arc<crate::wake::Wake>>,
    pub faces: Option<Arc<crate::faces::Faces>>,
    pub voices: Option<Arc<crate::voices::Voices>>,
    /// What counts as an event, per camera. None disables `/api/zones`.
    pub zones: Option<Arc<crate::zones::Zones>>,
    /// Other agents that may use this house. None disables `/api/mcp`.
    pub assistants: Option<Arc<crate::assistants::Assistants>>,
}

/// Who made a request, set by the auth middleware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The main token (or no token configured).
    Admin,
    /// A device token: viewing only.
    Device,
}

/// The device a request came from (device tokens only).
#[derive(Clone, Debug)]
pub struct DeviceId(pub String);

/// Resolves when the caller's device is revoked; never for the main token.
/// WebSocket handlers race their session against it.
pub fn until_revoked(
    st: &AppState,
    device: Option<axum::Extension<DeviceId>>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let watch = device.and_then(|d| st.devices.clone().map(|s| (s, d.0.0)));
    async move {
        match watch {
            Some((devices, id)) => {
                devices.revoked(&id).await;
                info!(%id, "closing a revoked device's stream");
            }
            None => std::future::pending().await,
        }
    }
}

#[derive(Clone)]
pub struct Recordings {
    pub index: Arc<std::sync::Mutex<argus_store::Index>>,
    pub root: Arc<PathBuf>,
    /// Object storage, for chunks no longer on local disk.
    pub remote: Option<Arc<dyn object_store::ObjectStore>>,
    /// The cap on local recordings, in bytes (`[storage] local_budget_gb`).
    pub local_budget: Option<u64>,
    /// How long everything is kept at full resolution.
    pub keep: Option<Arc<crate::storage::Keep>>,
}

impl Recordings {
    pub fn media(&self) -> crate::replay::Media {
        crate::replay::Media {
            root: self.root.clone(),
            remote: self.remote.clone(),
        }
    }
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/api/cameras", get(cameras))
        .route("/api/live/{camera}/{stream}", get(live_ws))
        .route("/api/recordings", get(crate::replay::http::recordings))
        .route("/api/seek", get(crate::replay::http::seek))
        .route("/api/events", get(crate::replay::http::events))
        .route("/api/events/search", get(crate::search::search))
        .route("/api/detect/compare", get(crate::detect::http::compare))
        .route("/api/detect/tracks", get(crate::detect::http::tracks))
        .route(
            "/api/cameras/{camera}/still",
            get(crate::camstill::http::still),
        )
        .route(
            "/api/cameras/{camera}/snapshot",
            get(crate::detect::http::snapshot),
        )
        .route(
            "/api/plan/calibrate",
            axum::routing::post(crate::detect::http::calibrate),
        )
        .route("/api/media/{*key}", get(crate::replay::http::media))
        .route("/api/replay", get(crate::replay::http::replay_ws))
        .route("/api/info", get(info))
        .route("/api/devices", get(list_devices).post(create_device))
        .route(
            "/api/devices/{id}",
            axum::routing::put(edit_device).delete(revoke_device),
        )
        .route("/api/devices/pair", axum::routing::post(approve_pairing))
        .route(
            "/api/plan",
            get(crate::plan::get_plan).put(crate::plan::put_plan),
        )
        .route(
            "/api/plan/commands",
            axum::routing::post(crate::plan::post_commands),
        )
        .route(
            "/api/plan/assets",
            axum::routing::post(crate::plan::post_asset).layer(
                axum::extract::DefaultBodyLimit::max(crate::plan::MAX_ASSET_BYTES + 1024),
            ),
        )
        .route("/api/plan/assets/{id}", get(crate::plan::get_asset))
        .route("/api/agent/status", get(crate::agent::status))
        .route(
            "/api/agent/plan-model",
            axum::routing::put(crate::agent::put_plan_model),
        )
        .route("/api/agent/spend", get(crate::spend::get_spend))
        .route(
            "/api/storage",
            get(crate::storage::get_storage).put(crate::storage::put_storage),
        )
        .route("/api/push/key", get(crate::alerts_api::push_key))
        .route(
            "/api/push/subscribe",
            axum::routing::post(crate::alerts_api::subscribe)
                .delete(crate::alerts_api::unsubscribe),
        )
        .route(
            "/api/push/test",
            axum::routing::post(crate::alerts_api::push_test),
        )
        .route(
            "/api/alerts/rules",
            get(crate::alerts_api::list_rules).post(crate::alerts_api::add_rule),
        )
        .route(
            "/api/alerts/rules/{id}",
            axum::routing::put(crate::alerts_api::edit_rule).delete(crate::alerts_api::delete_rule),
        )
        .route(
            "/api/alerts/rules/{id}/test",
            axum::routing::post(crate::alerts_api::test_rule),
        )
        .route("/api/alerts/log", get(crate::alerts_api::alert_log))
        .route("/api/notes", get(crate::alerts_api::list_notes))
        .route("/api/notes/{id}", get(crate::alerts_api::get_note))
        .route("/api/brief", get(crate::alerts_api::get_brief))
        .route(
            "/api/brief/run",
            axum::routing::post(crate::alerts_api::run_brief),
        )
        .route(
            "/api/plan/import",
            axum::routing::post(crate::plan_import::import),
        )
        .route("/api/plan/import/{job}", get(crate::plan_import::progress))
        .route("/api/plan/ask", axum::routing::post(crate::plan_agent::ask))
        .route("/api/sensors", get(crate::sensors::http::list))
        .route(
            "/api/sensors/{ieee}/history",
            get(crate::sensors::http::history),
        )
        .route("/api/garage", get(crate::garage::http::status))
        .route(
            "/api/garage/open",
            axum::routing::post(crate::garage::http::open),
        )
        .route(
            "/api/garage/close",
            axum::routing::post(crate::garage::http::close),
        )
        .route(
            "/api/garage/stop",
            axum::routing::post(crate::garage::http::stop),
        )
        .route(
            "/api/garage/cancel",
            axum::routing::post(crate::garage::http::cancel),
        )
        .route(
            "/api/garage/snooze",
            axum::routing::post(crate::garage::http::snooze).delete(crate::garage::http::unsnooze),
        )
        .route("/api/garage/stills/{id}", get(crate::garage::http::still))
        .route(
            "/api/garage/settings",
            get(crate::garage::setup::http::get)
                .put(crate::garage::setup::http::put)
                .delete(crate::garage::setup::http::delete),
        )
        .route(
            "/api/garage/settings/undo",
            axum::routing::post(crate::garage::setup::http::undo),
        )
        .route(
            "/api/garage/test",
            axum::routing::post(crate::garage::setup::http::test)
                .delete(crate::garage::setup::http::test_stop),
        )
        .route(
            "/api/garage/detections/{camera}",
            get(crate::garage::setup::http::detections).post(crate::garage::setup::http::detect_on),
        )
        .route("/api/home", get(crate::home::http::get))
        .route(
            "/api/home/settings",
            axum::routing::put(crate::home::http::put_settings),
        )
        .route(
            "/api/home/people",
            axum::routing::post(crate::home::http::add_person),
        )
        .route(
            "/api/home/people/{id}",
            axum::routing::put(crate::home::http::edit_person)
                .delete(crate::home::http::remove_person),
        )
        .route("/api/home/places", get(crate::home::http::places))
        .route("/api/weather", get(crate::home::http::weather))
        .route(
            "/api/lists",
            get(crate::lists::http::get).post(crate::lists::http::add_list),
        )
        .route(
            "/api/lists/{id}",
            axum::routing::put(crate::lists::http::rename_list)
                .delete(crate::lists::http::remove_list),
        )
        .route(
            "/api/lists/{id}/items",
            axum::routing::post(crate::lists::http::add_items),
        )
        .route(
            "/api/lists/{id}/items/{item}",
            axum::routing::put(crate::lists::http::edit_item)
                .delete(crate::lists::http::remove_item),
        )
        .route(
            "/api/lists/{id}/clear",
            axum::routing::post(crate::lists::http::clear),
        )
        .route(
            "/api/reminders",
            get(crate::reminders::http::get).post(crate::reminders::http::add),
        )
        .route(
            "/api/reminders/{id}",
            axum::routing::put(crate::reminders::http::edit).delete(crate::reminders::http::remove),
        )
        .route("/api/doorbell", get(crate::doorbell::http::status))
        .route("/api/greeter", get(crate::greeter::http::status))
        .route(
            "/api/greeter/settings",
            axum::routing::put(crate::greeter::http::put_settings),
        )
        .route(
            "/api/greeter/answer",
            axum::routing::post(crate::greeter::http::answer),
        )
        .route(
            "/api/greeter/test",
            axum::routing::post(crate::greeter::http::test),
        )
        .route("/api/voices", get(crate::voices::http::status))
        .route(
            "/api/voices/settings",
            axum::routing::put(crate::voices::http::put_settings),
        )
        .route(
            "/api/voices/model/fetch",
            axum::routing::post(crate::voices::http::fetch_model),
        )
        .route(
            "/api/voices/enrol/{person}",
            axum::routing::post(crate::voices::http::enrol_clip)
                .delete(crate::voices::http::enrol_cancel),
        )
        .route(
            "/api/voices/enrol/{person}/save",
            axum::routing::post(crate::voices::http::enrol_save),
        )
        .route(
            "/api/voices/people/{person}",
            axum::routing::delete(crate::voices::http::forget),
        )
        .route("/api/faces", get(crate::faces::http::status))
        .route(
            "/api/faces/settings",
            axum::routing::put(crate::faces::http::put_settings),
        )
        .route(
            "/api/faces/models/fetch",
            axum::routing::post(crate::faces::http::fetch_models),
        )
        .route(
            "/api/faces/enrol/{person}",
            axum::routing::post(crate::faces::http::enrol_frame)
                .delete(crate::faces::http::enrol_cancel),
        )
        .route(
            "/api/faces/enrol/{person}/save",
            axum::routing::post(crate::faces::http::enrol_save),
        )
        .route(
            "/api/faces/people/{person}",
            axum::routing::delete(crate::faces::http::forget),
        )
        .route(
            "/api/faces/crops/{person}/{id}",
            get(crate::faces::http::crop),
        )
        .route(
            "/api/faces/events/{id}/confirm",
            axum::routing::post(crate::faces::http::confirm),
        )
        .route(
            "/api/assistants",
            get(crate::assistants::http::list).post(crate::assistants::http::create),
        )
        .route(
            "/api/assistants/{id}",
            axum::routing::put(crate::assistants::http::edit)
                .delete(crate::assistants::http::remove),
        )
        .route("/api/zones", get(crate::zones::http::list))
        .route(
            "/api/zones/{camera}",
            axum::routing::put(crate::zones::http::put),
        )
        .route("/api/wake", get(crate::wake::http::status))
        .route(
            "/api/wake/settings",
            axum::routing::put(crate::wake::http::put_settings),
        )
        .route(
            "/api/wake/models/{name}",
            axum::routing::put(crate::wake::http::put_model)
                .delete(crate::wake::http::delete_model)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::wake::MAX_MODEL_BYTES + 1024,
                )),
        )
        .route(
            "/api/wake/models/{name}/fetch",
            axum::routing::post(crate::wake::http::fetch_model),
        )
        .route("/api/wake/listen", get(crate::wake::http::listen))
        .route("/api/voice", get(crate::voice::http::status))
        .route(
            "/api/voice/settings",
            axum::routing::put(crate::voice::http::put_settings),
        )
        .route(
            "/api/voice/call",
            axum::routing::post(crate::voice::http::call),
        )
        .route(
            "/api/voice/tool",
            axum::routing::post(crate::voice::http::tool),
        )
        .route("/api/calendar", get(crate::calendar::http::status))
        .route(
            "/api/calendar/key",
            axum::routing::put(crate::calendar::http::put_key)
                .delete(crate::calendar::http::delete_key),
        )
        .route(
            "/api/calendar/calendars",
            axum::routing::post(crate::calendar::http::add_calendar),
        )
        .route(
            "/api/calendar/calendars/{id}",
            axum::routing::put(crate::calendar::http::edit_calendar)
                .delete(crate::calendar::http::remove_calendar),
        )
        .route(
            "/api/calendar/events",
            get(crate::calendar::http::events).post(crate::calendar::http::create),
        )
        .route(
            "/api/calendar/events/{calendar}/{id}",
            axum::routing::put(crate::calendar::http::update).delete(crate::calendar::http::delete),
        )
        .route("/api/zigbee", get(crate::zigbee::http::status))
        .route(
            "/api/zigbee/permit_join",
            axum::routing::post(crate::zigbee::http::permit_join),
        )
        .route(
            "/api/zigbee/devices/{ieee}",
            axum::routing::put(crate::zigbee::http::rename).delete(crate::zigbee::http::remove),
        )
        .route(
            "/api/zigbee/devices/{ieee}/set",
            axum::routing::post(crate::zigbee::http::set),
        )
        .layer(middleware::from_fn_with_state(state.clone(), auth));
    // Signing in by code happens before the app has a token.
    let pairing = Router::new()
        .route("/api/pair", axum::routing::post(start_pairing))
        .route("/api/pair/{secret}", get(poll_pairing));
    // Assistants' keys work here and nowhere else.
    let mcp = Router::new().route(
        crate::mcp::PATH,
        axum::routing::post(crate::mcp::http::post),
    );
    api.merge(pairing)
        .merge(mcp)
        .route("/healthz", get(healthz))
        .fallback(static_file)
        .with_state(state)
}

/// The build this server runs, from the `ARGUS_GIT_SHA` build variable.
pub const VERSION: &str = match option_env!("ARGUS_GIT_SHA") {
    Some(v) => v,
    None => "dev",
};

/// When this server was built, in Unix seconds, from the
/// `ARGUS_BUILD_TIME` build variable.
pub const BUILD_TIME: Option<&str> = option_env!("ARGUS_BUILD_TIME");

/// The build time as "2026-12-13 08:22 AWST" in `tz`, if it is known.
pub fn build_time_in(tz: chrono_tz::Tz, secs: Option<&str>) -> Option<String> {
    let secs: i64 = secs?.trim().parse().ok()?;
    let t = chrono::DateTime::from_timestamp(secs, 0)?.with_timezone(&tz);
    Some(t.format("%Y-%m-%d %H:%M %Z").to_string())
}

/// Liveness for Docker and deploy scripts: no token, no camera details.
async fn healthz() -> String {
    format!("ok {VERSION}\n")
}

/// The ETag of a file's contents. Hashed once, and again when the file
/// changes, so an update that leaves a file alone costs browsers nothing.
fn etag(path: &std::path::Path, modified: std::time::SystemTime, body: &[u8]) -> String {
    use sha2::Digest;
    type Known = HashMap<PathBuf, (std::time::SystemTime, usize, String)>;
    static KNOWN: std::sync::OnceLock<std::sync::Mutex<Known>> = std::sync::OnceLock::new();
    let known = KNOWN.get_or_init(Default::default);
    if let Some((m, n, tag)) = known.lock().unwrap().get(path)
        && (*m, *n) == (modified, body.len())
    {
        return tag.clone();
    }
    let hash = sha2::Sha256::digest(body);
    let hex: String = hash[..12].iter().map(|b| format!("{b:02x}")).collect();
    let tag = format!("\"{hex}\"");
    known
        .lock()
        .unwrap()
        .insert(path.to_owned(), (modified, body.len(), tag.clone()));
    tag
}

/// Whether an `If-None-Match` header names `tag` (proxies may weaken it).
fn names_etag(header: &str, tag: &str) -> bool {
    header
        .split(',')
        .map(|t| t.trim().trim_start_matches("W/"))
        .any(|t| t == tag || t == "*")
}

/// Whether an `Accept-Encoding` header allows gzip.
fn accepts_gzip(header: &str) -> bool {
    header.split(',').any(|e| {
        let mut parts = e.split(';').map(str::trim);
        parts.next().is_some_and(|n| n.eq_ignore_ascii_case("gzip"))
            && !parts.any(|p| {
                p.strip_prefix("q=")
                    .and_then(|q| q.parse::<f32>().ok())
                    .is_some_and(|q| q == 0.0)
            })
    })
}

/// Serves the browser app's files. Only plain relative paths inside
/// `web_root` are served. `scripts/build-web.sh` leaves a gzipped copy
/// next to the big ones, sent to browsers that take it (all of them).
/// Browsers keep the files but ask each time (`no-cache`): unchanged ones
/// get an empty 304, so opening the app again downloads nothing.
async fn static_file(
    State(st): State<AppState>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(root) = &st.web_root else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let rel = uri.path().trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let safe = rel
        .split('/')
        .all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains('\\'));
    if !safe || rel.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let content_type = match rel.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    };
    let header_str = |h| headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or("");
    let plain = root.join(rel);
    let mut found = None;
    if accepts_gzip(header_str(header::ACCEPT_ENCODING)) {
        let gz = root.join(format!("{rel}.gz"));
        found = read_with_time(&gz).await.map(|(b, m)| (gz, b, m, true));
    }
    if found.is_none() {
        found = read_with_time(&plain)
            .await
            .map(|(b, m)| (plain, b, m, false));
    }
    let Some((path, body, modified, gzipped)) = found else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let tag = etag(&path, modified, &body);
    let common = [
        (header::CACHE_CONTROL, "no-cache".to_owned()),
        (header::VARY, "accept-encoding".to_owned()),
        (header::ETAG, tag.clone()),
    ];
    if names_etag(header_str(header::IF_NONE_MATCH), &tag) {
        return (StatusCode::NOT_MODIFIED, common).into_response();
    }
    let mut r = (common, [(header::CONTENT_TYPE, content_type)], body).into_response();
    if gzipped {
        r.headers_mut().insert(
            header::CONTENT_ENCODING,
            header::HeaderValue::from_static("gzip"),
        );
    }
    r
}

/// A file's contents and modification time, if it can be read.
async fn read_with_time(path: &std::path::Path) -> Option<(Vec<u8>, std::time::SystemTime)> {
    let body = tokio::fs::read(path).await.ok()?;
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    Some((body, modified))
}

/// Serves until the listener fails or the task is aborted.
pub async fn serve(listener: tokio::net::TcpListener, state: AppState) -> std::io::Result<()> {
    axum::serve(listener, router(state)).await
}

async fn auth(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    mut req: Request,
    next: Next,
) -> Response {
    let role = match &st.token {
        None => Some(Role::Admin),
        Some(token) => {
            let bearer = req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "));
            match bearer.or(q.get("token").map(String::as_str)) {
                Some(g) if constant_time_eq(g.as_bytes(), token.as_bytes()) => Some(Role::Admin),
                Some(g) => match st.devices.as_ref().and_then(|d| d.verify(g, now_ms())) {
                    Some(id) => {
                        req.extensions_mut().insert(DeviceId(id));
                        Some(Role::Device)
                    }
                    None => None,
                },
                None => None,
            }
        }
    };
    match role {
        Some(role) => {
            req.extensions_mut().insert(role);
            next.run(req).await
        }
        None => (StatusCode::UNAUTHORIZED, "missing or wrong token").into_response(),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The caller's role and the server's public address.
async fn info(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    device: Option<axum::Extension<DeviceId>>,
) -> Json<serde_json::Value> {
    let device = device
        .and_then(|d| st.devices.as_ref().and_then(|s| s.get(&d.0.0)))
        .map(|d| {
            let person = d
                .person
                .as_deref()
                .and_then(|p| st.home.as_ref().and_then(|h| h.person(p)));
            json!({ "id": d.id, "name": d.name, "kind": d.kind, "person": person })
        });
    Json(json!({
        "role": match role { Role::Admin => "admin", Role::Device => "device" },
        "device": device,
        "public_url": st.public_url.as_deref(),
        "version": VERSION,
        "built": build_time_in(
            st.alerts.as_ref().map_or(chrono_tz::UTC, |a| a.tz),
            BUILD_TIME,
        ),
    }))
}

/// The device store, for an admin; otherwise the error response.
fn devices_for(
    st: &AppState,
    role: Role,
) -> Result<&Arc<crate::devices::Devices>, (StatusCode, &'static str)> {
    if role != Role::Admin {
        return Err((
            StatusCode::FORBIDDEN,
            "only the main token can manage devices",
        ));
    }
    st.devices
        .as_ref()
        .ok_or((StatusCode::NOT_FOUND, "devices are not enabled"))
}

async fn list_devices(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
) -> Response {
    match devices_for(&st, role) {
        Ok(d) => Json(json!({ "devices": d.list() })).into_response(),
        Err(r) => r.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct NewDevice {
    name: String,
}

/// Adds a device. The response is the only place its token appears.
async fn create_device(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Json(body): Json<NewDevice>,
) -> Response {
    let d = match devices_for(&st, role) {
        Ok(d) => d,
        Err(r) => return r.into_response(),
    };
    match d.create(&body.name, now_ms()) {
        Ok((device, token)) => {
            info!(id = %device.id, name = %device.name, "device added");
            (
                StatusCode::CREATED,
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({ "device": device, "token": token })),
            )
                .into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

/// Renames a device, marks it as the fridge, or gives it to a person.
async fn edit_device(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Path(id): Path<String>,
    Json(edit): Json<crate::devices::DeviceEdit>,
) -> Response {
    let d = match devices_for(&st, role) {
        Ok(d) => d,
        Err(r) => return r.into_response(),
    };
    if let Some(Some(p)) = &edit.person
        && !st.home.as_ref().is_some_and(|h| h.person(p).is_some())
    {
        return (StatusCode::BAD_REQUEST, "no such person").into_response();
    }
    match d.edit(&id, &edit) {
        Ok(Some(device)) => Json(json!({ "device": device })).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn revoke_device(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Path(id): Path<String>,
) -> Response {
    let d = match devices_for(&st, role) {
        Ok(d) => d,
        Err(r) => return r.into_response(),
    };
    match d.revoke(&id) {
        Ok(true) => {
            if let Some(al) = &st.alerts {
                let _ = al.notifier.subs.remove_device(&id);
            }
            info!(%id, "device revoked");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize, Default)]
struct PairRequest {
    #[serde(default)]
    name: String,
}

/// A pairing code for a signed-out app to show. Needs no token.
async fn start_pairing(State(st): State<AppState>, body: Option<Json<PairRequest>>) -> Response {
    let Some(d) = &st.devices else {
        return (StatusCode::NOT_FOUND, "devices are not enabled").into_response();
    };
    let body = body.map(|b| b.0).unwrap_or_default();
    match d.start_pairing(&body.name, now_ms()) {
        Ok(p) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!(p)),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Whether the app holding `secret` was approved; if so, its token (once).
async fn poll_pairing(State(st): State<AppState>, Path(secret): Path<String>) -> Response {
    use crate::devices::PairState;
    let Some(d) = &st.devices else {
        return (StatusCode::NOT_FOUND, "devices are not enabled").into_response();
    };
    let body = match d.poll_pairing(&secret, now_ms()) {
        PairState::Waiting { expires_ms } => {
            json!({ "state": "waiting", "expires_ms": expires_ms })
        }
        PairState::Approved { token } => {
            info!("paired device collected its token");
            json!({ "state": "approved", "token": token })
        }
        PairState::Gone => {
            return (
                StatusCode::NOT_FOUND,
                "no such pairing code; ask for a new one",
            )
                .into_response();
        }
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

#[derive(serde::Deserialize)]
struct Approve {
    code: String,
    #[serde(default)]
    name: String,
}

/// Approves the app showing `code`, adding it as a device.
async fn approve_pairing(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Json(body): Json<Approve>,
) -> Response {
    let d = match devices_for(&st, role) {
        Ok(d) => d,
        Err(r) => return r.into_response(),
    };
    match d.approve_pairing(&body.code, &body.name, now_ms()) {
        Ok(Some(device)) => {
            info!(id = %device.id, name = %device.name, "device added by pairing code");
            (StatusCode::CREATED, Json(json!({ "device": device }))).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            "No app is showing that code. Check it, or get a new one.",
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn cameras(State(st): State<AppState>) -> Json<serde_json::Value> {
    let mut cams: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
    for s in st.live.all() {
        let video = s.video_config();
        let info = json!({
            "name": s.stream,
            "live": video.is_some(),
            "codec": video.as_ref().map(|v| v.rfc6381.clone()),
            "width": video.as_ref().map(|v| v.width),
            "height": video.as_ref().map(|v| v.height),
            "audio": s.audio_config().map(|a| a.rfc6381),
        });
        match cams.last_mut() {
            Some((name, streams)) if *name == s.camera => streams.push(info),
            _ => cams.push((s.camera.clone(), vec![info])),
        }
    }
    Json(json!({
        "cameras": cams
            .into_iter()
            .map(|(name, streams)| json!({"name": name, "streams": streams}))
            .collect::<Vec<_>>()
    }))
}

async fn live_ws(
    State(st): State<AppState>,
    Path((camera, stream)): Path<(String, String)>,
    device: Option<axum::Extension<DeviceId>>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(s) = st.live.get(&camera, &stream) else {
        return (StatusCode::NOT_FOUND, "no such camera stream").into_response();
    };
    let revoked = until_revoked(&st, device);
    ws.on_upgrade(move |socket| async move {
        tokio::select! {
            _ = viewer(socket, s) => {}
            _ = revoked => {}
        }
    })
}

enum Out {
    Text(String),
    Frame {
        frame: argus_media::Frame,
        replay: bool,
        received: Instant,
        /// `received` on the wall clock, for the client's latency figure.
        recv_us: i64,
    },
}

fn text(msg: &ServerText) -> String {
    serde_json::to_string(msg).expect("serializable")
}

fn config_message(s: &LiveStream, v: &argus_media::VideoConfig) -> String {
    text(&ServerText::Config {
        camera: s.camera.clone(),
        stream: s.stream.clone(),
        codec: v.rfc6381.clone(),
        width: v.width,
        height: v.height,
        description: argus_proto::base64_encode(v.decoder_record()),
    })
}

pub fn encode_frame(f: &argus_media::Frame, replay: bool, recv_us: i64) -> Bytes {
    let h = FrameHeader {
        keyframe: f.keyframe,
        replay,
        pts_90k: f.pts_90k,
        wall_us: f.wall_us,
        recv_us,
    };
    let mut b = BytesMut::with_capacity(argus_proto::HEADER_LEN + f.data.len());
    b.put_slice(&h.encode());
    b.put_slice(&f.data);
    b.freeze()
}

/// Per-viewer counters, logged when the viewer leaves.
#[derive(Default)]
struct Stats {
    sent: u64,
    dropped: u64,
    /// Server-side latency, frame received from the camera to written to
    /// the socket, in µs (live frames only).
    latency_us: Vec<u32>,
}

impl Stats {
    fn percentile(&self, p: f64) -> u32 {
        let mut v = self.latency_us.clone();
        v.sort_unstable();
        v.get(((v.len() as f64 - 1.0) * p).round() as usize)
            .copied()
            .unwrap_or(0)
    }
}

async fn viewer(socket: WebSocket, s: Arc<LiveStream>) {
    let snap = s.snapshot();
    let (q_tx, mut q_rx) = mpsc::channel::<Out>(CLIENT_QUEUE);
    let dropped = Arc::new(AtomicU64::new(0));
    let feeder = tokio::spawn(feed(s.clone(), snap, q_tx, dropped.clone()));
    let (mut sink, mut incoming) = socket.split();
    let mut stats = Stats::default();
    let started = Instant::now();
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if sink.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
            out = q_rx.recv() => {
                let Some(out) = out else { break };
                let res = match out {
                    Out::Text(t) => sink.send(Message::Text(t.into())).await,
                    Out::Frame { frame, replay, received, recv_us } => {
                        let r = sink
                            .send(Message::Binary(encode_frame(&frame, replay, recv_us)))
                            .await;
                        if !replay && stats.latency_us.len() < 1_000_000 {
                            stats.latency_us.push(received.elapsed().as_micros() as u32);
                        }
                        stats.sent += 1;
                        r
                    }
                };
                if res.is_err() {
                    break;
                }
            }
            msg = incoming.next() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(Message::Text(t))) => {
                    if let Ok(ClientText::Ping { client_us }) = serde_json::from_str(&t) {
                        let pong = ServerText::Pong { client_us, server_us: crate::recorder::now_us() };
                        if sink.send(Message::Text(text(&pong).into())).await.is_err() {
                            break;
                        }
                    }
                }
                Some(Ok(_)) => {}
            },
        }
    }
    feeder.abort();
    stats.dropped = dropped.load(Ordering::Relaxed);
    info!(camera = %s.camera, stream = %s.stream,
          secs = started.elapsed().as_secs(), sent = stats.sent, dropped = stats.dropped,
          latency_p50_us = stats.percentile(0.5), latency_p99_us = stats.percentile(0.99),
          latency_max_us = stats.percentile(1.0), "viewer left");
}

/// Moves events from the stream into a viewer's queue, dropping to the next
/// keyframe whenever the queue is full, counting drops in `dropped`.
async fn feed(
    s: Arc<LiveStream>,
    snap: crate::live::Snapshot,
    q: mpsc::Sender<Out>,
    dropped: Arc<AtomicU64>,
) {
    let drop_n = |n: u64| {
        dropped.fetch_add(n, Ordering::Relaxed);
    };
    let mut rx = snap.rx;
    // Frames up to here were in the snapshot; skip them if the live
    // subscription repeats any (it shouldn't, but pts is cheap to check).
    let mut replayed_until = snap.gop.last().map(|f| f.pts_90k);
    let mut need_key = true;
    let mut pending_config = None;
    if let Some(v) = &snap.video {
        if q.send(Out::Text(config_message(&s, v))).await.is_err() {
            return;
        }
    }
    let now = Instant::now();
    for frame in snap.gop {
        match q.try_send(Out::Frame {
            frame,
            replay: true,
            received: now,
            recv_us: 0,
        }) {
            Ok(()) => need_key = false,
            Err(mpsc::error::TrySendError::Full(_)) => {
                need_key = true;
                break;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
    if need_key {
        replayed_until = None;
    }
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                drop_n(n);
                need_key = true;
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let received = Instant::now();
        let recv_us = crate::recorder::now_us();
        match ev {
            StreamEvent::Config(c) => {
                pending_config = Some(config_message(&s, &c));
                need_key = true;
            }
            StreamEvent::Frame(f) => {
                if replayed_until.is_some_and(|p| f.pts_90k <= p) {
                    continue;
                }
                replayed_until = None;
                if need_key && !f.keyframe {
                    drop_n(1);
                    continue;
                }
                if need_key {
                    if let Some(c) = pending_config.take() {
                        if q.send(Out::Text(c)).await.is_err() {
                            return;
                        }
                    }
                }
                match q.try_send(Out::Frame {
                    frame: f,
                    replay: false,
                    received,
                    recv_us,
                }) {
                    Ok(()) => need_key = false,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        drop_n(1);
                        if !need_key {
                            debug!(camera = %s.camera, stream = %s.stream,
                                   "viewer is slow; skipping to the next keyframe");
                        }
                        need_key = true;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                }
            }
            StreamEvent::Discontinuity => {
                need_key = true;
                replayed_until = None;
                let _ = q.try_send(Out::Text(text(&ServerText::Discontinuity)));
            }
            StreamEvent::AudioConfig(_) | StreamEvent::Audio(_) => {}
        }
    }
}

/// Keeps viewers' sockets from idling out behind proxies.
pub const PING_EVERY: Duration = Duration::from_secs(20);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_compare() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn reads_caching_headers() {
        assert!(accepts_gzip("gzip, deflate, br, zstd"));
        assert!(accepts_gzip("br;q=1.0, GZIP;q=0.5"));
        assert!(!accepts_gzip("br, gzip;q=0"));
        assert!(!accepts_gzip(""));
        assert!(names_etag("\"a\", W/\"b\"", "\"b\""));
        assert!(!names_etag("\"a\"", "\"b\""));
        assert!(!names_etag("", "\"b\""));
    }

    #[test]
    fn build_time_in_zone() {
        let perth: chrono_tz::Tz = "Australia/Perth".parse().unwrap();
        assert_eq!(
            build_time_in(perth, Some("1781309520")).as_deref(),
            Some("2026-06-13 08:12 AWST")
        );
        assert_eq!(build_time_in(perth, None), None);
        assert_eq!(build_time_in(perth, Some("soon")), None);
    }
}
