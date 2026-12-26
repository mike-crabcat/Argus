//! The wake word over HTTP and WebSocket, with a tiny stand-in model
//! (`tests/data/loud_wake.onnx`: its score is how loud the 80 ms frame is,
//! so loud audio "says" the wake word and quiet audio doesn't).

use std::sync::Arc;
use std::time::Duration;

use argus_server::devices::Devices;
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use argus_server::wake::Wake;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "main-secret";
const MODEL: &[u8] = include_bytes!("data/loud_wake.onnx");

/// A stand-in for GitHub's release downloads.
async fn releases() -> String {
    let app = axum::Router::new().route(
        "/hey_jarvis.onnx",
        axum::routing::get(|| async { MODEL.to_vec() }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    base
}

struct Server {
    addr: String,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn send(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Vec<u8>>,
    ) -> (u16, Value) {
        let mut r = self
            .client
            .request(
                method.parse().unwrap(),
                format!("http://{}{path}", self.addr),
            )
            .bearer_auth(token);
        if let Some(b) = body {
            r = r.body(b);
        }
        let resp = r.send().await.unwrap();
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            code,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn json(&self, method: &str, path: &str, token: &str, body: Value) -> (u16, Value) {
        let resp = self
            .client
            .request(
                method.parse().unwrap(),
                format!("http://{}{path}", self.addr),
            )
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            code,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

async fn server() -> Server {
    server_with(tempfile::tempdir().unwrap(), None).await
}

async fn server_with(
    dir: tempfile::TempDir,
    voices: Option<Arc<argus_server::voices::Voices>>,
) -> Server {
    let state = AppState {
        live: Arc::new(Live::default()),
        token: Some(Arc::from(TOKEN)),
        web_root: None,
        recordings: None,
        devices: Some(Arc::new(Devices::open(dir.path()).unwrap())),
        public_url: None,
        plan: None,
        agent: None,
        alerts: None,
        snapshots: None,
        zigbee: None,
        sensors: None,
        garage: None,
        home: None,
        calendar: None,
        lists: None,
        reminders: None,
        voice: None,
        doorbell: None,
        greeter: None,
        wake: Some(Arc::new(Wake::open(dir.path(), &releases().await).unwrap())),
        faces: None,
        voices,
        zones: None,
        assistants: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(http::serve(listener, state));
    Server {
        addr,
        client: reqwest::Client::new(),
        _dir: dir,
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn listen(s: &Server, token: &str) -> Ws {
    let url = format!("ws://{}/api/wake/listen?token={token}", s.addr);
    tokio_tungstenite::connect_async(url).await.unwrap().0
}

/// The next text message, or None if nothing comes within `wait`.
async fn next_text(ws: &mut Ws, wait: Duration) -> Option<Value> {
    loop {
        match tokio::time::timeout(wait, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => return serde_json::from_str(&t).ok(),
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Err(_) => return None,
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) => return None,
        }
    }
}

/// `ms` of 16 kHz s16le audio at `level` (a square wave, so it's loud).
fn audio(ms: usize, level: i16) -> Vec<u8> {
    (0..16 * ms)
        .flat_map(|i| (if i % 2 == 0 { level } else { -level }).to_le_bytes())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn wake_word_settings_models_and_listening() {
    let s = server().await;

    // Nothing yet: off, no models, and it can't be turned on.
    let (code, v) = s.send("GET", "/api/wake", TOKEN, None).await;
    assert_eq!(code, 200);
    assert_eq!(v["enabled"], false);
    assert_eq!(v["models"], json!([]));
    let (code, _) = s
        .json("PUT", "/api/wake/settings", TOKEN, json!({"enabled": true}))
        .await;
    assert_eq!(code, 400);

    // Listening while it's off says so and closes.
    let mut ws = listen(&s, TOKEN).await;
    let m = next_text(&mut ws, Duration::from_secs(5)).await.unwrap();
    assert!(m["off"].is_string(), "{m}");

    // A phone can't change it.
    let (_, d) = s
        .json("POST", "/api/devices", TOKEN, json!({"name": "Phone"}))
        .await;
    let phone = d["token"].as_str().unwrap().to_owned();
    let (code, _) = s
        .json(
            "PUT",
            "/api/wake/settings",
            &phone,
            json!({"enabled": false}),
        )
        .await;
    assert_eq!(code, 403);
    let (code, _) = s
        .send(
            "PUT",
            "/api/wake/models/hi_argus",
            &phone,
            Some(MODEL.to_vec()),
        )
        .await;
    assert_eq!(code, 403);

    // Not a model, or a bad name: refused.
    let (code, v) = s
        .send(
            "PUT",
            "/api/wake/models/hi_argus",
            TOKEN,
            Some(b"not onnx".to_vec()),
        )
        .await;
    assert_eq!(code, 400, "{v}");
    let (code, _) = s
        .send(
            "PUT",
            "/api/wake/models/Hi%20Argus",
            TOKEN,
            Some(MODEL.to_vec()),
        )
        .await;
    assert_eq!(code, 400);
    // Only the ready-made ones can be fetched.
    let (code, _) = s
        .send("POST", "/api/wake/models/hi_argus/fetch", TOKEN, None)
        .await;
    assert_eq!(code, 400);

    // Upload "Hi Argus": the first model is chosen.
    let (code, v) = s
        .send(
            "PUT",
            "/api/wake/models/hi_argus",
            TOKEN,
            Some(MODEL.to_vec()),
        )
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["model"], "hi_argus");
    assert_eq!(v["phrase"], "Hi Argus");
    // Fetch a ready-made one too.
    let (code, v) = s
        .send("POST", "/api/wake/models/hey_jarvis/fetch", TOKEN, None)
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["models"].as_array().unwrap().len(), 2);
    assert_eq!(v["model"], "hi_argus");

    // Sensitivity out of range is refused; on with 0.5.
    let (code, _) = s
        .json(
            "PUT",
            "/api/wake/settings",
            TOKEN,
            json!({"threshold": 1.5}),
        )
        .await;
    assert_eq!(code, 400);
    let (code, v) = s
        .json(
            "PUT",
            "/api/wake/settings",
            TOKEN,
            json!({"enabled": true, "threshold": 0.5}),
        )
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["ready"], true);

    // A phone may listen. Quiet: nothing. Loud: the wake word, once.
    let mut ws = listen(&s, &phone).await;
    for _ in 0..10 {
        ws.send(Message::Binary(audio(100, 200).into()))
            .await
            .unwrap();
    }
    assert!(
        next_text(&mut ws, Duration::from_millis(800))
            .await
            .is_none()
    );
    for _ in 0..5 {
        ws.send(Message::Binary(audio(100, 30_000).into()))
            .await
            .unwrap();
    }
    let m = next_text(&mut ws, Duration::from_secs(5)).await.unwrap();
    assert_eq!(m["wake"], "hi_argus");
    assert!(m["score"].as_f64().unwrap() >= 0.5);
    // Straight after, it doesn't fire again on the same words.
    assert!(
        next_text(&mut ws, Duration::from_millis(500))
            .await
            .is_none()
    );

    // Changing the settings ends the listener (the browser reconnects).
    s.json(
        "PUT",
        "/api/wake/settings",
        TOKEN,
        json!({"model": "hey_jarvis"}),
    )
    .await;
    ws.send(Message::Binary(audio(100, 200).into()))
        .await
        .unwrap();
    let m = next_text(&mut ws, Duration::from_secs(5)).await.unwrap();
    assert!(m["off"].is_string(), "{m}");

    // Removing the chosen model turns the wake word off.
    let (code, v) = s
        .send("DELETE", "/api/wake/models/hey_jarvis", TOKEN, None)
        .await;
    assert_eq!(code, 200);
    assert_eq!(v["enabled"], false);
    assert_eq!(v["model"], Value::Null);
}

#[test]
fn names_and_phrases() {
    use argus_server::wake::{phrase, valid_name};
    assert!(valid_name("hi_argus"));
    assert!(!valid_name("Hi Argus"));
    assert!(!valid_name("../x"));
    assert!(!valid_name(""));
    assert_eq!(phrase("hi_argus"), "Hi Argus");
    assert_eq!(phrase("hey_jarvis"), "Hey Jarvis");
}

/// A stand-in voiceprint: a "voice" is a tone; its pitch picks the
/// direction.
fn tone_prints() -> argus_server::voices::Factory {
    Box::new(|| {
        Ok(Box::new(|s: &[f32]| {
            let crossings = s
                .windows(2)
                .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
                .count();
            let sound = s.iter().filter(|x| **x != 0.0).count().max(1);
            let hz = crossings as f32 / 2.0 / (sound as f32 / 16_000.0);
            let mut v = vec![0.05f32; 16];
            v[((hz / 100.0) as usize).min(15)] = 1.0;
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            Ok(v.into_iter().map(|x| x / n).collect())
        }) as argus_server::voices::Embedder)
    })
}

fn tone(hz: f32, ms: usize) -> Vec<i16> {
    (0..16 * ms)
        .map(|i| ((2.0 * std::f32::consts::PI * hz * i as f32 / 16_000.0).sin() * 6_000.0) as i16)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_socket_says_who_is_talking() {
    let dir = tempfile::tempdir().unwrap();
    let voices = argus_server::voices::Voices::with_factory(dir.path(), tone_prints()).unwrap();
    std::fs::write(dir.path().join("voices/model.onnx"), b"stand-in").unwrap();
    for _ in 0..3 {
        let s = voices
            .enrol_clip("sarah", tone(220.0, 2500), 1)
            .await
            .unwrap();
        assert_eq!(s.hint, "ok");
    }
    voices.enrol_save("sarah", 2).unwrap();
    let s = server_with(dir, Some(voices.clone())).await;
    s.send(
        "PUT",
        "/api/wake/models/hi_argus",
        TOKEN,
        Some(MODEL.to_vec()),
    )
    .await;
    let (code, v) = s
        .json(
            "PUT",
            "/api/wake/settings",
            TOKEN,
            json!({"enabled": true, "model": "hi_argus"}),
        )
        .await;
    assert_eq!(code, 200, "{v}");

    let mut ws = listen(&s, TOKEN).await;
    let say = |pcm: Vec<i16>| -> Vec<u8> { pcm.iter().flat_map(|x| x.to_le_bytes()).collect() };
    // Not talking to Argus: speech is left alone.
    for chunk in tone(225.0, 2000)
        .chunks(1600)
        .chain(vec![0i16; 16_000].chunks(1600))
    {
        ws.send(Message::Binary(say(chunk.to_vec()).into()))
            .await
            .unwrap();
    }
    let mut heard = None;
    while let Some(m) = next_text(&mut ws, Duration::from_millis(600)).await {
        if m.get("speaker").is_some() {
            heard = Some(m);
        }
    }
    assert!(heard.is_none(), "{heard:?}");
    // In a call: Sarah's voice is named.
    ws.send(Message::Text(json!({"talking": true}).to_string().into()))
        .await
        .unwrap();
    for chunk in tone(225.0, 2000)
        .chunks(1600)
        .chain(vec![0i16; 16_000].chunks(1600))
    {
        ws.send(Message::Binary(say(chunk.to_vec()).into()))
            .await
            .unwrap();
    }
    let mut heard = None;
    while let Some(m) = next_text(&mut ws, Duration::from_secs(2)).await {
        if m.get("speaker").is_some() {
            heard = Some(m);
            break;
        }
    }
    let m = heard.expect("a speaker message");
    assert_eq!(m["speaker"]["person"], "sarah");
    assert_eq!(m["speaker"]["level"], "sure");
    assert_eq!(
        voices
            .heard("main", argus_server::now_ms())
            .unwrap()
            .person
            .as_deref(),
        Some("sarah")
    );
}
