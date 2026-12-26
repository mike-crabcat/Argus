//! Voice over HTTP: the call goes to a stand-in for OpenAI with the key
//! and a session that knows who's talking; tool calls change the lists
//! and reminders as that person.

use std::sync::{Arc, Mutex};

use argus_server::devices::Devices;
use argus_server::home::Home;
use argus_server::http::{self, AppState};
use argus_server::lists::Lists;
use argus_server::live::Live;
use argus_server::reminders::Reminders;
use argus_server::voice::Voice;
use argus_server::voices::{Embedder, Voices};
use axum::http::HeaderMap;
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

/// A stand-in for OpenAI's /realtime/calls; keeps what it was sent.
async fn openai() -> (String, Arc<Mutex<Vec<(String, String)>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let keep = seen.clone();
    let app = axum::Router::new().route(
        "/v1/realtime/calls",
        axum::routing::post(move |h: HeaderMap, body: String| {
            let keep = keep.clone();
            async move {
                let auth = h
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                keep.lock().unwrap().push((auth, body));
                ([("content-type", "application/sdp")], "v=0\r\no=answer\r\n")
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, seen)
}

struct Server {
    base: String,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn call(&self, path: &str, token: &str, body: Value) -> (u16, Value) {
        let resp = self
            .client
            .request(reqwest::Method::POST, format!("{}{path}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn put(&self, path: &str, token: &str, body: Value) -> u16 {
        self.client
            .put(format!("{}{path}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    /// A tool call; returns the parsed output.
    async fn tool(&self, token: &str, name: &str, args: Value) -> Value {
        let (code, v) = self
            .call(
                "/api/voice/tool",
                token,
                json!({"name": name, "arguments": args.to_string()}),
            )
            .await;
        assert_eq!(code, 200);
        serde_json::from_str(v["output"].as_str().unwrap()).unwrap()
    }
}

async fn server(openai: &str) -> Server {
    server_with(openai, tempfile::tempdir().unwrap(), None).await
}

async fn server_with(openai: &str, dir: tempfile::TempDir, voices: Option<Arc<Voices>>) -> Server {
    let home = Home::open(
        dir.path(),
        vec![],
        argus_server::weather::Client::new("http://127.0.0.1:9/f", "http://127.0.0.1:9/s"),
    )
    .unwrap();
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
        home: Some(Arc::new(home)),
        calendar: None,
        lists: Some(Arc::new(Lists::open(dir.path(), 1).unwrap())),
        reminders: Some(Arc::new(
            Reminders::open(dir.path(), chrono_tz::Australia::Perth).unwrap(),
        )),
        voice: Some(Arc::new(
            Voice::open(dir.path(), &format!("{openai}/v1")).unwrap(),
        )),
        doorbell: None,
        greeter: None,
        wake: None,
        faces: None,
        voices,
        zones: None,
        assistants: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(http::serve(listener, state));
    Server {
        base,
        client: reqwest::Client::new(),
        _dir: dir,
    }
}

#[tokio::test]
async fn talking_to_argus() {
    let (oa, seen) = openai().await;
    let s = server(&oa).await;

    // Sarah and her phone.
    let (_, p) = s
        .call("/api/home/people", TOKEN, json!({"name": "Sarah"}))
        .await;
    let sarah = p["person"]["id"].as_str().unwrap().to_owned();
    s.call(
        "/api/home/people",
        TOKEN,
        json!({"name": "Jack", "role": "child"}),
    )
    .await;
    let (_, d) = s
        .call("/api/devices", TOKEN, json!({"name": "Sarah's Pixel"}))
        .await;
    let phone = d["token"].as_str().unwrap().to_owned();
    let dev = d["device"]["id"].as_str().unwrap();
    s.put(
        &format!("/api/devices/{dev}"),
        TOKEN,
        json!({"person": sarah}),
    )
    .await;

    // Not set up: no call. A phone can't set the key.
    let offer = "v=0\r\no=offer\r\n";
    let r = s
        .client
        .post(format!("{}/api/voice/call", s.base))
        .bearer_auth(&phone)
        .body(offer)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 502);
    assert_eq!(
        s.put(
            "/api/voice/settings",
            &phone,
            json!({"api_key": "sk-test-0123456789abcdefghij"})
        )
        .await,
        403
    );
    assert_eq!(
        s.put(
            "/api/voice/settings",
            TOKEN,
            json!({"api_key": "sk-test-0123456789abcdefghij"})
        )
        .await,
        200
    );

    // The call: the key goes to OpenAI, the answer comes back.
    let r = s
        .client
        .post(format!("{}/api/voice/call", s.base))
        .bearer_auth(&phone)
        .body(offer)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "v=0\r\no=answer\r\n");
    let (auth, body) = seen.lock().unwrap()[0].clone();
    assert_eq!(auth, "Bearer sk-test-0123456789abcdefghij");
    assert!(body.contains("name=\"sdp\""));
    assert!(body.contains("o=offer"));
    assert!(body.contains("talking with Sarah"), "{body}");
    assert!(body.contains("\"model\":\"gpt-realtime-2.1\""));
    let status: Value = s
        .client
        .get(format!("{}/api/voice", s.base))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["configured"], true);
    assert!(status.get("api_key").is_none());

    // Tools, as Sarah.
    let out = s
        .tool(&phone, "add_to_list", json!({"items": ["milk", "eggs"]}))
        .await;
    assert_eq!(out["list"], "Shopping");
    assert_eq!(out["added"], json!(["milk", "eggs"]));
    let lists: Value = s
        .client
        .get(format!("{}/api/lists", s.base))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lists["lists"][0]["items"][0]["by"], sarah.as_str());

    let out = s
        .tool(&phone, "tick_off", json!({"items": ["Milk", "bread"]}))
        .await;
    assert_eq!(out["done"], json!(["milk"]));
    assert_eq!(out["not_on_the_list"], json!(["bread"]));
    let out = s.tool(&phone, "read_list", json!({})).await;
    assert_eq!(out["items"], json!(["eggs"]));

    let out = s
        .tool(
            &phone,
            "add_reminder",
            json!({"text": "Bins out", "when": "2099-01-05T19:00", "person": "jack", "repeat": "weekly"}),
        )
        .await;
    assert_eq!(out["for"], "Jack", "{out}");
    assert_eq!(out["when"], "Mon 5 Jan 7:00 PM");
    let out = s
        .tool(
            &phone,
            "add_reminder",
            json!({"text": "x", "when": "2099-01-05T19:00", "person": "Zed"}),
        )
        .await;
    assert!(out["error"].as_str().unwrap().contains("nobody called Zed"));
    let out = s
        .tool(&phone, "complete_reminder", json!({"text": "bins"}))
        .await;
    assert_eq!(out["done"], "Bins out");
    assert_eq!(out["next"], "Mon 12 Jan 7:00 PM");

    // No calendar here, and no such tool: the model hears why.
    let out = s.tool(&phone, "get_agenda", json!({})).await;
    assert!(out["error"].is_string());
    let out = s.tool(&phone, "open_garage", json!({})).await;
    assert!(out["error"].as_str().unwrap().contains("no tool"));
}

/// A stand-in voiceprint: a "voice" here is a tone, and its pitch (from
/// zero crossings over the sound) picks the direction.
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
        }) as Embedder)
    })
}

