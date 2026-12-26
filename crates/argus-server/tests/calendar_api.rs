//! The family calendar over HTTP, against a stand-in for Google: the
//! key, adding calendars, reading them, and adding, changing and removing
//! events.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use argus_server::assistants::Assistants;
use argus_server::calendar::{Calendars, Google};
use argus_server::home::Home;
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

/// A throwaway RSA key made for this test; it signs nothing real.
const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCv8qWL9z8R0Y0E\n1etgObDh6XM5bz0sX4Y4tZbyIGfyTBIW6RgZcA1pbb1qBpnmFHKusrQcAuTvAIi8\nMNaDimrGGINF4KH7njACblJGZ4bddW7ksPCYbVT4TjPcX2TSsR6/waexjhudilNB\nI0hQ/yimBzfn5EhHeUMl4OMqJU6pDc+EyO3KgglPZ8EuvzaiX6s0V16Z00nkG+6B\n6VJV1CwTFbxjfqkWtyhs6A2GbTxxWXUJIAjTqZX/yDlnuhgfhehLmbImj5fii/1p\n5d4uD+MznGACCcF3HHnFOLgtmOhIo6Q/GpHMA3DYXn3wqcDL1TUJGpW2/UByK+aC\nP4g/yxcZAgMBAAECggEADa1glhFJu1JdUndonSnO6LjThq7xg+4HCoh/K+I+AlVM\ngLBs+ak+uafYthG+S+biBVeJ7bWB41xYxLxNKJuNckm8hqWQIfWpiL7XsXZhwvxa\neveQNGEnXkgB+wsFVOWE3OYqaYCBAA2dLC6YdAdpuwJLo8CYp8my4RJqxj9xLm3t\ng1Q95WMxv1HUkkuOncyXusg1LtSb4Ops9Qwot/s8NxPWJ53NeQG1GtIx4KKgRWjv\nh+p8IU7ZDzrHOcOOrHiN87YV+Muo5m0ZraFr+qh5UR1Y0tWFaoR1wFNybMBKmoME\nhzc0CPGnXeVgHKi6S28FlAPxLuaFgSryEQzZUcFAiwKBgQD33NI3FlD4Fvnrkmwg\nZj+bZor0QgJ5q1V8UKMtjsP4U0aI+KKbqk3z1wUR7Ydfi95qs3PbQ0wF6X+B/jm2\ni0QRVC3E+qnoZaLOq97jJRgfUUqwfDbqd/OjdxjnDQ11MAxB3BSDCgwxLEFXDnIW\nJe5s4owpTK1ydyS12+VJmAmwUwKBgQC1uWmzOuh5Vpm1V/pMkAheBlVMhH+mD4Eh\n1/kydrcmFzEm7r5ZnMr8oWEAINmOZ1eRECaI+sWDHlt8t7oYw9ucAnMaYKdDzBrz\nQm6ECdMPAPapDnY9u0CkatuDoZoHi5U/Jk9I6jtfWkTmQpSU6B2N1VNlAuLqw7R9\nzy9jSFOdYwKBgGnrXZHY4YUDHI3Eppw51Zis+1hiFPi1dPSI6RKA3dHylEPYLHTl\nFCbNjgcZQC5ecQ+b3Dioy4YDQE/mufb+EHpvRJfWnmEHfclfvQHISkSn0okUq8sK\ns3z5WhTyiPu5KqPCTqmo04j35nwzWiGI2BiDv22urLgrne5xJ8yJQiqtAoGACo2w\nA8aiBZnv50YqtROQSNWZUo5HU3+HAk4mnLWkQUQLiLVIvK+MYkuE9Jrzx39c6IHF\nmyLlIY47xextlE6bjF3gDWIblKZf0kzDWkuvxClMKdk7KK6dPG8wPF7AMTv7+OTi\nqdtgg1McuTqYomUwgjInW7BlOTkQXFYR7HQg1v0CgYBYoGgKBy3oy+Q2fvDvOBYy\nU0OrzH2i9w5Pge0q/USyTOmNr2hisP3HkMpKS+Lw4Fn6SSNh9Au6CvMJhAdvlzk3\nIDTbjHHqIpMPSxBv/WL1O4VG1V7T2xms/fD6krlJ5+8sYydorvfaomxaV1oe2IY+\n6n10hwGE2EFvUvJzfuT7fA==\n-----END PRIVATE KEY-----";

/// The stand-in's events, by calendar id.
#[derive(Clone, Default)]
struct Fake {
    events: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    next: Arc<Mutex<u32>>,
}

fn signed_in(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer fake-token")
}

