//! /api/garage: any signed-in phone can open; a close waits for the
//! camera to show an empty doorway.

use std::sync::Arc;
use std::time::Duration;

use argus_server::detect::{Found, Latest};
use argus_server::devices::Devices;
use argus_server::garage::{Garage, GarageConfig};
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use argus_server::zigbee::{Outgoing, Zigbee};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

const TOKEN: &str = "main-secret";

async fn next_set(out: &mut UnboundedReceiver<Outgoing>) -> Outgoing {
    tokio::time::timeout(Duration::from_secs(3), out.recv())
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

#[tokio::test]
async fn garage_api() {
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::open(dir.path()).unwrap());
    let (_, phone) = devices.create("Mike's iPhone", 0).unwrap();
    let (z, mut out) = Zigbee::detached("zigbee2mqtt");
    z.handle(
        "zigbee2mqtt/bridge/devices",
        br#"[{"ieee_address":"0xr1","type":"Router","friendly_name":"Garage relay",
              "supported":true,"interview_completed":true},
             {"ieee_address":"0xc1","type":"EndDevice","friendly_name":"Garage contact",
              "supported":true,"interview_completed":true}]"#,
    );
    z.handle(
        "zigbee2mqtt/Garage contact",
        br#"{"contact":true,"battery":87}"#,
    );
    let cfg: GarageConfig = toml::from_str(
        r#"
        switch = "Garage relay"
        sensor = "0xc1"
        camera = "garage"
        travel_seconds = 3
        clear_seconds = 0
        "#,
    )
    .unwrap();
    let latest = Arc::new(Latest::default());
    let g = Garage::open(
        cfg,
        z.clone(),
        Some(latest.clone()),
        None,
        None,
        chrono_tz::Australia::Perth,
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
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(http::serve(listener, state));
    let c = reqwest::Client::new();
    let get = |c: reqwest::Client, base: String, phone: String| async move {
        c.get(format!("{base}/api/garage"))
            .bearer_auth(&phone)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get(c.clone(), base.clone(), phone.clone()).await;
    assert_eq!(s["configured"], true);
    assert_eq!(s["phase"], "closed");
    assert_eq!(s["sensor_battery"], 87.0);
    assert_eq!(s["can_open"], true);
    assert_eq!(s["can_close"], false);

    // A phone opens it: a pulse, on then off.
    let r = c
        .post(format!("{base}/api/garage/open"))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let on = next_set(&mut out).await;
    assert_eq!(on.topic, "zigbee2mqtt/0xr1/set");
    assert_eq!(on.payload, r#"{"state":"ON"}"#);
    assert_eq!(next_set(&mut out).await.payload, r#"{"state":"OFF"}"#);
    z.handle(
        "zigbee2mqtt/Garage contact",
        br#"{"contact":false,"battery":87}"#,
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get(c.clone(), base.clone(), phone.clone()).await;
    assert_eq!(s["phase"], "opening");
    assert_eq!(s["log"][0]["what"], "opened");
    assert_eq!(s["log"][0]["by"], "Mike's iPhone");
    // Not while it's still opening.
    let r = c
        .post(format!("{base}/api/garage/close"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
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
    let s = get(c.clone(), base.clone(), phone.clone()).await;
    assert_eq!(s["phase"], "open");
    assert_eq!(s["doorway"]["state"], "blocked");
    let r = c
        .post(format!("{base}/api/garage/close"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let s: Value = r.json().await.unwrap();
    assert_eq!(s["armed"]["by"], "Computer");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(out.try_recv().is_err(), "no pulse while someone is there");

    // They leave: it closes.
    latest.put(&found(vec![]));
    assert_eq!(next_set(&mut out).await.payload, r#"{"state":"ON"}"#);
    let s = get(c.clone(), base.clone(), phone.clone()).await;
    assert_eq!(s["phase"], "closing");
    let _off = next_set(&mut out).await;
    z.handle("zigbee2mqtt/Garage contact", br#"{"contact":true}"#);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = get(c.clone(), base.clone(), phone.clone()).await;
    assert_eq!(s["phase"], "closed");
    assert_eq!(s["log"][0]["what"], "closed");
    assert_eq!(s["log"][0]["by"], "Computer");

    // Keep open: alerts and auto-close pause.
    let r = c
        .post(format!("{base}/api/garage/snooze"))
        .bearer_auth(&phone)
        .json(&json!({"minutes": 60}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let s: Value = r.json().await.unwrap();
    assert!(s["snooze_until_ms"].as_i64().unwrap() > argus_server::now_ms());
    let r = c.get(format!("{base}/api/garage")).send().await.unwrap();
    assert_eq!(r.status(), 401, "a token is needed");
}
