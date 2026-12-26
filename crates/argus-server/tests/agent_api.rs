//! /api/agent/status with no [agent], with a working one, and a broken one;
//! /api/agent/spend and the spend notices.

use std::sync::Arc;

use argus_agent::mock::MockProvider;
use argus_agent::runner::Agent;
use argus_agent::store::{CallRow, RunStore};
use argus_server::agent::AgentHandle;
use argus_server::devices::Devices;
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

async fn server(agent: Option<AgentHandle>) -> (String, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::open(dir.path()).unwrap());
    let (_, phone) = devices.create("phone", 0).unwrap();
    let state = AppState {
        live: Arc::new(Live::default()),
        token: Some(Arc::from(TOKEN)),
        web_root: None,
        recordings: None,
        devices: Some(devices),
        public_url: None,
        plan: None,
        agent: agent.map(Arc::new),
        alerts: None,
        snapshots: None,
        zigbee: None,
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
    (base, phone, dir)
}

async fn status(base: &str, token: &str) -> Value {
    reqwest::Client::new()
        .get(format!("{base}/api/agent/status"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn not_configured() {
    let (base, _, _d) = server(None).await;
    let v = status(&base, TOKEN).await;
    assert_eq!(v["configured"], false);
    assert!(v["message"].as_str().unwrap().contains("argus.toml"));
}

#[tokio::test]
async fn configured_shows_model_and_spend_to_the_admin_only() {
    let store = Arc::new(RunStore::in_memory().unwrap());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let id = store.start("plan-import", "mock", "x", now).unwrap();
    store.update(id, &json!([]), 1000, 100, 0.42).unwrap();
    store
        .record_call(&call(id, now, "plan-import", None, 0.42))
        .unwrap();
    let cfg = serde_json::from_value(
        json!({"provider": "mock", "model": "mock-1", "monthly_cap_usd": 5.0}),
    )
    .unwrap();
    let h = AgentHandle {
        agent: Ok(Agent {
            provider: Arc::new(MockProvider::new(vec![])),
            store,
            cfg,
        }),
        provider: "mock".into(),
        model: "mock-1".into(),
        tz: chrono_tz::Australia::Perth,
        openrouter: Default::default(),
        plan_model: Default::default(),
    };
    let (base, phone, _d) = server(Some(h)).await;
    let v = status(&base, TOKEN).await;
    assert_eq!(
        (v["configured"].as_bool(), v["model"].as_str()),
        (Some(true), Some("mock-1"))
    );
    assert_eq!(v["month_spend_usd"], 0.42);
    assert_eq!(v["monthly_cap_usd"], 5.0);
    assert_eq!(v["runs_this_month"], 1);
    assert_eq!(v["today_spend_usd"], 0.42);
    assert_eq!(v["daily_budget_usd"], 0.5);
    let p = status(&base, &phone).await;
    assert_eq!(p["configured"], true);
    assert!(p.get("month_spend_usd").is_none(), "{p}");
}

fn call(run_id: i64, at_ms: i64, feature: &str, camera: Option<&str>, cost: f64) -> CallRow {
    CallRow {
        run_id,
        at_ms,
        day: String::new(),
        feature: feature.into(),
        camera: camera.map(String::from),
        model: "mock".into(),
        input_tokens: 5000,
        cached_tokens: 0,
        output_tokens: 100,
        cost_usd: cost,
        cost_source: "reported".into(),
        generation_id: None,
    }
}

fn handle(store: Arc<RunStore>, cfg: Value) -> AgentHandle {
    AgentHandle {
        agent: Ok(Agent {
            provider: Arc::new(MockProvider::new(vec![])),
            store,
            cfg: serde_json::from_value(cfg).unwrap(),
        }),
        provider: "mock".into(),
        model: "mock-1".into(),
        tz: chrono_tz::Australia::Perth,
        openrouter: Default::default(),
        plan_model: Default::default(),
    }
}

#[tokio::test]
async fn spend_by_local_day_feature_and_camera_for_the_admin_only() {
    let tz = chrono_tz::Australia::Perth;
    let store = Arc::new(RunStore::in_memory_in(argus_server::agent::local_day(tz)).unwrap());
    let now = argus_server::spend::now_ms();
    store
        .record_call(&call(1, now, "event-summary", Some("front_door"), 0.002))
        .unwrap();
    store
        .record_call(&call(1, now, "event-summary", Some("back_yard"), 0.001))
        .unwrap();
    store
        .record_call(&call(2, now, "daily-brief", None, 0.01))
        .unwrap();
    // Two days ago.
    store
        .record_call(&call(3, now - 2 * 86_400_000, "plan-import", None, 0.4))
        .unwrap();
    let today = store.day_of(now);
    let h = handle(
        store,
        json!({"provider": "mock", "model": "mock-1", "monthly_cap_usd": 15.0}),
    );
    let (base, phone, _d) = server(Some(h)).await;
    let get = |token: String, q: &'static str| {
        let base = base.clone();
        async move {
            let r = reqwest::Client::new()
                .get(format!("{base}/api/agent/spend{q}"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };
    let (code, v) = get(TOKEN.into(), "?days=7").await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["timezone"], "Australia/Perth");
    assert_eq!(v["today"]["day"], today.as_str());
    assert!((v["today"]["cost_usd"].as_f64().unwrap() - 0.013).abs() < 1e-9);
    assert_eq!(v["today"]["calls"], 3);
    let days = v["days"].as_array().unwrap();
    assert_eq!(days.len(), 7);
    assert_eq!(days[6]["day"], today.as_str());
    assert_eq!(days[4]["cost_usd"], 0.4);
    assert_eq!(days[5]["calls"], 0);
    let sel = &v["selected"];
    assert_eq!(sel["by_feature"][0]["name"], "daily-brief");
    assert_eq!(sel["by_camera"][0]["name"], Value::Null);
    assert_eq!(sel["by_camera"][1]["name"], "front_door");
    assert_eq!(sel["top_calls"].as_array().unwrap().len(), 3);
    assert_eq!(v["daily_budget_usd"], 0.5);
    assert_eq!(v["estimated_share"], 0.0);
    // Another day's breakdown.
    let two_ago = days[4]["day"].as_str().unwrap().to_owned();
    let q: &'static str = Box::leak(format!("?days=7&day={two_ago}").into_boxed_str());
    let (_, v) = get(TOKEN.into(), q).await;
    assert_eq!(v["selected"]["by_feature"][0]["name"], "plan-import");
    // Phones can't see it.
    let (code, _) = get(phone, "").await;
    assert_eq!(code, 403);
}

#[tokio::test]
async fn spend_notices_are_sent_once_per_day_and_month() {
    let store = Arc::new(
        RunStore::in_memory_in(argus_server::agent::local_day(chrono_tz::Australia::Perth))
            .unwrap(),
    );
    let now = argus_server::spend::now_ms();
    let h = handle(
        store.clone(),
        json!({"provider": "mock", "model": "m", "monthly_cap_usd": 1.0,
                                          "daily_budget_usd": 0.5}),
    );
    let a = h.agent.as_ref().unwrap();
    store
        .record_call(&call(1, now, "event-summary", Some("garage"), 0.3))
        .unwrap();
    assert!(argus_server::spend::due_notices(a, now).is_empty());
    store
        .record_call(&call(2, now, "plan-import", None, 0.55))
        .unwrap();
    // Over the daily budget (0.85 > 0.5) and over 80% of the $1 cap.
    let n = argus_server::spend::due_notices(a, now);
    assert_eq!(n.len(), 2, "{n:?}");
    assert_eq!(n[0].title, "Model spend over budget");
    assert!(
        n[0].body.contains("$0.85 today") && n[0].body.contains("Plan import: $0.55"),
        "{}",
        n[0].body
    );
    assert_eq!(n[1].title, "Model spend nearing the cap");
    assert!(argus_server::spend::due_notices(a, now).is_empty());
    store
        .record_call(&call(3, now, "alert-check", Some("garage"), 0.2))
        .unwrap();
    let n = argus_server::spend::due_notices(a, now);
    assert_eq!(n.len(), 1);
    assert_eq!(n[0].title, "Model spending cap reached");
    // The brief's line counts yesterday only.
    store
        .record_call(&call(4, now - 86_400_000, "daily-brief", None, 0.21))
        .unwrap();
    assert_eq!(
        argus_server::spend::yesterday_line(a, now).as_deref(),
        Some("Model spend yesterday: $0.21 (1 call).")
    );
}

#[tokio::test]
async fn a_broken_setup_is_reported_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = serde_json::from_value(json!({
        "provider": "openai", "model": "m", "api_key_file": dir.path().join("missing").to_str().unwrap()
    }))
    .unwrap();
    let h = AgentHandle::new(&cfg, dir.path(), chrono_tz::Australia::Perth);
    let (base, _, _d) = server(Some(h)).await;
    let v = status(&base, TOKEN).await;
    assert_eq!(v["configured"], false);
    assert!(
        v["message"].as_str().unwrap().contains("api_key_file"),
        "{v}"
    );
}
