//! Argus's MQTT broker with a real MQTT client in Zigbee2MQTT's place.

use std::time::Duration;

use argus_server::mqtt::Broker;
use argus_server::zigbee::Zigbee;
use rumqttc::{AsyncClient, Event, EventLoop, LastWill, MqttOptions, Packet, QoS};

async fn start(
    store: std::path::PathBuf,
) -> (std::sync::Arc<Broker>, u16, tokio::task::JoinHandle<()>) {
    let broker = Broker::open(Some(store)).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(broker.clone().serve(listener));
    (broker, port, task)
}

fn client(id: &str, port: u16, will: Option<LastWill>) -> (AsyncClient, EventLoop) {
    let mut o = MqttOptions::new(id, "127.0.0.1", port);
    o.set_keep_alive(Duration::from_secs(5));
    if let Some(w) = will {
        o.set_last_will(w);
    }
    AsyncClient::new(o, 64)
}

/// Polls until a publish arrives on `topic`, returning its payload.
async fn next_on(ev: &mut EventLoop, topic: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::Incoming(Packet::Publish(p)) = ev.poll().await.unwrap()
                && p.topic == topic
            {
                return String::from_utf8(p.payload.to_vec()).unwrap();
            }
        }
    })
    .await
    .expect("no message")
}

async fn until(f: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out");
}

#[tokio::test]
async fn zigbee2mqtt_through_argus() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("retained.json");
    let (broker, port, task) = start(store.clone()).await;
    let (z, mut out) = Zigbee::detached("zigbee2mqtt");
    {
        let z = z.clone();
        broker.subscribe_local("zigbee2mqtt/#", move |t, p| z.handle(t, p));
    }

    // "Zigbee2MQTT": a last will, retained state and devices, QoS 1.
    let will = LastWill::new(
        "zigbee2mqtt/bridge/state",
        r#"{"state":"offline"}"#,
        QoS::AtLeastOnce,
        true,
    );
    let (z2m, mut ev) = client("zigbee2mqtt", port, Some(will));
    z2m.subscribe("zigbee2mqtt/#", QoS::AtLeastOnce)
        .await
        .unwrap();
    z2m.publish(
        "zigbee2mqtt/bridge/state",
        QoS::AtLeastOnce,
        true,
        r#"{"state":"online"}"#,
    )
    .await
    .unwrap();
    z2m.publish(
        "zigbee2mqtt/bridge/devices",
        QoS::AtMostOnce,
        true,
        r#"[{"ieee_address":"0xa1","type":"Router","friendly_name":"plug"}]"#,
    )
    .await
    .unwrap();
    z2m.publish(
        "zigbee2mqtt/plug",
        QoS::ExactlyOnce,
        true,
        r#"{"state":"OFF"}"#,
    )
    .await
    .unwrap();
    let ev_task = tokio::spawn(async move {
        // Argus's request reaches Zigbee2MQTT.
        next_on(&mut ev, "zigbee2mqtt/bridge/request/permit_join").await
    });
    until(|| z.device("0xa1").and_then(|d| d.state).is_some()).await;
    assert!(z.bridge().online);
    assert_eq!(z.device("0xa1").unwrap().state.unwrap()["state"], "OFF");

    z.permit_join(30).unwrap();
    let m = out.recv().await.unwrap();
    broker.publish(&m.topic, m.payload.into(), false);
    assert_eq!(ev_task.await.unwrap(), r#"{"time":30}"#);

    // A second client (the CLI) gets the retained messages on subscribe.
    let (cli, mut cev) = client("cli", port, None);
    cli.subscribe("zigbee2mqtt/bridge/+", QoS::AtMostOnce)
        .await
        .unwrap();
    assert!(
        next_on(&mut cev, "zigbee2mqtt/bridge/devices")
            .await
            .contains("0xa1")
    );

    // Zigbee2MQTT vanishing (no DISCONNECT) fires its will.
    drop(z2m);
    drop(cli);
    task.abort();
    until(|| !z.bridge().online).await;

    // Retained messages survive a restart.
    broker.save().unwrap();
    let (_b2, port2, _t2) = start(store).await;
    let (cli, mut cev) = client("cli2", port2, None);
    cli.subscribe("zigbee2mqtt/plug", QoS::AtMostOnce)
        .await
        .unwrap();
    assert_eq!(
        next_on(&mut cev, "zigbee2mqtt/plug").await,
        r#"{"state":"OFF"}"#
    );
}

#[tokio::test]
async fn serve_runs_its_own_broker() {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg: argus_server::zigbee::ZigbeeConfig =
        toml::from_str(&format!(r#"broker = "127.0.0.1:{port}""#)).unwrap();
    let z = Zigbee::serve(&cfg, dir.path()).unwrap();
    // A second one on the same port fails with a clear error.
    let err = Zigbee::serve(&cfg, dir.path()).err().unwrap();
    assert!(format!("{err:#}").contains("still running"), "{err:#}");

    let (c, mut ev) = client("zigbee2mqtt", port, None);
    c.subscribe("zigbee2mqtt/bridge/request/#", QoS::AtMostOnce)
        .await
        .unwrap();
    c.publish(
        "zigbee2mqtt/bridge/state",
        QoS::AtLeastOnce,
        true,
        r#"{"state":"online"}"#,
    )
    .await
    .unwrap();
    let got =
        tokio::spawn(
            async move { next_on(&mut ev, "zigbee2mqtt/bridge/request/permit_join").await },
        );
    until(|| z.bridge().online).await;
    // Requests go out from the broker's own thread.
    tokio::time::sleep(Duration::from_millis(100)).await; // SUBACK first
    z.permit_join(0).unwrap();
    assert_eq!(got.await.unwrap(), r#"{"time":0}"#);
}
