//! /api/garage: set up in the app (main token only), a door test before
//! Argus closes anything, then any signed-in phone can open; a close waits
//! for the camera to show an empty doorway.

use std::sync::Arc;
use std::time::Duration;

use argus_server::detect::{Detector, Found, Latest};
use argus_server::devices::Devices;
use argus_server::garage::{Garage, Wiring};
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use argus_server::zigbee::{Outgoing, Zigbee};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

const TOKEN: &str = "main-secret";

async fn next_set(out: &mut UnboundedReceiver<Outgoing>) -> Outgoing {
    tokio::time::timeout(Duration::from_secs(4), out.recv())
        .await
        .expect("a message for the switch")
        .unwrap()
}

fn found(detections: Vec<argus_detect::model::Detection>) -> Found {
    Found {
        camera: Arc::from("garage"),
        wall_us: argus_server::now_ms() * 1000,
        width: 640,
        height: 480,
        detections,
    }
}

/// A four-channel relay (channel 2 runs the opener) and a contact sensor.
const DEVICES: &[u8] = br#"[
  {"ieee_address":"0xr1","type":"Router","friendly_name":"Workshop relay",
   "supported":true,"interview_completed":true,
   "definition":{"model":"TS0004","vendor":"Tuya","description":"4 gang switch","exposes":[
     {"type":"switch","endpoint":"l1","features":[{"type":"binary","name":"state","property":"state_l1","access":7,"value_on":"ON","value_off":"OFF"}]},
     {"type":"switch","endpoint":"l2","features":[{"type":"binary","name":"state","property":"state_l2","access":7,"value_on":"ON","value_off":"OFF"}]},
     {"type":"switch","endpoint":"l3","features":[{"type":"binary","name":"state","property":"state_l3","access":7,"value_on":"ON","value_off":"OFF"}]},
     {"type":"switch","endpoint":"l4","features":[{"type":"binary","name":"state","property":"state_l4","access":7,"value_on":"ON","value_off":"OFF"}]}]}},
  {"ieee_address":"0xc1","type":"EndDevice","friendly_name":"Garage contact",
   "supported":true,"interview_completed":true,
   "definition":{"model":"MCCGQ11LM","vendor":"Aqara","description":"Door sensor","exposes":[
     {"type":"binary","name":"contact","property":"contact","access":1,"value_on":false,"value_off":true},
     {"type":"numeric","name":"battery","property":"battery","access":1}]}}
]"#;

