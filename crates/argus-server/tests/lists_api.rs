//! Lists and reminders over HTTP: a phone that belongs to someone signs
//! what it adds, long polls see changes, and reminders take a person.

use std::sync::Arc;

use argus_server::devices::Devices;
use argus_server::home::Home;
use argus_server::http::{self, AppState};
use argus_server::lists::Lists;
use argus_server::live::Live;
use argus_server::reminders::Reminders;
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

struct Server {
    base: String,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

async fn server() -> Server {
    let dir = tempfile::tempdir().unwrap();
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
    Server {
        base,
        client: reqwest::Client::new(),
        _dir: dir,
    }
}

#[tokio::test]
async fn lists_and_reminders() {
    use reqwest::Method;
    let s = server().await;

    // Sarah's phone.
    let (_, p) = s
        .call(
            Method::POST,
            "/api/home/people",
            TOKEN,
            Some(json!({"name": "Sarah"})),
        )
        .await;
    let sarah = p["person"]["id"].as_str().unwrap().to_owned();
    let (_, d) = s
        .call(
            Method::POST,
            "/api/devices",
            TOKEN,
            Some(json!({"name": "Sarah's Pixel"})),
        )
        .await;
    let phone = d["token"].as_str().unwrap().to_owned();
    let dev = d["device"]["id"].as_str().unwrap().to_owned();
    s.call(
        Method::PUT,
        &format!("/api/devices/{dev}"),
        TOKEN,
        Some(json!({"person": sarah})),
    )
    .await;

    let (code, l) = s.call(Method::GET, "/api/lists", &phone, None).await;
    assert_eq!(code, 200);
    let list = l["lists"][0]["id"].as_str().unwrap().to_owned();
    let v0 = l["version"].as_u64().unwrap();

    // A long poll wakes when the phone adds to the list.
    let base = s.base.clone();
    let waiter = tokio::spawn(async move {
        let started = std::time::Instant::now();
        let v: Value = reqwest::Client::new()
            .get(format!("{base}/api/lists?after={v0}"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        (v, started.elapsed())
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let (code, added) = s
        .call(
            Method::POST,
            &format!("/api/lists/{list}/items"),
            &phone,
            Some(json!({"text": "milk, bread"})),
        )
        .await;
    assert_eq!(code, 201);
    assert_eq!(added["items"][0]["by"], sarah.as_str());
    let (seen, took) = waiter.await.unwrap();
    assert!(took.as_secs() < 5);
    assert_eq!(seen["lists"][0]["items"].as_array().unwrap().len(), 2);

    let milk = added["items"][0]["id"].as_str().unwrap();
    let (code, i) = s
        .call(
            Method::PUT,
            &format!("/api/lists/{list}/items/{milk}"),
            &phone,
            Some(json!({"done": true})),
        )
        .await;
    assert_eq!(code, 200);
    assert_eq!(i["item"]["done"], true);
    let (_, c) = s
        .call(
            Method::POST,
            &format!("/api/lists/{list}/clear"),
            &phone,
            None,
        )
        .await;
    assert_eq!(c["removed"], 1);

    // Reminders: for Sarah, from her phone; an unknown person is refused.
    let due = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let (code, _) = s
        .call(
            Method::POST,
            "/api/reminders",
            &phone,
            Some(json!({"text": "x", "due_ms": due, "person": "nobody"})),
        )
        .await;
    assert_eq!(code, 400);
    let (code, r) = s
        .call(
            Method::POST,
            "/api/reminders",
            &phone,
            Some(json!({"text": "Bins out", "due_ms": due, "person": sarah, "repeat": "weekly"})),
        )
        .await;
    assert_eq!(code, 201, "{r}");
    assert_eq!(r["reminder"]["by"], sarah.as_str());
    let id = r["reminder"]["id"].as_str().unwrap();
    let (_, all) = s.call(Method::GET, "/api/reminders", &phone, None).await;
    assert_eq!(all["reminders"].as_array().unwrap().len(), 1);

    // Ticked off: a weekly one moves a week on.
    let (_, r) = s
        .call(
            Method::PUT,
            &format!("/api/reminders/{id}"),
            &phone,
            Some(json!({"done": true})),
        )
        .await;
    assert_eq!(r["reminder"]["due_ms"], due + 7 * 86_400_000);

    // Sarah leaves: the reminder becomes the family's.
    s.call(
        Method::DELETE,
        &format!("/api/home/people/{sarah}"),
        TOKEN,
        None,
    )
    .await;
    let (_, all) = s.call(Method::GET, "/api/reminders", TOKEN, None).await;
    assert_eq!(all["reminders"][0]["person"], Value::Null);
    let (code, _) = s
        .call(Method::DELETE, &format!("/api/reminders/{id}"), TOKEN, None)
        .await;
    assert_eq!(code, 204);
}
