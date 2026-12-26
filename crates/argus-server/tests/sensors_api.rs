//! /api/sensors: latest readings and history, for any token.

use std::sync::Arc;

use argus_server::devices::Devices;
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use argus_server::sensors::Sensors;
use argus_server::zigbee::Zigbee;
use serde_json::Value;

const TOKEN: &str = "main-secret";

#[tokio::test]
async fn sensors_api() {
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::open(dir.path()).unwrap());
    let (_, phone) = devices.create("phone", 0).unwrap();
    let (z, _out) = Zigbee::detached("zigbee2mqtt");
    z.handle(
        "zigbee2mqtt/bridge/devices",
        r#"[{"ieee_address":"0x00158d0001","type":"EndDevice","friendly_name":"Mikes Office Temp",
              "supported":true,"interview_completed":true,
              "definition":{"model":"WSDCGQ11LM","vendor":"Aqara","exposes":[
                {"type":"numeric","property":"temperature","unit":"°C"},
                {"type":"numeric","property":"humidity","unit":"%"},
                {"type":"numeric","property":"pressure","unit":"hPa"}]}},
             {"ieee_address":"0xa1","type":"EndDevice","friendly_name":"door",
              "definition":{"exposes":[{"type":"binary","property":"contact"}]}}]"#
            .as_bytes(),
    );
    z.handle(
        "zigbee2mqtt/Mikes Office Temp",
        br#"{"temperature":23.8,"humidity":54,"pressure":1013}"#,
    );
    let sensors = Sensors::open(z.clone(), dir.path(), Default::default()).unwrap();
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
        sensors: Some(sensors),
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
        .get(format!("{base}/api/sensors"))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["thresholds"]["stale_ms"], 75 * 60 * 1000);
    assert_eq!(list["band"]["cold_below"], 19.0);
    let s = list["sensors"].as_array().unwrap();
    let office = s.iter().find(|d| d["ieee"] == "0x00158d0001").unwrap();
    assert_eq!(office["reading"]["temperature"], 23.8);
    assert_eq!(office["status"], "fresh");
    assert_eq!(office["kinds"][0], "temperature");
    let door = s.iter().find(|d| d["ieee"] == "0xa1").unwrap();
    assert_eq!(door["status"], "unknown");
    assert_eq!(door["kinds"][0], "contact");

    let h: Value = c
        .get(format!(
            "{base}/api/sensors/0x00158d0001/history?kind=humidity"
        ))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["points"].as_array().unwrap().len(), 1);
    assert_eq!(h["points"][0][1], 54.0);

    let r = c
        .get(format!("{base}/api/sensors/0xa1/history?kind=colour"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = c.get(format!("{base}/api/sensors")).send().await.unwrap();
    assert_eq!(r.status(), 401);
}
