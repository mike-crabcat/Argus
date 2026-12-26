//! Plan import and "ask" with a scripted model: the fixture house drawn
//! from its picture after corrected mistakes, redrawing it from answers, a
//! change in words, the token rules, the spending cap, and no model
//! configured.

use std::sync::Arc;

use argus_agent::Role as MsgRole;
use argus_agent::mock::MockProvider;
use argus_agent::runner::Agent;
use argus_agent::store::RunStore;
use argus_plan::Versioned;
use argus_server::agent::AgentHandle;
use argus_server::devices::Devices;
use argus_server::http::{self, AppState};
use argus_server::live::Live;
use argus_server::plan::PlanStore;
use argus_server::plan_import::demo;
use serde_json::{Value, json};

const TOKEN: &str = "main-secret";

struct Server {
    base: String,
    phone: String,
    mock: Option<Arc<MockProvider>>,
    _dir: tempfile::TempDir,
}

async fn server(cap: Option<f64>, script: Value) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(Devices::open(dir.path()).unwrap());
    let (_, phone) = devices.create("phone", 0).unwrap();
    let plan = Arc::new(PlanStore::open(dir.path()).unwrap());
    let mock = cap.map(|_| Arc::new(MockProvider::from_json(&script.to_string()).unwrap()));
    let agent = mock.clone().map(|m| {
        let cfg = serde_json::from_value(json!({
            "provider": "mock", "model": "mock", "monthly_cap_usd": cap.unwrap(),
            "price_input_per_mtok": 1000.0, "price_output_per_mtok": 1000.0,
        }))
        .unwrap();
        Arc::new(AgentHandle {
            agent: Ok(Agent {
                provider: m,
                store: Arc::new(RunStore::in_memory().unwrap()),
                cfg,
            }),
            provider: "mock".into(),
            model: "mock".into(),
            tz: chrono_tz::Australia::Perth,
            openrouter: Default::default(),
            plan_model: Default::default(),
        })
    });
    let state = AppState {
        live: Arc::new(Live::default()),
        token: Some(Arc::from(TOKEN)),
        web_root: None,
        recordings: None,
        devices: Some(devices),
        public_url: None,
        plan: Some(plan),
        agent,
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
    Server {
        base,
        phone,
        mock,
        _dir: dir,
    }
}

