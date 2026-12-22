//! The Argus browser app.
//!
//! A camera grid: each tile opens a WebSocket to `/api/live/{camera}/sub`,
//! decodes with WebCodecs and uploads every decoded `VideoFrame` straight
//! into a wgpu texture (`copy_external_image_to_texture`), which egui draws.
//! Late frames are dropped, so a tile always shows the newest frame.
//! Double-click a tile for that camera's main stream, full window.
//!
//! The browser-only parts are compiled for `wasm32` only; the layout and
//! statistics helpers below are plain Rust and tested natively.

pub mod calendar;
pub mod garage;
pub mod home;
pub mod layout;
pub mod lists;
pub mod plandoc;
pub mod sensormap;
pub mod spend;
pub mod stats;
pub mod zigbee;

#[cfg(target_arch = "wasm32")]
mod web;

/// A URL query string (`?a=1&token=x`) without parameter `name`, for
/// taking the token out of the address bar. Returns "" if nothing is left.
pub fn without_param(search: &str, name: &str) -> String {
    let kept: Vec<&str> = search
        .trim_start_matches('?')
        .split('&')
        .filter(|p| !p.is_empty() && p.split('=').next() != Some(name))
        .collect();
    if kept.is_empty() {
        String::new()
    } else {
        format!("?{}", kept.join("&"))
    }
}

/// The address a phone opens to sign in: the server's public address (or
/// this page's origin) with the device token as `?token=`.
pub fn pairing_url(public_url: Option<&str>, origin: &str, token: &str) -> String {
    let base = public_url
        .filter(|u| !u.trim().is_empty())
        .unwrap_or(origin);
    format!("{}/?token={token}", base.trim().trim_end_matches('/'))
}

/// Whether a URL points at this computer only, so a phone couldn't open it.
pub fn is_local_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.starts_with("127.")
        || host == "::1"
        || host == "0.0.0.0"
}

/// A QR code for `text` as rows of modules (true = dark), without the
/// quiet zone. Returns (width, modules).
pub fn qr_modules(text: &str) -> Option<(usize, Vec<bool>)> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let colors = code.to_colors();
    Some((
        code.width(),
        colors
            .into_iter()
            .map(|c| c == qrcode::Color::Dark)
            .collect(),
    ))
}

/// "just now", "5 min ago", "3 h ago", "2 days ago".
pub fn ago(now_ms: f64, then_ms: f64) -> String {
    let s = ((now_ms - then_ms) / 1000.0).max(0.0);
    if s < 90.0 {
        "just now".into()
    } else if s < 3600.0 {
        format!("{} min ago", (s / 60.0).round())
    } else if s < 86_400.0 {
        format!("{} h ago", (s / 3600.0).round())
    } else {
        let d = (s / 86_400.0).round();
        format!("{d} day{} ago", if d == 1.0 { "" } else { "s" })
    }
}

/// The label on a picture that isn't live: "Still · 4 s ago".
pub fn still_label(age_ms: f64) -> String {
    let s = (age_ms / 1000.0).max(1.0);
    if s < 90.0 {
        format!("Still · {} s ago", s.round())
    } else {
        format!("Still · {}", ago(age_ms, 0.0))
    }
}

/// More frames than this waiting in the decoder means it can't keep up:
/// skip to the next keyframe rather than fall behind.
const MAX_DECODE_QUEUE: u32 = 3;

/// Decides which frames of a live stream go to the decoder.
///
/// A viewer joins with a burst: every frame since the last keyframe, at
/// once. The decoder needs a moment to get through it, and skipping then
/// would freeze the picture until the next keyframe (up to 2 s), so the
/// queue may grow until the decoder has caught up, or until the next
/// keyframe if it can't. After that a long queue means it is too slow.
#[derive(Debug)]
pub struct DecodeGate {
    waiting_key: bool,
    catching_up: bool,
}

impl Default for DecodeGate {
    fn default() -> Self {
        Self {
            waiting_key: true,
            catching_up: false,
        }
    }
}

impl DecodeGate {
    /// Frames were lost, or the decoder was set up again.
    pub fn wait_for_keyframe(&mut self) {
        self.waiting_key = true;
    }

