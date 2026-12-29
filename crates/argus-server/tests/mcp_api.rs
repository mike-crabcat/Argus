//! Argus as an MCP server: who gets in, what each assistant may use, and
//! the lists, reminders, activity and camera tools. (The calendar's are in
//! calendar_api.rs, next to the stand-in for Google.)

use std::sync::{Arc, Mutex};

use argus_server::assistants::Assistants;
use argus_server::devices::Devices;
use argus_server::home::Home;
use argus_server::http::{self, AppState, Recordings};
use argus_server::lists::Lists;
use argus_server::live::{Live, LiveStream};
use argus_server::recorder::StreamEvent;
use argus_server::reminders::Reminders;
use argus_server::stills::StillStore;
use argus_store::Index;
use base64::Engine;
use reqwest::Method;
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

struct Server {
    base: String,
    client: reqwest::Client,
    phone: String,
    index: Arc<Mutex<Index>>,
    dir: tempfile::TempDir,
}

async fn server() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut live = Live::default();
    let door = live.add(LiveStream::new("front_door", "sub", 64));
    live.add(LiveStream::new("driveway", "sub", 64));
    let (cfg, frames) = argus_detect::testing::encode(2, 2);
    door.publish(StreamEvent::Config(cfg));
    for mut f in frames {
        f.wall_us = argus_server::now_ms() * 1000;
        door.publish(StreamEvent::Frame(f));
    }
    let devices = Arc::new(Devices::open(root).unwrap());
    let (_, phone) = devices.create("phone", 0).unwrap();
    let index = Arc::new(Mutex::new(Index::open(&root.join("index.sqlite")).unwrap()));
    let state = AppState {
        live: Arc::new(live),
        token: Some(Arc::from(TOKEN)),
        web_root: None,
        recordings: Some(Recordings {
            index: index.clone(),
            root: Arc::new(root.to_owned()),
            remote: None,
            local_budget: None,
            keep: None,
        }),
        devices: Some(devices),
        public_url: Some(Arc::from("https://argus.example")),
        plan: None,
        agent: None,
        alerts: None,
        snapshots: None,
        zigbee: None,
        sensors: None,
        garage: None,
        home: Some(Arc::new(
            Home::open(
                root,
                vec![],
                argus_server::weather::Client::new("http://127.0.0.1:9/f", "http://127.0.0.1:9/s"),
            )
            .unwrap(),
        )),
        calendar: None,
        lists: Some(Arc::new(Lists::open(root, 1).unwrap())),
        reminders: Some(Arc::new(
            Reminders::open(root, "Australia/Perth".parse().unwrap()).unwrap(),
        )),
        voice: None,
        doorbell: None,
        greeter: None,
        wake: None,
        faces: None,
        voices: None,
        zones: None,
        assistants: Some(Arc::new(Assistants::open(root).unwrap())),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(http::serve(listener, state));
    Server {
        base,
        client: reqwest::Client::new(),
        phone,
        index,
        dir,
    }
}

impl Server {
    async fn api(&self, m: Method, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self
            .client
            .request(m, format!("{}{path}", self.base))
            .bearer_auth(token);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let r = r.send().await.unwrap();
        let code = r.status().as_u16();
        let t = r.text().await.unwrap();
        (code, serde_json::from_str(&t).unwrap_or(Value::String(t)))
    }

    /// Adds Bob: (id, key).
    async fn bob(&self) -> (String, String) {
        let (code, v) = self
            .api(
                Method::POST,
                "/api/assistants",
                TOKEN,
                Some(json!({"name": "Bob"})),
            )
            .await;
        assert_eq!(code, 201, "{v}");
        let s = |v: &Value| v.as_str().unwrap().to_owned();
        (s(&v["assistant"]["id"]), s(&v["key"]))
    }

    async fn rpc(&self, key: &str, method: &str, params: Value) -> Value {
        let m = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        let (code, v) = self.api(Method::POST, "/api/mcp", key, Some(m)).await;
        assert_eq!(code, 200, "{v}");
        assert_eq!(v["id"], 7);
        v
    }

    /// Calls a tool: (went wrong, its text, its content blocks).
    async fn raw(&self, key: &str, tool: &str, args: Value) -> (bool, String, Vec<Value>) {
        let v = self
            .rpc(key, "tools/call", json!({"name": tool, "arguments": args}))
            .await;
        let r = &v["result"];
        (
            r["isError"].as_bool().unwrap(),
            r["content"][0]["text"].as_str().unwrap().to_owned(),
            r["content"].as_array().unwrap().clone(),
        )
    }