async fn google() -> (String, Fake) {
    let fake = Fake::default();
    fake.events.lock().unwrap().insert(
        "family@example.com".into(),
        vec![json!({
            "id": "seeded", "summary": "Bin night",
            "start": {"dateTime": "2099-01-05T18:00:00+08:00"},
            "end": {"dateTime": "2099-01-05T18:30:00+08:00"}
        })],
    );
    let app = axum::Router::new()
        .route(
            "/token",
            post(|body: String| async move {
                let note = body
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("assertion="))
                    .unwrap_or("");
                assert_eq!(note.split('.').count(), 3, "a signed note");
                assert!(body.contains("jwt-bearer"));
                Json(json!({"access_token": "fake-token", "expires_in": 3600}))
            }),
        )
        .route(
            "/cal/users/me/calendarList",
            post(|h: HeaderMap, Json(v): Json<Value>| async move {
                assert!(signed_in(&h));
                let role = match v["id"].as_str() {
                    Some("family@example.com") => "writer",
                    Some("school@example.com") => "reader",
                    _ => {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"message": "Not Found"}})),
                        )
                            .into_response();
                    }
                };
                let name = if role == "writer" { "Family" } else { "School" };
                Json(json!({"id": v["id"], "summary": name, "accessRole": role})).into_response()
            }),
        )
        .route(
            "/cal/calendars/{cal}/events",
            get(
                |h: HeaderMap, State(f): State<Fake>, Path(cal): Path<String>| async move {
                    assert!(signed_in(&h));
                    let items = f.events.lock().unwrap().get(&cal).cloned().unwrap_or_default();
                    Json(json!({ "items": items }))
                },
            )
            .post(
                |State(f): State<Fake>, Path(cal): Path<String>, Json(mut v): Json<Value>| async move {
                    let mut n = f.next.lock().unwrap();
                    *n += 1;
                    v["id"] = json!(format!("new{n}"));
                    f.events.lock().unwrap().entry(cal).or_default().push(v.clone());
                    Json(v)
                },
            ),
        )
        .route(
            "/cal/calendars/{cal}/events/{id}",
            axum::routing::patch(
                |State(f): State<Fake>,
                 Path((cal, id)): Path<(String, String)>,
                 Json(v): Json<Value>| async move {
                    let mut all = f.events.lock().unwrap();
                    let e = all
                        .get_mut(&cal)
                        .and_then(|l| l.iter_mut().find(|e| e["id"] == id.as_str()))
                        .unwrap();
                    for (k, x) in v.as_object().unwrap() {
                        e[k] = x.clone();
                    }
                    Json(e.clone())
                },
            )
            .delete(
                |State(f): State<Fake>, Path((cal, id)): Path<(String, String)>| async move {
                    if let Some(l) = f.events.lock().unwrap().get_mut(&cal) {
                        l.retain(|e| e["id"] != id.as_str());
                    }
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, fake)
}

struct Server {
    base: String,
    client: reqwest::Client,
    calendar: Arc<Calendars>,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(TOKEN);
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

async fn server(google_base: &str) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::open(
        dir.path(),
        vec![],
        argus_server::weather::Client::new("http://127.0.0.1:9/f", "http://127.0.0.1:9/s"),
    )
    .unwrap();
    let calendar =
        Arc::new(Calendars::open(dir.path(), Google::new(&format!("{google_base}/cal"))).unwrap());
    let assistants = Arc::new(Assistants::open(dir.path()).unwrap());
    let state = AppState {
        live: Arc::new(Live::default()),
        token: Some(Arc::from(TOKEN)),
        web_root: None,
        recordings: None,
        devices: None,
        public_url: None,
        plan: None,
        agent: None,
        alerts: None,
        snapshots: None,
        zigbee: None,
        sensors: None,
        garage: None,
        home: Some(Arc::new(home)),
        calendar: Some(calendar.clone()),
        lists: None,
        reminders: None,
        voice: None,
        doorbell: None,
        greeter: None,
        wake: None,
        faces: None,
        voices: None,
        zones: None,
        assistants: Some(assistants),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(http::serve(listener, state));
    Server {
        base,
        client: reqwest::Client::new(),
        calendar,
        _dir: dir,
    }
}

#[tokio::test]
async fn family_calendar_round_trip() {
    use reqwest::Method;
    let (g, fake) = google().await;
    let s = server(&g).await;

    let (code, st) = s.call(Method::GET, "/api/calendar", None).await;
    assert_eq!(code, 200);
    assert_eq!(st["connected"], false);

    // A key that isn't one.
    let (code, _) = s
        .call(
            Method::PUT,
            "/api/calendar/key",
            Some(json!({"type": "authorized_user"})),
        )
        .await;
    assert_eq!(code, 400);

    let key = json!({
        "type": "service_account",
        "project_id": "argus-test",
        "client_email": "argus@argus-test.iam.gserviceaccount.com",
        "private_key": TEST_KEY,
        "token_uri": format!("{g}/token"),
    });
    let (code, st) = s.call(Method::PUT, "/api/calendar/key", Some(key)).await;
    assert_eq!(code, 200, "{st}");
    assert_eq!(st["connected"], true);
    assert_eq!(st["email"], "argus@argus-test.iam.gserviceaccount.com");

    // Not shared with the robot yet.
    let (code, msg) = s
        .call(
            Method::POST,
            "/api/calendar/calendars",
            Some(json!({"id": "nobody@example.com"})),
        )
        .await;
    assert_eq!(code, 400);
    assert!(msg.as_str().unwrap().contains("argus@argus-test"), "{msg}");

    let (code, c) = s
        .call(
            Method::POST,
            "/api/calendar/calendars",
            Some(json!({"id": "family@example.com"})),
        )
        .await;
    assert_eq!(code, 201, "{c}");
    assert_eq!(c["calendar"]["name"], "Family");
    assert_eq!(c["calendar"]["can_write"], true);
    let (_, c) = s
        .call(
            Method::POST,
            "/api/calendar/calendars",
            Some(json!({"id": "school@example.com"})),
        )
        .await;
    assert_eq!(c["calendar"]["can_write"], false);

    // Whose it is.
    let (_, p) = s
        .call(
            Method::POST,
            "/api/home/people",
            Some(json!({"name": "Mum"})),
        )
        .await;
    let mum = p["person"]["id"].as_str().unwrap().to_owned();
    let (code, _) = s
        .call(
            Method::PUT,
            "/api/calendar/calendars/nobody@example.com",
            Some(json!({"person": mum})),
        )
        .await;
    assert_eq!(code, 404);
    let (code, c) = s
        .call(
            Method::PUT,
            "/api/calendar/calendars/family@example.com",
            Some(json!({"person": mum})),
        )
        .await;
    assert_eq!(code, 200);
    assert_eq!(c["calendar"]["person"], mum.as_str());

    s.calendar.sync().await.unwrap();
    let window = "/api/calendar/events?from=4070908800000&to=4102444800000";
    let (_, ev) = s.call(Method::GET, window, None).await;
    let events = ev["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{ev}");
    assert_eq!(events[0]["title"], "Bin night");
    assert_eq!(events[0]["person"], mum.as_str());

    // Add one from the fridge, then change and remove it.
    let start = 4_071_000_000_000_i64;
    let (code, e) = s
        .call(
            Method::POST,
            "/api/calendar/events",
            Some(json!({"calendar": "family@example.com", "title": "Swimming", "start_ms": start})),
        )
        .await;
    assert_eq!(code, 201, "{e}");
    assert_eq!(e["event"]["end_ms"], start + 3_600_000);
    let id = e["event"]["id"].as_str().unwrap().to_owned();
    let (_, ev) = s.call(Method::GET, window, None).await;
    assert_eq!(ev["events"].as_array().unwrap().len(), 2);

    let (code, _) = s
        .call(
            Method::POST,
            "/api/calendar/events",
            Some(json!({"calendar": "school@example.com", "title": "x", "start_ms": start})),
        )
        .await;
    assert_eq!(code, 400, "read-only calendar");

    let path = format!("/api/calendar/events/family@example.com/{id}");
    let (code, e) = s
        .call(
            Method::PUT,
            &path,
            Some(json!({"title": "Swimming lesson"})),
        )
        .await;
    assert_eq!(code, 200, "{e}");
    assert_eq!(e["event"]["title"], "Swimming lesson");
    let (code, _) = s.call(Method::DELETE, &path, None).await;
    assert_eq!(code, 204);
    let (_, ev) = s.call(Method::GET, window, None).await;
    assert_eq!(ev["events"].as_array().unwrap().len(), 1);
    assert_eq!(fake.events.lock().unwrap()["family@example.com"].len(), 1);

    // Mum leaves: her calendar becomes the family's.
    let (code, _) = s
        .call(Method::DELETE, &format!("/api/home/people/{mum}"), None)
        .await;
    assert_eq!(code, 204);
    let (_, st) = s.call(Method::GET, "/api/calendar", None).await;
    assert_eq!(st["calendars"][0]["person"], Value::Null);

    // Forgetting the key forgets the calendars.
    let (code, _) = s.call(Method::DELETE, "/api/calendar/key", None).await;
    assert_eq!(code, 204);
    let (_, st) = s.call(Method::GET, "/api/calendar", None).await;
    assert_eq!(st["connected"], false);
    assert_eq!(st["calendars"].as_array().unwrap().len(), 0);
}

/// Another agent runs the calendar over MCP.
#[tokio::test]
async fn an_assistant_keeps_the_calendar() {
    use reqwest::Method;
    let (g, fake) = google().await;
    let s = server(&g).await;
    let key = json!({
        "type": "service_account",
        "client_email": "argus@argus-test.iam.gserviceaccount.com",
        "private_key": TEST_KEY,
        "token_uri": format!("{g}/token"),
    });
    s.call(Method::PUT, "/api/calendar/key", Some(key)).await;
    for id in ["family@example.com", "school@example.com"] {
        let (code, _) = s
            .call(
                Method::POST,
                "/api/calendar/calendars",
                Some(json!({ "id": id })),
            )
            .await;
        assert_eq!(code, 201);
    }
    s.calendar.sync().await.unwrap();
    let (_, bob) = s
        .call(
            Method::POST,
            "/api/assistants",
            Some(json!({"name": "Bob"})),
        )
        .await;
    let bob = bob["key"].as_str().unwrap().to_owned();
    let tool = async |name: &str, args: Value| -> (bool, Value) {
        let r: Value = s
            .client
            .post(format!("{}/api/mcp", s.base))
            .bearer_auth(&bob)
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": args}
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let t = r["result"]["content"][0]["text"].as_str().unwrap();
        (
            r["result"]["isError"] == false,
            serde_json::from_str(t).unwrap_or(json!(t)),
        )
    };
    let google_has = |id: &str| {
        fake.events.lock().unwrap()["family@example.com"]
            .iter()
            .find(|e| e["id"] == id)
            .cloned()
    };

    // The house's zone is UTC here.
    let (ok, v) = tool("get_agenda", json!({"date": "2099-01-05"})).await;
    assert!(ok, "{v}");
    let bins = &v["events"][0];
    assert_eq!(bins["title"], "Bin night");
    assert_eq!(bins["start"], "2099-01-05T10:00");
    assert_eq!(bins["whose"], "family");
    assert!(!v.to_string().contains("example.com"), "no addresses: {v}");
    assert!(v["note"].is_string(), "far beyond what Argus keeps");

    // A new start keeps the length.
    let id = bins["id"].clone();
    let (ok, v) = tool(
        "change_event",
        json!({"event": id, "start": "2099-01-06T09:00"}),
    )
    .await;
    assert!(ok, "{v}");
    assert_eq!(v["now"]["end"], "2099-01-06T09:30");
    assert_eq!(v["was"]["start"], "2099-01-05T10:00");
    let (ok, _) = tool("change_event", json!({"event": id, "start": "2099-01-06"})).await;
    assert!(!ok, "timed to all-day");
    let (ok, _) = tool("change_event", json!({"event": id})).await;
    assert!(!ok, "nothing to change");

    // All day, over several days, signed in Google.
    let (ok, v) = tool(
        "add_event",
        json!({"title": "Camping", "start": "2099-01-09", "last_day": "2099-01-11", "notes": "Bring rope"}),
    )
    .await;
    assert!(ok, "{v}");
    assert_eq!(v["added"]["end"], "2099-01-11");
    let e = google_has("new1").unwrap();
    assert_eq!(e["end"]["date"], "2099-01-12");
    assert_eq!(
        e["description"],
        "Bring rope\n\nAdded by Bob through Argus."
    );
    // Found from its middle and last days, not the day after.
    for (day, n) in [("2099-01-10", 1), ("2099-01-11", 1), ("2099-01-12", 0)] {
        let (_, v) = tool("get_agenda", json!({ "date": day })).await;
        assert_eq!(v["events"].as_array().unwrap().len(), n, "{day}");
    }
    let id = v["added"]["id"].clone();
    let (ok, v) = tool("change_event", json!({"event": id, "start": "2099-01-16"})).await;
    assert!(ok, "{v}");
    assert_eq!(v["now"]["end"], "2099-01-18");

    let (ok, _) = tool("remove_event", json!({ "event": id })).await;
    assert!(ok);
    assert!(google_has("new1").is_none());
    let (ok, _) = tool("remove_event", json!({"event": "made:up"})).await;
    assert!(!ok);
    let (_, v) = s.call(Method::GET, "/api/assistants", None).await;
    let log = v["assistants"][0]["log"].as_array().unwrap();
    assert_eq!(log.len(), 4);
    assert_eq!(log[0]["text"], "Removed \"Camping\", Fri 16 Jan, all day");
}