fn tone(hz: f32, secs: f32) -> Vec<i16> {
    (0..(secs * 16_000.0) as usize)
        .map(|i| ((2.0 * std::f32::consts::PI * hz * i as f32 / 16_000.0).sin() * 9_000.0) as i16)
        .collect()
}

#[tokio::test]
async fn the_fridge_knows_who_is_talking() {
    let (oa, seen) = openai().await;
    let dir = tempfile::tempdir().unwrap();
    let voices = Voices::with_factory(dir.path(), tone_prints()).unwrap();
    std::fs::write(dir.path().join("voices/model.onnx"), b"stand-in").unwrap();
    let s = server_with(&oa, dir, Some(voices.clone())).await;
    let (_, p) = s
        .call("/api/home/people", TOKEN, json!({"name": "Sarah"}))
        .await;
    let sarah = p["person"]["id"].as_str().unwrap().to_owned();
    let (_, d) = s
        .call("/api/devices", TOKEN, json!({"name": "Fridge"}))
        .await;
    let fridge = d["token"].as_str().unwrap().to_owned();
    let fridge_id = d["device"]["id"].as_str().unwrap().to_owned();
    s.put(
        &format!("/api/devices/{fridge_id}"),
        TOKEN,
        json!({"kind": "fridge"}),
    )
    .await;

    // Sarah reads the three sentences on the fridge.
    let mut last = Value::Null;
    for _ in 0..3 {
        let body: Vec<u8> = tone(220.0, 2.5)
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        last = s
            .client
            .post(format!("{}/api/voices/enrol/{sarah}", s.base))
            .bearer_auth(&fridge)
            .body(body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(last["hint"], "ok", "{last}");
    }
    assert_eq!(last["done"], true);
    let (code, _) = s
        .call(
            &format!("/api/voices/enrol/{sarah}/save"),
            &fridge,
            json!({}),
        )
        .await;
    assert_eq!(code, 200);

    // Before anyone speaks, "me" can't be worked out.
    s.put(
        "/api/voice/settings",
        TOKEN,
        json!({"api_key": "sk-test-0123456789abcdefghij"}),
    )
    .await;
    let out = s.tool(&fridge, "who_is_talking", json!({})).await;
    assert_eq!(out["name"], Value::Null);
    let out = s
        .tool(
            &fridge,
            "add_reminder",
            json!({"text": "Call Nana", "when": "2099-01-05T17:00", "person": "me"}),
        )
        .await;
    assert!(
        out["error"].as_str().unwrap().contains("ask their name"),
        "{out}"
    );

    // The wake-word stream heard Sarah: now "me" is her.
    let pcm: Vec<f32> = tone(230.0, 2.0)
        .iter()
        .map(|&x| x as f32 / 32768.0)
        .collect();
    let h = voices
        .identify(&fridge_id, pcm, argus_server::now_ms())
        .await
        .unwrap();
    assert_eq!(h.person.as_deref(), Some(sarah.as_str()));
    let out = s.tool(&fridge, "who_is_talking", json!({})).await;
    assert_eq!(out["name"], "Sarah");
    let out = s
        .tool(
            &fridge,
            "add_reminder",
            json!({"text": "Call Nana", "when": "2099-01-05T17:00", "person": "me"}),
        )
        .await;
    assert_eq!(out["for"], "Sarah", "{out}");
    // Only on the fridge that heard her.
    let out = s.tool(TOKEN, "who_is_talking", json!({})).await;
    assert_eq!(out["name"], Value::Null);

    // The fridge's call is told voices are known.
    let r = s
        .client
        .post(format!("{}/api/voice/call", s.base))
        .bearer_auth(&fridge)
        .body("v=0\r\no=offer\r\n")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body = seen.lock().unwrap().last().unwrap().1.clone();
    assert!(body.contains("Argus recognises voices"), "{body}");
}