impl Server {
    async fn post(&self, path: &str, token: &str, body: Value) -> (u16, Value) {
        let r = reqwest::Client::new()
            .post(format!("{}{path}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn upload(&self) -> String {
        let r = reqwest::Client::new()
            .post(format!("{}/api/plan/assets", self.base))
            .bearer_auth(TOKEN)
            .body(demo::picture())
            .send()
            .await
            .unwrap();
        r.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    /// Imports and waits for the drawing, or the refusal.
    async fn import(&self, token: &str, body: Value) -> (u16, Value) {
        let (code, v) = self.post("/api/plan/import", token, body).await;
        if code != 202 {
            return (code, v);
        }
        let mut seen = String::new();
        loop {
            let r = reqwest::Client::new()
                .get(format!("{}/api/plan/import/{}", self.base, v["job"]))
                .query(&[("seen", &seen)])
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            let code = r.status().as_u16();
            let v: Value = r.json().await.unwrap();
            match v["doing"].as_str() {
                Some(d) => seen = d.to_owned(),
                None => return (code, v),
            }
        }
    }
    async fn plan(&self) -> Versioned {
        reqwest::Client::new()
            .get(format!("{}/api/plan", self.base))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn import_corrects_its_mistakes() {
    let s = server(Some(1000.0), demo::import_script()).await;
    let asset = s.upload().await;
    let level = s.plan().await.plan.levels[0].id.0;
    let (code, d) = s
        .import(TOKEN, json!({"asset": asset, "level": level}))
        .await;
    assert_eq!(code, 200, "{d}");
    assert_eq!(d["run"]["steps"], 5, "{d}");
    assert!(d["summary"].as_str().unwrap().contains("16 x 11 m"));
    // True of the fixture house.
    assert_eq!(
        d["warnings"],
        json!(["Bathroom has no door or gap leading into it."])
    );
    assert_eq!(d["questions"][0]["options"], json!(["Yes", "No"]));
    let cmds = d["commands"].as_array().unwrap();
    assert_eq!(cmds[0]["op"], "set_background");
    let mm = cmds[0]["background"]["mm_per_px"].as_f64().unwrap();
    assert!((mm - 20.0).abs() < 0.1, "{mm}");

    // What the model saw: the plan, the walls found, then its mistakes.
    let mock = s.mock.as_ref().unwrap();
    {
        let reqs = mock.requests.lock().unwrap();
        let said = |i: usize| {
            reqs[i]
                .messages
                .iter()
                .rfind(|m| m.role == MsgRole::Tool)
                .unwrap()
                .joined_text()
        };
        let pictures = |i: usize| {
            reqs[i]
                .messages
                .iter()
                .flat_map(|m| &m.parts)
                .filter(|p| matches!(p, argus_agent::Part::Image { .. }))
                .count()
        };
        assert_eq!(pictures(0), 1);
        assert!(said(1).contains("Solid walls found"), "{}", said(1));
        let report = said(2);
        assert!(report.contains("that no room covers"), "{report}");
        assert!(report.contains("has solid wall"), "{report}");
        let report = said(3);
        assert!(!report.contains("that no room covers"), "{report}");
        assert!(!report.contains("has solid wall"), "{report}");
        assert!(said(4).contains("Not handed over yet"));
        // The plan, the walls, two overlays and four close-ups.
        assert_eq!(pictures(4), 8);
    }

    // Nothing is saved until the editor accepts.
    assert_eq!(s.plan().await.version, 0);
    let (code, _) = s
        .post(
            "/api/plan/commands",
            TOKEN,
            json!({"version": 0, "commands": cmds}),
        )
        .await;
    assert_eq!(code, 200);
    let v = s.plan().await;
    assert!(argus_plan::validate::validate(&v.plan).is_empty());
    let house = argus_plan::fixture::demo_house();
    let (l, h) = (&v.plan.levels[0], &house.levels[0]);
    assert_eq!(l.openings.len(), h.openings.len());
    assert!(l.background.is_some());
    // Every room closed by its walls and the right size.
    assert_eq!(l.rooms.len(), h.rooms.len());
    let area = |l: &argus_plan::Level, name: &str| {
        let r = l.rooms.iter().find(|r| r.name == name).unwrap();
        assert!(r.polygon.is_none(), "{name}");
        argus_plan::rooms::area_m2(&argus_plan::rooms::room_polygon(l, r).unwrap())
    };
    for r in &h.rooms {
        let (is, was) = (area(l, &r.name), area(h, &r.name));
        assert!((is / was - 1.0).abs() < 0.02, "{}: {is} {was}", r.name);
    }

    // Drawing it again from the answers starts from the trace, and lands
    // on the same spot.
    *mock.requests.lock().unwrap() = Vec::new();
    let s2 = server(
        Some(1000.0),
        json!(demo::import_script().as_array().unwrap()[3..]),
    )
    .await;
    s2.upload().await;
    let (code, again) = s2
        .import(
            TOKEN,
            json!({
                "asset": asset, "level": level, "trace": d["trace"],
                "answers": [{"question": "Is there an upstairs?", "answer": "No"}],
            }),
        )
        .await;
    assert_eq!(code, 200, "{again}");
    assert_eq!(again["commands"], d["commands"]);
    let reqs = s2.mock.as_ref().unwrap().requests.lock().unwrap();
    let asked = reqs[0].messages[1].joined_text();
    assert!(asked.contains("already traced it"), "{asked}");
    assert!(asked.contains("- Is there an upstairs? No"), "{asked}");
}

#[tokio::test]
async fn ask_changes_the_plan() {
    let mut plan = argus_plan::Plan::default();
    let level = plan.levels[0].id;
    let s = server(Some(1000.0), demo::ask_script(level)).await;
    // The fixture house, with its own ids, on the server's level.
    let mut house = argus_plan::fixture::demo_house();
    house.levels[0].id = level;
    plan.levels = house.levels;
    plan.next_id = house.next_id;
    let r = reqwest::Client::new()
        .put(format!("{}/api/plan", s.base))
        .bearer_auth(TOKEN)
        .json(&Versioned { version: 0, plan })
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let asset = s.upload().await;
    let set = json!({"op": "set_background", "level": level, "background": {
        "asset": asset, "mm_per_px": 20.0, "offset": {"x": -1000.0, "y": 12000.0},
        "rotation": 0.0, "opacity": 0.5,
    }});
    let (code, _) = s
        .post(
            "/api/plan/commands",
            TOKEN,
            json!({"version": 1, "commands": [set]}),
        )
        .await;
    assert_eq!(code, 200);

    let (code, d) = s
        .post(
            "/api/plan/ask",
            TOKEN,
            json!({"text": "the garage is 6.2 m deep", "level": level}),
        )
        .await;
    assert_eq!(code, 200, "{d}");
    assert_eq!(d["run"]["steps"], 2, "one refusal, then accepted");
    assert!(
        d["commands"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["op"] == "move_node")
    );
    let reqs = s.mock.as_ref().unwrap().requests.lock().unwrap().clone();
    let params = &reqs[0].tools[0].parameters;
    assert!(
        params["$defs"].is_object()
            && params["properties"]["commands"]["items"]["oneOf"].is_array()
    );
    let refused = reqs[1].messages.last().unwrap().joined_text();
    assert!(refused.contains("(delete_entity) was refused"), "{refused}");
    let asked = reqs[0].messages[1].joined_text();
    assert!(asked.contains("the garage is 6.2 m deep") && asked.contains("\"walls\""));
    // It saw the background too, and where its pixels are on the plan.
    assert!(
        asked.contains("background image is attached") && asked.contains("covers 18.0 m by 13.0 m"),
        "{asked}"
    );
    assert!(!asked.contains("looks wrong"));
    assert!(
        reqs[0].messages[1]
            .parts
            .iter()
            .any(|p| matches!(p, argus_agent::Part::Image { .. }))
    );
    let (code, _) = s
        .post(
            "/api/plan/commands",
            TOKEN,
            json!({"version": 2, "commands": d["commands"]}),
        )
        .await;
    assert_eq!(code, 200);
    let v = s.plan().await;
    let l = &v.plan.levels[0];
    let garage = l.rooms.iter().find(|r| r.name == "Garage").unwrap();
    let area = argus_plan::rooms::area_m2(&argus_plan::rooms::room_polygon(l, garage).unwrap());
    assert!((area - 37.2).abs() < 1e-6, "{area}");
}

#[tokio::test]
async fn only_the_main_token_and_only_with_a_model() {
    let s = server(Some(1000.0), demo::import_script()).await;
    let asset = s.upload().await;
    let body = json!({"asset": asset, "level": 1});
    let (code, _) = s.import(&s.phone, body.clone()).await;
    assert_eq!(code, 403);
    let (code, _) = s
        .post("/api/plan/ask", &s.phone, json!({"text": "x", "level": 1}))
        .await;
    assert_eq!(code, 403);
    assert_eq!(s.mock.as_ref().unwrap().calls(), 0);
    // Someone else's drawing can't be followed, nor one that isn't there.
    let get = |token: String| {
        reqwest::Client::new()
            .get(format!("{}/api/plan/import/77", s.base))
            .bearer_auth(token)
            .send()
    };
    assert_eq!(get(s.phone.clone()).await.unwrap().status(), 403);
    assert_eq!(get(TOKEN.into()).await.unwrap().status(), 404);

    let none = server(None, json!([])).await;
    none.upload().await;
    let (code, v) = none.import(TOKEN, body).await;
    assert_eq!(code, 503);
    assert_eq!(v["setup"], true);
    assert!(v["error"].as_str().unwrap().contains("argus.toml"));
}

#[tokio::test]
async fn floor_plans_can_use_another_model() {
    let s = server(Some(1000.0), demo::import_script()).await;
    let set = async |token: &str, model: Value| {
        let r = reqwest::Client::new()
            .put(format!("{}/api/agent/plan-model", s.base))
            .bearer_auth(token)
            .json(&json!({ "model": model }))
            .send()
            .await
            .unwrap();
        r.status().as_u16()
    };
    assert_eq!(set(&s.phone, json!("a/big-1.0")).await, 403);
    assert_eq!(set(TOKEN, json!("not a model")).await, 400);
    assert_eq!(set(TOKEN, json!(" a/big-1.0 ")).await, 200);
    let asset = s.upload().await;
    let (code, _) = s.import(TOKEN, json!({"asset": asset, "level": 1})).await;
    assert_eq!(code, 200);
    let mock = s.mock.as_ref().unwrap();
    let models = || -> Vec<Option<String>> {
        let reqs = mock.requests.lock().unwrap();
        assert!(reqs.iter().all(|r| r.max_tokens.is_some()));
        reqs.iter().map(|r| r.model.clone()).collect()
    };
    assert_eq!(models(), vec![Some("a/big-1.0".to_owned()); 5]);
    // Back to the usual one.
    assert_eq!(set(TOKEN, Value::Null).await, 200);
    let (_, v) = s
        .post("/api/plan/ask", TOKEN, json!({"text": "x", "level": 1}))
        .await;
    assert!(v["error"].is_string(), "the script is over: {v}");
    assert_eq!(models().last(), Some(&None));
}

#[tokio::test]
async fn the_spending_cap_stops_an_import() {
    // The first answer costs $3.30 at test prices; the cap is $3.
    let s = server(Some(3.0), demo::import_script()).await;
    let asset = s.upload().await;
    let (code, v) = s.import(TOKEN, json!({"asset": asset, "level": 1})).await;
    assert_eq!(code, 402, "{v}");
    assert!(v["error"].as_str().unwrap().contains("cap"), "{v}");
    assert_eq!(s.mock.as_ref().unwrap().calls(), 1);
    assert_eq!(s.plan().await.version, 0);
}

/// Batches like the ones models write (consecutive wall ids, openings
/// referring to them) pass the check in one go.
#[test]
fn consecutive_wall_ids_pass_the_check() {
    use argus_plan::{Command, End, Id, OpeningKind, Plan, pt};
    let p = Plan::default();
    let lv = p.levels[0].id;
    let w = |id: u64, a: (f64, f64), b: (f64, f64)| Command::AddWall {
        level: lv,
        id: Some(Id(id)),
        a: End::At(pt(a.0, a.1)),
        b: End::At(pt(b.0, b.1)),
        thickness: 230.0,
    };
    let batch = vec![
        w(2, (0.0, 0.0), (4000.0, 0.0)),
        w(3, (4000.0, 0.0), (4000.0, 3000.0)),
        w(4, (4000.0, 3000.0), (0.0, 3000.0)),
        Command::AddOpening {
            level: lv,
            id: Some(Id(5)),
            wall: Id(4),
            kind: OpeningKind::Door,
            offset: 2000.0,
            width: 820.0,
            swing: None,
        },
    ];
    let done = argus_server::plan_agent::check_batch(&p, &batch).unwrap();
    assert_eq!(done.levels[0].walls.len(), 3);
}