    /// Whether to decode the next frame; `replay` marks the opening burst,
    /// `queued` is how many frames the decoder has waiting.
    pub fn admit(&mut self, keyframe: bool, replay: bool, queued: u32) -> bool {
        if keyframe {
            self.waiting_key = false;
            self.catching_up = replay;
            return true;
        }
        if self.waiting_key {
            return false;
        }
        if queued <= MAX_DECODE_QUEUE {
            // Between frames of the burst the queue may well be short.
            self.catching_up &= replay;
        } else if !self.catching_up {
            self.waiting_key = true;
            return false;
        }
        true
    }
}

/// A device as `/api/devices` lists it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub created_ms: i64,
    pub last_used_ms: Option<i64>,
    /// "phone" or "fridge".
    #[serde(default = "phone")]
    pub kind: String,
    /// The person who carries it.
    #[serde(default)]
    pub person: Option<String>,
}

fn phone() -> String {
    "phone".into()
}

/// The signed-in device, as `/api/info` describes it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct InfoDevice {
    pub id: String,
    pub name: String,
    #[serde(default = "phone")]
    pub kind: String,
    #[serde(default)]
    pub person: Option<home::Person>,
}

#[derive(Debug, serde::Deserialize)]
pub struct DeviceList {
    pub devices: Vec<Device>,
}

/// `/api/info`: the caller's role and the server's public address.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct ServerInfo {
    pub role: String,
    pub public_url: Option<String>,
    /// The commit the server was built from ("dev" for local builds).
    #[serde(default)]
    pub version: Option<String>,
    /// When it was built, in the configured time zone, e.g.
    /// "2026-12-13 08:22 AWST".
    #[serde(default)]
    pub built: Option<String>,
    /// Device tokens only: which device this is.
    #[serde(default)]
    pub device: Option<InfoDevice>,
}

impl ServerInfo {
    /// Whether this is the fridge tablet (it opens on the Today screen).
    pub fn is_fridge(&self) -> bool {
        self.device.as_ref().is_some_and(|d| d.kind == "fridge")
    }
}

impl ServerInfo {
    /// A short label for the top bar ("90d8a02 · 2026-12-13 08:22") and
    /// a longer one for its tooltip.
    pub fn build_label(&self) -> Option<(String, String)> {
        let v = self.version.as_deref()?;
        let sha = v.get(..7).unwrap_or(v);
        Some(match self.built.as_deref() {
            Some(b) => {
                let short = b.rsplit_once(' ').map_or(b, |(t, _)| t);
                (
                    format!("{sha} · {short}"),
                    format!("Build {sha}, built {b}"),
                )
            }
            None => (sha.to_owned(), format!("Build {sha}")),
        })
    }
}

/// `POST /api/pair`: a code for this signed-out app to show.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct PairStart {
    pub code: String,
    pub secret: String,
    pub expires_ms: i64,
}

/// `GET /api/pair/{secret}`: still waiting, or approved with a token.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum PairPoll {
    Waiting { expires_ms: i64 },
    Approved { token: String },
}

/// A default device name from the browser's user agent: "iPhone", "iPad",
/// "Android phone", and so on.
pub fn device_hint(user_agent: &str) -> &'static str {
    let ua = user_agent.to_ascii_lowercase();
    if ua.contains("iphone") {
        "iPhone"
    } else if ua.contains("ipad") {
        "iPad"
    } else if ua.contains("android") {
        if ua.contains("mobile") {
            "Android phone"
        } else {
            "Android tablet"
        }
    } else if ua.contains("macintosh") {
        // iPads ask for desktop sites as "Macintosh"; either way, Apple.
        "Mac or iPad"
    } else if ua.contains("windows") {
        "Windows PC"
    } else if ua.contains("linux") || ua.contains("cros") {
        "Computer"
    } else {
        "Phone"
    }
}

/// "9 min", "45 s": how long until `expires_ms`.
pub fn time_left(now_ms: f64, expires_ms: f64) -> String {
    let s = ((expires_ms - now_ms) / 1000.0).max(0.0);
    if s >= 60.0 {
        format!("{} min", (s / 60.0).ceil())
    } else {
        format!("{} s", s.ceil())
    }
}

