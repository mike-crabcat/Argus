//! The household over HTTP: people, the fridge device, settings and the
//! weather (against a stand-in for Open-Meteo).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use argus_server::devices::Devices;
use argus_server::home::Home;
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use argus_server::weather::Client;
use axum::routing::get;
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

const FORECAST: &str = r#"{
  "current": {"temperature_2m": 27.4, "weather_code": 1, "is_day": 1, "wind_speed_10m": 12.0},
  "hourly": {"time": [4102444800], "temperature_2m": [26.0], "weather_code": [2],
             "precipitation_probability": [10]},
  "daily": {"time": [4102444800], "weather_code": [61], "temperature_2m_max": [31.0],
            "temperature_2m_min": [18.0], "precipitation_probability_max": [70],
            "sunrise": [4102466400], "sunset": [4102516800]}
}"#;

const PLACES: &str = r#"{"results":[{"name":"Perth","latitude":-31.95,"longitude":115.86,
  "admin1":"Western Australia","country":"Australia"}]}"#;

struct Server {
    base: String,
    client: reqwest::Client,
    forecasts: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
}

/// A stand-in for Open-Meteo that counts forecast requests.
async fn open_meteo() -> (String, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let count = n.clone();
    let app = axum::Router::new()
        .route(
            "/forecast",
            get(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async { FORECAST }
            }),
        )
        .route("/search", get(|| async { PLACES }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, n)
}

async fn server() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let (meteo, forecasts) = open_meteo().await;
    let home = Home::open(
        dir.path(),
        vec!["doorbell".into(), "garage".into()],
        Client::new(&format!("{meteo}/forecast"), &format!("{meteo}/search")),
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
    Server {
        base,
        client: reqwest::Client::new(),
        forecasts,
        _dir: dir,
    }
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

    async fn get(&self, path: &str, token: &str) -> (u16, Value) {
        self.call(reqwest::Method::GET, path, token, None).await
    }
}

#[tokio::test]
async fn people_and_the_fridge_device() {
    let s = server().await;
    let (st, body) = s
        .call(
            reqwest::Method::POST,
            "/api/home/people",
            TOKEN,
            Some(json!({ "name": "Mike" })),
        )
        .await;
    assert_eq!(st, 201, "{body}");
    let mike = body["person"]["id"].as_str().unwrap().to_owned();
    assert_eq!(body["person"]["role"], "adult");

    // A phone, given to Mike; then a tablet, marked as the fridge.
    let (_, phone) = s
        .call(
            reqwest::Method::POST,
            "/api/devices",
            TOKEN,
            Some(json!({ "name": "Mike's phone" })),
        )
        .await;
    let (phone_id, phone_token) = (
        phone["device"]["id"].as_str().unwrap().to_owned(),
        phone["token"].as_str().unwrap().to_owned(),
    );
    let (st, body) = s
        .call(
            reqwest::Method::PUT,
            &format!("/api/devices/{phone_id}"),
            TOKEN,
            Some(json!({ "person": mike })),
        )
        .await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["device"]["kind"], "phone");
    let (st, _) = s
        .call(
            reqwest::Method::PUT,
            &format!("/api/devices/{phone_id}"),
            TOKEN,
            Some(json!({ "person": "nobody" })),
        )
        .await;
    assert_eq!(st, 400);

    let (_, info) = s.get("/api/info", &phone_token).await;
    assert_eq!(info["role"], "device");
    assert_eq!(info["device"]["kind"], "phone");
    assert_eq!(info["device"]["person"]["name"], "Mike");
    let (_, info) = s.get("/api/info", TOKEN).await;
    assert!(info["device"].is_null());

    let (_, tablet) = s
        .call(
            reqwest::Method::POST,
            "/api/devices",
            TOKEN,
            Some(json!({ "name": "Fridge" })),
        )
        .await;
    let tablet_id = tablet["device"]["id"].as_str().unwrap().to_owned();
    let tablet_token = tablet["token"].as_str().unwrap().to_owned();
    let (st, _) = s
        .call(
            reqwest::Method::PUT,
            &format!("/api/devices/{tablet_id}"),
            TOKEN,
            Some(json!({ "kind": "fridge" })),
        )
        .await;
    assert_eq!(st, 200);
    let (_, info) = s.get("/api/info", &tablet_token).await;
    assert_eq!(info["device"]["kind"], "fridge");
    assert!(info["device"]["person"].is_null());

    // Devices see the household but can't change it.
    let (st, home) = s.get("/api/home", &tablet_token).await;
    assert_eq!(st, 200);
    assert_eq!(home["people"][0]["name"], "Mike");
    assert_eq!(home["cameras"], json!(["doorbell", "garage"]));
    let (st, _) = s
        .call(
            reqwest::Method::POST,
            "/api/home/people",
            &tablet_token,
            Some(json!({ "name": "Intruder" })),
        )
        .await;
    assert_eq!(st, 403);
    let (st, _) = s
        .call(
            reqwest::Method::PUT,
            &format!("/api/devices/{tablet_id}"),
            &tablet_token,
            Some(json!({ "kind": "phone" })),
        )
        .await;
    assert_eq!(st, 403);

    // Removing Mike takes him off his phone.
    let (st, _) = s
        .call(
            reqwest::Method::DELETE,
            &format!("/api/home/people/{mike}"),
            TOKEN,
            None,
        )
        .await;
    assert_eq!(st, 204);
    let (_, info) = s.get("/api/info", &phone_token).await;
    assert!(info["device"]["person"].is_null());
}

#[tokio::test]
async fn settings_and_weather() {
    let s = server().await;
    // No place yet: no weather.
    let (st, _) = s.get("/api/weather", TOKEN).await;
    assert_eq!(st, 404);

    let (st, places) = s.get("/api/home/places?q=Perth", TOKEN).await;
    assert_eq!(st, 200, "{places}");
    let place = places["places"][0].clone();
    assert_eq!(place["region"], "Western Australia, Australia");

    let (st, body) = s
        .call(
            reqwest::Method::PUT,
            "/api/home/settings",
            TOKEN,
            Some(json!({ "place": place, "doorbell": "doorbell",
                         "night": { "enabled": true, "from": "21:30", "to": "06:30" } })),
        )
        .await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["settings"]["night"]["from"], "21:30");

    let (st, w) = s.get("/api/weather", TOKEN).await;
    assert_eq!(st, 200, "{w}");
    assert_eq!(w["place"], "Perth");
    assert_eq!(w["now"]["temp"], 27.4);
    assert_eq!(w["days"][0]["rain"], 70.0);
    // The second ask is served from the cache.
    let (st, _) = s.get("/api/weather", TOKEN).await;
    assert_eq!(st, 200);
    assert_eq!(s.forecasts.load(Ordering::SeqCst), 1);

    let (st, _) = s
        .call(
            reqwest::Method::PUT,
            "/api/home/settings",
            TOKEN,
            Some(json!({ "doorbell": "porch" })),
        )
        .await;
    assert_eq!(st, 400);
}