#[tokio::test]
async fn garage_api() {
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::open(dir.path()).unwrap());
    let (_, phone) = devices.create("Mike's iPhone", 0).unwrap();
    let (z, mut out) = Zigbee::detached("zigbee2mqtt");
    z.handle("zigbee2mqtt/bridge/devices", DEVICES);
    z.handle(
        "zigbee2mqtt/Workshop relay",
        br#"{"state_l1":"ON","state_l2":"OFF","state_l3":"OFF","state_l4":"OFF"}"#,
    );
    z.handle(
        "zigbee2mqtt/Garage contact",
        br#"{"contact":true,"battery":87}"#,
    );
    let latest = Arc::new(Latest::default());
    let g = Garage::open(
        Wiring {
            zigbee: z.clone(),
            latest: latest.clone(),
            detector: Some(Detector::stub(&["garage"])),
            notifier: None,
            snapshots: Default::default(),
            cameras: vec!["garage".into(), "driveway".into()],
            tz: chrono_tz::Australia::Perth,
        },
        dir.path(),
    )
    .unwrap();
    g.spawn();
    let state = AppState {
        live: Arc::new(Live::default()),
        token: Some(Arc::from(TOKEN)),
        web_root: None,
        recordings: None,
        devices: Some(devices),
        public_url: None,
        plan: None,
        agent: None,
        alerts: None,
        snapshots: None,
        zigbee: Some(z.clone()),
        sensors: None,
        garage: Some(g.clone()),
        home: None,
        calendar: None,
        lists: None,
        reminders: None,
        voice: None,
        doorbell: None,
        greeter: None,
        wake: None,
        faces: None,
        voices: None,
        zones: None,
        assistants: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(http::serve(listener, state));
    let c = reqwest::Client::new();
    let get = |path: &str, token: &str| {
        let (c, url, token) = (c.clone(), format!("{base}{path}"), token.to_owned());
        async move {
            c.get(url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let post = |path: &str, token: &str, body: Value| {
        let (c, url, token) = (c.clone(), format!("{base}{path}"), token.to_owned());
        async move {
            c.post(url)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let step = |s: &str| post("/api/garage/test", TOKEN, json!({ "step": s }));

    // Not set up yet: the app can offer to.
    let s = get("/api/garage", &phone).await;
    assert_eq!(s["configured"], false);
    assert_eq!(s["can_set_up"], true);

    // What can be picked: each channel of the relay, and the sensor.
    let st = get("/api/garage/settings", &phone).await;
    assert_eq!(st["can_edit"], false);
    assert_eq!(st["switches"][0]["channels"].as_array().unwrap().len(), 4);
    assert_eq!(st["switches"][0]["channels"][1]["property"], "state_l2");
    assert_eq!(st["switches"][0]["channels"][0]["value"], "ON");
    assert_eq!(st["sensors"].as_array().unwrap().len(), 1);
    assert_eq!(st["sensors"][0]["closed"], true);
    assert_eq!(st["cameras"][0]["detecting"], true);
    assert_eq!(st["cameras"][1]["detecting"], false);

    // Set up: channel 2 of the relay. Phones can't change settings.
    let mut cfg = st["defaults"].clone();
    cfg["switch"] = json!("0xr1");
    cfg["switch_property"] = json!("state_l2");
    cfg["sensor"] = json!("0xc1");
    cfg["camera"] = json!("garage");
    cfg["clear_seconds"] = json!(0);
    let put = |token: &str, body: &Value| {
        c.put(format!("{base}/api/garage/settings"))
            .bearer_auth(token)
            .json(body)
            .send()
    };
    assert_eq!(put(&phone, &cfg).await.unwrap().status(), 403);
    let r = put(TOKEN, &cfg).await.unwrap();
    assert_eq!(r.status(), 200);
    let st: Value = r.json().await.unwrap();
    assert_eq!(st["config"]["switch_property"], "state_l2");
    assert_eq!(st["tested"], false);
    assert_eq!(st["changes"][0]["what"], "Set up");
    assert!(dir.path().join("garage/settings.json").exists());
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get("/api/garage", &phone).await;
    assert_eq!(s["configured"], true);
    assert_eq!(s["phase"], "closed");
    assert_eq!(s["sensor_battery"], 87.0);
    assert_eq!(s["tested"], false);

    // The other channels still switch from the Zigbee panel; the
    // garage's doesn't.
    let r = post(
        "/api/zigbee/devices/0xr1/set",
        TOKEN,
        json!({"state_l1": "OFF"}),
    )
    .await;
    assert!(r.status().is_success(), "{}", r.status());
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l1":"OFF"}"#);
    let r = post(
        "/api/zigbee/devices/0xr1/set",
        TOKEN,
        json!({"state_l2": "ON"}),
    )
    .await;
    assert_eq!(r.status(), 409);

    // The door test: open, timed.
    assert_eq!(step("start").await.status(), 200);
    let on = next_set(&mut out).await;
    assert_eq!(on.topic, "zigbee2mqtt/0xr1/set");
    assert_eq!(on.payload, r#"{"state_l2":"ON"}"#);
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l2":"OFF"}"#);
    // Too early: the sensor hasn't seen it move.
    assert_eq!(step("opened").await.status(), 409);
    z.handle("zigbee2mqtt/Garage contact", br#"{"contact":false}"#);
    tokio::time::sleep(Duration::from_millis(1900)).await;
    assert_eq!(step("opened").await.status(), 200);
    let s = get("/api/garage", TOKEN).await;
    assert_eq!(s["test"]["stage"], "opened");
    assert_eq!(s["travel_ms"], 3000);
    assert_eq!(s["phase"], "open");
    // Settings can't change while the test runs.
    assert_eq!(put(TOKEN, &cfg).await.unwrap().status(), 409);

    // The stop check: a close, pulsed again halfway.
    latest.put(&found(vec![]));
    assert_eq!(step("stop_check").await.status(), 200);
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l2":"ON"}"#);
    let _off = next_set(&mut out).await;
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l2":"ON"}"#);
    let _off = next_set(&mut out).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = get("/api/garage", TOKEN).await;
    assert_eq!(s["test"]["stage"], "answer");
    assert_eq!(s["log"][0]["what"], "stopped");
    assert_eq!(s["log"][0]["by"], "Door test");
    let r = post(
        "/api/garage/test",
        TOKEN,
        json!({"step": "answer", "stop": "stopped"}),
    )
    .await;
    assert_eq!(r.status(), 200);
    // It stopped part-way: open it fully before the last close.
    assert_eq!(step("close").await.status(), 409);
    tokio::time::sleep(Duration::from_millis(2600)).await;
    assert_eq!(step("reopen").await.status(), 200);
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l2":"ON"}"#);
    let _off = next_set(&mut out).await;
    assert_eq!(step("reopened").await.status(), 200);

    // The last close, then the test has passed.
    latest.put(&found(vec![]));
    let r = step("close").await;
    let code = r.status();
    let text = r.text().await.unwrap();
    let s = get("/api/garage", TOKEN).await;
    assert_eq!(code, 200, "{text} {s}");
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l2":"ON"}"#);
    let _off = next_set(&mut out).await;
    z.handle("zigbee2mqtt/Garage contact", br#"{"contact":true}"#);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get("/api/garage", &phone).await;
    assert_eq!(s["phase"], "closed");
    assert_eq!(s["tested"], true);
    assert_eq!(s["test"]["stage"], "passed");
    let st = get("/api/garage/settings", TOKEN).await;
    assert_eq!(st["test_result"]["stop"], "stopped");
    assert_eq!(st["test_result"]["travel_seconds"], 3);
    assert_eq!(st["changes"][0]["what"], "Door test passed");

    // A phone opens it (pulses are at least 3 s apart).
    tokio::time::sleep(Duration::from_millis(2600)).await;
    let r = post("/api/garage/open", &phone, json!({})).await;
    assert_eq!(r.status(), 200);
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l2":"ON"}"#);
    let _off = next_set(&mut out).await;
    z.handle("zigbee2mqtt/Garage contact", br#"{"contact":false}"#);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get("/api/garage", &phone).await;
    assert_eq!(s["phase"], "opening");
    assert_eq!(s["log"][0]["by"], "Mike's iPhone");
    tokio::time::sleep(Duration::from_millis(3000)).await;

    // Open. With a person in the doorway, a close waits.
    latest.put(&found(vec![argus_detect::model::Detection {
        label: "person",
        class: "person",
        score: 0.9,
        bbox: [200.0, 100.0, 300.0, 460.0],
        foot: None,
    }]));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get("/api/garage", &phone).await;
    assert_eq!(s["phase"], "open");
    assert_eq!(s["doorway"]["state"], "blocked");
    let d = get("/api/garage/detections/garage", &phone).await;
    assert_eq!(d["boxes"][0]["label"], "person");
    let r = post("/api/garage/close", TOKEN, json!({})).await;
    assert_eq!(r.status(), 200);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(out.try_recv().is_err(), "no pulse while someone is there");
    // They leave: it closes.
    latest.put(&found(vec![]));
    assert_eq!(next_set(&mut out).await.payload, r#"{"state_l2":"ON"}"#);
    let _off = next_set(&mut out).await;
    z.handle("zigbee2mqtt/Garage contact", br#"{"contact":true}"#);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get("/api/garage", &phone).await;
    assert_eq!(s["phase"], "closed");
    assert_eq!(s["log"][0]["by"], "Computer");

    // Alerts change; the test still holds. Then undo.
    cfg = get("/api/garage/settings", TOKEN).await["config"].clone();
    cfg["left_open_minutes"] = json!(30);
    let st: Value = put(TOKEN, &cfg).await.unwrap().json().await.unwrap();
    assert_eq!(st["changes"][0]["what"], "Changed alerts");
    assert_eq!(st["tested"], true);
    // Another channel needs a new test.
    cfg["switch_property"] = json!("state_l3");
    let st: Value = put(TOKEN, &cfg).await.unwrap().json().await.unwrap();
    assert_eq!(st["tested"], false);
    let s = get("/api/garage", TOKEN).await;
    assert_eq!(s["can_close"], false);
    let r = post("/api/garage/settings/undo", TOKEN, json!({})).await;
    let st: Value = r.json().await.unwrap();
    assert_eq!(st["config"]["switch_property"], "state_l2");
    assert_eq!(st["tested"], true);

    // Keep open: alerts and auto-close pause.
    let r = post("/api/garage/snooze", &phone, json!({"minutes": 60})).await;
    assert_eq!(r.status(), 200);
    let s: Value = r.json().await.unwrap();
    assert!(s["snooze_until_ms"].as_i64().unwrap() > argus_server::now_ms());
    let r = c.get(format!("{base}/api/garage")).send().await.unwrap();
    assert_eq!(r.status(), 401, "a token is needed");

    // Removed: back to "not set up"; the log stays on disk.
    let r = c
        .delete(format!("{base}/api/garage/settings"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let s = get("/api/garage", &phone).await;
    assert_eq!(s["configured"], false);
    assert!(dir.path().join("garage/state.json").exists());
}
