//! /api/zigbee: the device list for any token, changes for the main one.

use std::sync::Arc;

use argus_server::devices::Devices;
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use argus_server::zigbee::Zigbee;
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

#[tokio::test]
async fn zigbee_api() {
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::open(dir.path()).unwrap());
    let (_, phone) = devices.create("phone", 0).unwrap();
    let (z, mut out) = Zigbee::detached("zigbee2mqtt");
    z.handle("zigbee2mqtt/bridge/state", br#"{"state":"online"}"#);
    z.handle(
        "zigbee2mqtt/bridge/devices",
        br#"[{"ieee_address":"0xa1","type":"EndDevice","friendly_name":"door",
              "supported":true,"interview_completed":true,
              "definition":{"model":"MCCGQ11LM","vendor":"Aqara"}}]"#,
    );
    z.handle("zigbee2mqtt/door", br#"{"contact":false,"battery":90}"#);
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
        garage: None,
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

    let list: Value = c
        .get(format!("{base}/api/zigbee"))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["bridge"]["online"], true);
    assert_eq!(list["devices"][0]["name"], "door");
    assert_eq!(list["devices"][0]["state"]["contact"], false);

    // A phone can look but not pair.
    let r = c
        .post(format!("{base}/api/zigbee/permit_join"))
        .bearer_auth(&phone)
        .json(&json!({"seconds": 60}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert!(out.try_recv().is_err());

    let r = c
        .post(format!("{base}/api/zigbee/permit_join"))
        .bearer_auth(TOKEN)
        .json(&json!({"seconds": 60}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let m = out.try_recv().unwrap();
    assert_eq!(m.topic, "zigbee2mqtt/bridge/request/permit_join");
    assert_eq!(m.payload, r#"{"time":60}"#);

    let r = c
        .put(format!("{base}/api/zigbee/devices/0xa1"))
        .bearer_auth(TOKEN)
        .json(&json!({"name": "Front door"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    assert_eq!(
        out.try_recv().unwrap().payload,
        r#"{"from":"0xa1","to":"Front door"}"#
    );

    let r = c
        .delete(format!("{base}/api/zigbee/devices/0xff"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // The app's live panel: ?after= waits for the next change.
    let v = list["version"].as_u64().unwrap();
    assert!(list["now_ms"].as_i64().unwrap() > 0);
    assert_eq!(list["joins"], json!([]));
    let z2 = z.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        z2.handle(
            "zigbee2mqtt/bridge/event",
            br#"{"type":"device_joined","data":{"ieee_address":"0xb2","friendly_name":"0xb2"}}"#,
        );
    });
    let next: Value = c
        .get(format!("{base}/api/zigbee?after={v}"))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(next["version"].as_u64().unwrap() > v);
    assert_eq!(next["joins"][0]["ieee"], "0xb2");
    assert_eq!(next["joins"][0]["status"], "joined");
}