    async fn tool(&self, key: &str, tool: &str, args: Value) -> Value {
        let (bad, text, _) = self.raw(key, tool, args).await;
        assert!(!bad, "{tool}: {text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn log(&self) -> Vec<String> {
        let (_, v) = self.api(Method::GET, "/api/assistants", TOKEN, None).await;
        v["assistants"][0]["log"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["text"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[tokio::test]
async fn keys_open_mcp_and_nothing_else() {
    let s = server().await;
    let new = Some(json!({"name": "Bob"}));
    let (code, _) = s.api(Method::POST, "/api/assistants", &s.phone, new).await;
    assert_eq!(code, 403, "phones can't add assistants");
    let (id, key) = s.bob().await;

    // Bob's key is no good for the app's own API: not the garage, not
    // settings, not even looking.
    for (m, path) in [
        (Method::GET, "/api/info"),
        (Method::GET, "/api/cameras"),
        (Method::GET, "/api/lists"),
        (Method::GET, "/api/assistants"),
        (Method::POST, "/api/garage/open"),
        (Method::POST, "/api/voice/tool"),
        (Method::GET, "/api/media/index.sqlite"),
    ] {
        assert_eq!(s.api(m, path, &key, None).await.0, 401, "{path}");
        assert_eq!(
            s.api(Method::GET, &format!("{path}?token={key}"), "", None)
                .await
                .0,
            401,
            "{path}"
        );
    }
    // And nobody else's key is any good for MCP.
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    for other in [TOKEN, s.phone.as_str(), "", "nope"] {
        let (code, _) = s
            .api(Method::POST, "/api/mcp", other, Some(ping.clone()))
            .await;
        assert_eq!(code, 401);
    }
    assert_eq!(s.api(Method::GET, "/api/mcp", &key, None).await.0, 405);
    // A web page elsewhere can't use it, even with the key.
    let r = s
        .client
        .post(format!("{}/api/mcp", s.base))
        .bearer_auth(&key)
        .header("origin", "https://evil.example")
        .json(&ping)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // Removed: the key stops at once.
    assert_eq!(s.rpc(&key, "ping", json!({})).await["result"], json!({}));
    let path = format!("/api/assistants/{id}");
    assert_eq!(s.api(Method::DELETE, &path, TOKEN, None).await.0, 204);
    let (code, _) = s.api(Method::POST, "/api/mcp", &key, Some(ping)).await;
    assert_eq!(code, 401);
}

#[tokio::test]
async fn speaks_the_protocol() {
    let s = server().await;
    let (_, key) = s.bob().await;
    let v = s
        .rpc(&key, "initialize", json!({"protocolVersion": "2025-06-18"}))
        .await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(v["result"]["serverInfo"]["name"], "argus");
    let v = s
        .rpc(&key, "initialize", json!({"protocolVersion": "2031-01-01"}))
        .await;
    assert_eq!(v["result"]["protocolVersion"], "2025-11-25");
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let (code, _) = s.api(Method::POST, "/api/mcp", &key, Some(note)).await;
    assert_eq!(code, 202);
    assert_eq!(
        s.rpc(&key, "resources/list", json!({})).await["error"]["code"],
        -32601
    );
    assert_eq!(
        s.rpc(&key, "tools/call", json!({"name": "open_garage"}))
            .await["error"]["code"],
        -32602
    );
    let (code, v) = s
        .api(Method::POST, "/api/mcp", &key, Some(json!([1])))
        .await;
    assert_eq!((code, &v["error"]["code"]), (400, &json!(-32600)));
}

#[tokio::test]
async fn only_what_was_allowed() {
    let s = server().await;
    let (id, key) = s.bob().await;
    let names = |v: Value| -> Vec<String> {
        v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let all = names(s.rpc(&key, "tools/list", json!({})).await);
    assert!(all.contains(&"look_at_camera".into()) && all.contains(&"add_event".into()));
    assert!(!all.iter().any(|n| n.contains("garage")), "{all:?}");

    let path = format!("/api/assistants/{id}");
    let can = json!({"can": {"lists": true, "calendar_change": true}});
    let (code, v) = s.api(Method::PUT, &path, TOKEN, Some(can)).await;
    assert_eq!(code, 200);
    assert_eq!(v["assistant"]["can"]["calendar_change"], false);
    assert_eq!(
        names(s.rpc(&key, "tools/list", json!({})).await),
        ["about_home", "get_lists", "get_reminders"]
    );
    // A client that remembers the old list is still refused, tool by tool.
    for t in all {
        let (bad, text, content) = s.raw(&key, &t, json!({})).await;
        if !["about_home", "get_lists", "get_reminders"].contains(&t.as_str()) {
            assert!(bad && text.contains("isn't allowed"), "{t}: {text}");
            assert_eq!(content.len(), 1);
        }
    }
    let home = s.tool(&key, "about_home", json!({})).await;
    assert!(home["cameras"].is_null(), "{home}");
}

#[tokio::test]
async fn lists_and_reminders_signed_by_bob() {
    let s = server().await;
    let (id, key) = s.bob().await;
    let person = json!({"name": "Sam"});
    s.api(Method::POST, "/api/home/people", TOKEN, Some(person))
        .await;
    s.tool(&key, "add_to_list", json!({"items": ["milk", "eggs"]}))
        .await;
    s.tool(&key, "tick_off", json!({"items": ["Milk"]})).await;
    let v = s.tool(&key, "get_lists", json!({})).await;
    assert_eq!(v["lists"], json!([{"list": "Shopping", "items": ["eggs"]}]));
    // The app shows whose they are.
    let (_, v) = s.api(Method::GET, "/api/lists", &s.phone, None).await;
    assert_eq!(v["lists"][0]["items"][0]["by"], id.as_str());
    assert_eq!(v["assistants"], json!([{"id": id, "name": "Bob"}]));

    let v = s
        .tool(
            &key,
            "add_reminder",
            json!({"text": "Bins out", "when": "2099-01-05T18:00", "person": "sam", "repeat": "weekly"}),
        )
        .await;
    assert_eq!(v["set"]["for"], "Sam");
    let r = v["set"]["id"].as_str().unwrap().to_owned();
    let v = s
        .tool(
            &key,
            "change_reminder",
            json!({"reminder": r, "when": "2099-01-05T19:30", "person": "family"}),
        )
        .await;
    assert_eq!(v["reminder"]["time"], "2099-01-05T19:30");
    assert_eq!(v["reminder"]["for"], "everyone");
    // "Me" is nobody in the family.
    let (bad, text, _) = s
        .raw(
            &key,
            "add_reminder",
            json!({"text": "x", "when": "2099-01-05T18:00", "person": "me"}),
        )
        .await;
    assert!(bad, "{text}");
    s.tool(&key, "remove_reminder", json!({"reminder": r}))
        .await;
    let v = s.tool(&key, "get_reminders", json!({})).await;
    assert_eq!(v["reminders"], json!([]));

    assert_eq!(
        s.log().await,
        [
            "Removed the reminder \"Bins out\"",
            "Changed the reminder \"Bins out\"",
            "Set a reminder: \"Bins out\", Mon 5 Jan 6:00 PM, for Sam",
            "Ticked milk off Shopping",
            "Added milk, eggs to Shopping",
        ]
    );
}

#[tokio::test]
async fn looks_at_cameras_and_back_over_the_day() {
    let s = server().await;
    let (_, key) = s.bob().await;
    let (_, _, content) = s
        .raw(&key, "look_at_camera", json!({"camera": "Front door"}))
        .await;
    let about: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(about["camera"], "front_door");
    assert!(about["warning"].is_null(), "{about}");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(content[1]["data"].as_str().unwrap())
        .unwrap();
    image::load_from_memory(&jpeg).unwrap();
    // One that has sent nothing, and one that isn't there.
    for (camera, says) in [("driveway", "offline"), ("pool", "front_door")] {
        let (bad, text, _) = s
            .raw(&key, "look_at_camera", json!({"camera": camera}))
            .await;
        assert!(bad && text.contains(says), "{text}");
    }

    // Two events close together are one visit; an old one is out of the
    // window.
    let now = argus_server::now_ms();
    let (parcel, second) = {
        let i = s.index.lock().unwrap();
        let add = |c: &str, ago_s: i64, label: &str| {
            let t = now - ago_s * 1000;
            i.add_event(c, t, t + 10_000, "reolink", label).unwrap()
        };
        add("driveway", 3 * 86_400, "vehicle");
        let a = add("front_door", 600, "person");
        let b = add("front_door", 560, "person");
        i.set_summary(
            a,
            &[],
            &argus_store::summaries::Summary {
                summary: "A courier leaves a parcel.".into(),
                objects: vec!["parcel".into()],
                notable: true,
                confidence: 0.9,
                model: "mock".into(),
            },
            now,
        )
        .unwrap();
        (a, b)
    };
    let stills = StillStore::new(s.dir.path());
    stills.save(second, 0, &jpeg).unwrap();
    std::fs::write(
        stills.root().join(second.to_string()).join("who.json"),
        json!({"person": "p", "level": "probably", "score": 0.5, "frames": 1, "name": "Mia"})
            .to_string(),
    )
    .unwrap();
    let v = s.tool(&key, "get_activity", json!({})).await;
    let e = v["events"].as_array().unwrap();
    assert_eq!(e.len(), 1, "{v}");
    assert_eq!(e[0]["summary"], "A courier leaves a parcel.");
    assert_eq!(e[0]["who"], json!(["probably Mia"]));
    assert_eq!(e[0]["event"], second, "the one with the picture");
    assert_eq!(e[0]["notable"], true);
    let none = s.tool(&key, "get_activity", json!({"person": "Sam"})).await;
    assert_eq!(none["events"], json!([]));
    let all = s
        .tool(&key, "get_activity", json!({"from": "2020-01-01"}))
        .await;
    assert_eq!(all["events"].as_array().unwrap().len(), 2);
    let one = s
        .tool(
            &key,
            "get_activity",
            json!({"from": "2020-01-01", "limit": 1}),
        )
        .await;
    assert!(one["more"].is_string());

    let (_, _, content) = s
        .raw(&key, "get_activity_picture", json!({"event": second}))
        .await;
    assert_eq!(content[1]["type"], "image");
    let (bad, _, _) = s
        .raw(&key, "get_activity_picture", json!({"event": parcel}))
        .await;
    assert!(bad, "no picture kept from that one");
    let log = s.log().await;
    assert_eq!(log[1], "Looked at front_door");
    assert!(log[0].starts_with("Looked at a picture from front_door"));
}