/// A camera as `/api/cameras` describes it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Camera {
    pub name: String,
    pub streams: Vec<StreamInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct StreamInfo {
    pub name: String,
    pub live: bool,
    pub codec: Option<String>,
    pub width: Option<u16>,
    pub height: Option<u16>,
}

#[derive(Debug, serde::Deserialize)]
pub struct CameraList {
    pub cameras: Vec<Camera>,
}

impl Camera {
    /// The stream a grid tile shows: `sub` if there is one, else the first.
    pub fn grid_stream(&self) -> Option<&str> {
        self.streams
            .iter()
            .find(|s| s.name == "sub")
            .or(self.streams.first())
            .map(|s| s.name.as_str())
    }

    /// The stream for the full-window view: `main` if there is one.
    pub fn focus_stream(&self) -> Option<&str> {
        self.streams
            .iter()
            .find(|s| s.name == "main")
            .or(self.streams.first())
            .map(|s| s.name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stills_say_how_old_they_are() {
        assert_eq!(still_label(0.0), "Still · 1 s ago");
        assert_eq!(still_label(42_400.0), "Still · 42 s ago");
        assert_eq!(still_label(5.0 * 60_000.0), "Still · 5 min ago");
        assert_eq!(still_label(2.0 * 3_600_000.0), "Still · 2 h ago");
    }

    #[test]
    fn the_opening_burst_is_decoded_whole() {
        let mut g = DecodeGate::default();
        assert!(!g.admit(false, false, 0), "nothing before a keyframe");
        assert!(g.admit(true, true, 0));
        for q in 1..40 {
            assert!(g.admit(false, true, q));
        }
        // Live frames arrive while the decoder works through the burst.
        assert!(g.admit(false, false, 30));
        assert!(g.admit(false, false, 2)); // caught up
        // From here on a long queue means a slow decoder.
        assert!(!g.admit(false, false, 4));
        assert!(!g.admit(false, false, 0), "waits for the keyframe");
        assert!(g.admit(true, false, 0));
        assert!(g.admit(false, false, 1));
    }

    #[test]
    fn a_decoder_that_never_catches_up_skips_after_a_keyframe() {
        let mut g = DecodeGate::default();
        assert!(g.admit(true, true, 0));
        assert!(g.admit(false, true, 20));
        assert!(g.admit(false, false, 40));
        assert!(g.admit(true, false, 41));
        assert!(!g.admit(false, false, 42));
        g.wait_for_keyframe();
        assert!(!g.admit(false, true, 0));
    }

    #[test]
    fn strips_only_the_token_parameter() {
        assert_eq!(without_param("?token=abc", "token"), "");
        assert_eq!(without_param("?a=1&token=abc&b=2", "token"), "?a=1&b=2");
        assert_eq!(without_param("?tokens=1&token", "token"), "?tokens=1");
        assert_eq!(without_param("", "token"), "");
        assert_eq!(without_param("?a=1", "token"), "?a=1");
    }

    #[test]
    fn pairing_urls() {
        let t = "ab12";
        assert_eq!(
            pairing_url(Some("https://nvr.ts.net:8444/"), "http://127.0.0.1:8080", t),
            "https://nvr.ts.net:8444/?token=ab12"
        );
        assert_eq!(
            pairing_url(None, "http://192.168.1.5:8080", t),
            "http://192.168.1.5:8080/?token=ab12"
        );
        assert_eq!(
            pairing_url(Some(" "), "http://x", t),
            "http://x/?token=ab12"
        );
    }

    #[test]
    fn local_urls() {
        for u in [
            "http://localhost:8080",
            "http://127.0.0.1:8080/",
            "http://[::1]:8080",
            "https://LOCALHOST",
            "http://app.localhost",
            "http://0.0.0.0:80",
        ] {
            assert!(is_local_url(u), "{u}");
        }
        for u in [
            "https://mike-workstation.tail94e30e.ts.net:8444",
            "http://192.168.1.5:8080",
            "http://localhost.example.com",
        ] {
            assert!(!is_local_url(u), "{u}");
        }
    }

    #[test]
    fn qr_code_for_a_pairing_url() {
        let url = pairing_url(Some("https://nvr.example.ts.net:8444"), "", &"f".repeat(64));
        let (w, m) = qr_modules(&url).unwrap();
        assert_eq!(m.len(), w * w);
        assert!((21..=57).contains(&w), "version too large: {w}");
        // Finder pattern: the top-left corner is dark, ringed by light.
        assert!(m[0] && m[6] && !m[7] && m[6 * w]);
    }

    #[test]
    fn pairing_messages_and_hints() {
        let p: PairStart =
            serde_json::from_str(r#"{"code":"ABCD-EFGH","secret":"s3","expires_ms":600000}"#)
                .unwrap();
        assert_eq!(p.code, "ABCD-EFGH");
        assert_eq!(
            serde_json::from_str::<PairPoll>(r#"{"state":"waiting","expires_ms":5}"#).unwrap(),
            PairPoll::Waiting { expires_ms: 5 }
        );
        assert_eq!(
            serde_json::from_str::<PairPoll>(r#"{"state":"approved","token":"t"}"#).unwrap(),
            PairPoll::Approved { token: "t".into() }
        );
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 26_1 like Mac OS X) AppleWebKit/605.1.15";
        assert_eq!(device_hint(iphone), "iPhone");
        assert_eq!(
            device_hint("Mozilla/5.0 (Linux; Android 15; Pixel 9) Mobile Safari"),
            "Android phone"
        );
        assert_eq!(device_hint(""), "Phone");
        assert_eq!(time_left(0.0, 600_000.0), "10 min");
        assert_eq!(time_left(0.0, 61_000.0), "2 min");
        assert_eq!(time_left(0.0, 9_500.0), "10 s");
        assert_eq!(time_left(10.0, 0.0), "0 s");
    }

    #[test]
    fn relative_times() {
        assert_eq!(ago(100_000.0, 99_000.0), "just now");
        assert_eq!(ago(10.0 * 60_000.0, 0.0), "10 min ago");
        assert_eq!(ago(3.0 * 3_600_000.0, 0.0), "3 h ago");
        assert_eq!(ago(86_400_000.0, 0.0), "1 day ago");
        assert_eq!(ago(5.0 * 86_400_000.0, 0.0), "5 days ago");
    }

    #[test]
    fn parses_device_list_and_info() {
        let list: DeviceList = serde_json::from_str(
            r#"{"devices":[{"id":"a1","name":"iPhone","created_ms":1,"last_used_ms":null}]}"#,
        )
        .unwrap();
        assert_eq!(list.devices[0].name, "iPhone");
        let info: ServerInfo =
            serde_json::from_str(r#"{"role":"admin","public_url":null,"version":"dev"}"#).unwrap();
        assert_eq!(info.role, "admin");
        assert_eq!(info.build_label().unwrap().0, "dev");
        let info: ServerInfo = serde_json::from_str(
            r#"{"role":"device","public_url":null,
                "version":"90d8a02c1d5e","built":"2026-12-13 08:22 AWST"}"#,
        )
        .unwrap();
        assert_eq!(
            info.build_label().unwrap(),
            (
                "90d8a02 · 2026-12-13 08:22".to_owned(),
                "Build 90d8a02, built 2026-12-13 08:22 AWST".to_owned()
            )
        );
        let old: ServerInfo =
            serde_json::from_str(r#"{"role":"admin","public_url":null}"#).unwrap();
        assert_eq!(old.build_label(), None);
    }

    #[test]
    fn parses_camera_list_and_picks_streams() {
        let list: CameraList = serde_json::from_str(
            r#"{"cameras":[{"name":"door","streams":[
                {"audio":"mp4a.40.2","codec":"avc1.640033","height":1920,"live":true,"name":"main","width":2560},
                {"audio":null,"codec":null,"height":null,"live":false,"name":"sub","width":null}]}]}"#,
        )
        .unwrap();
        let c = &list.cameras[0];
        assert_eq!(c.grid_stream(), Some("sub"));
        assert_eq!(c.focus_stream(), Some("main"));
        assert_eq!(c.streams[0].width, Some(2560));
        let only_main = Camera {
            name: "x".into(),
            streams: vec![c.streams[0].clone()],
        };
        assert_eq!(only_main.grid_stream(), Some("main"));
    }
}
