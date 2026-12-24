//! The floor plan: drawn from the shared model, viewable anywhere, and
//! editable on a wide screen with the main token. Every edit is a
//! [`Command`] applied locally (with undo) and saved to the server in
//! batches through `/api/plan/commands`.

mod calib;
mod paths;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use argus_plan::outline::{camera_cone, opening_frame};
use argus_plan::snap::{SensorSpot, SnapKind, SnapOptions, sensor_spot, snap};
use argus_plan::{
    Background, Command, End, Entity, Hinge, Id, Leads, Level, OpeningKind, Plan, Point, Side,
    Stairs, Swing, Versioned, pt,
};
use argus_sensors::{Freshness, Tint};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, Mesh, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, pos2,
    vec2,
};

use super::theme::{
    self, ACCENT, ALERT, BG, LINE, SURFACE, TEMP_COLD, TEMP_HOT, TEMP_WARM, TEXT, TEXT_2, TEXT_3,
};
use super::{fetch_image, now_ms, now_us, pick_image, send, sleep_ms};
use crate::plandoc::{self, Doc, EventList, MapEvent, View, fmt_len};
use crate::sensormap::{self, Layer, SensorList};

/// What a tap on the map asks the app to do.
#[derive(Clone, Debug, PartialEq)]
pub enum MapAction {
    /// Show this camera live, full window.
    Live(String),
    /// Replay from this time (ms), with this camera full window.
    Replay { camera: String, t_ms: f64 },
}

/// How far back the map shows events.
const WINDOWS: [(&str, f64); 3] = [
    ("15 min", 900_000.0),
    ("1 h", 3_600_000.0),
    ("6 h", 21_600_000.0),
];
const EVENTS_EVERY_MS: f64 = 15_000.0;

/// Marker colour per event label.
fn label_color(label: &str) -> Color32 {
    match label {
        "person" => ALERT,
        "vehicle" => Color32::from_rgb(0xF2, 0xB8, 0x5B),
        "animal" => Color32::from_rgb(0x7F, 0xD1, 0x8B),
        _ => TEXT_2,
    }
}

thread_local! {
    /// Toolbar buttons drawn this frame, (label, [x, y, w, h]), for scripts.
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

/// Below this width the plan is view-only.
pub const EDIT_MIN_WIDTH: f32 = 900.0;
const PROPS_W: f32 = 280.0;
const BAR_H: f32 = 44.0;
/// Unsaved edits are sent this long after the last one.
const AUTOSAVE_MS: f64 = 1200.0;

const WALL: Color32 = Color32::from_rgb(0xB4, 0xB4, 0xBC);
const ROOM: Color32 = Color32::from_rgb(0x14, 0x14, 0x17);

enum Msg {
    Loaded(Versioned),
    LoadFailed(String),
    Saved(u64),
    Conflict,
    SaveFailed(String),
    Uploaded {
        id: String,
        w: u32,
        h: u32,
    },
    Failed(String),
    Events(Vec<MapEvent>),
    AgentStatus(serde_json::Value),
    /// The floor plan model was changed.
    PlanModel,
    /// What the agent is doing now (None: idle).
    AgentBusy(Option<String>),
    /// An agent's answer: commands, summary, warnings, run.
    Draft(serde_json::Value),
    Image {
        id: String,
        size: [usize; 2],
        orig: [u32; 2],
        rgba: Vec<u8>,
    },
    /// A camera's picture for calibrating it.
    Snapshot {
        key: String,
        from: &'static str,
        size: [usize; 2],
        orig: [u32; 2],
        rgba: Vec<u8>,
    },
    SnapshotFailed(String),
    Tracks(Vec<paths::TrackPath>),
    /// `/api/sensors`, as it changes.
    Sensors(SensorList),
    /// The server has no sensors (no Zigbee).
    NoSensors,
    /// A sensor's history for the reading card: device, kind, points.
    History(String, String, Vec<(i64, f64)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Select,
    Wall,
    Door,
    Window,
    Room,
    Dimension,
    Camera,
    Sensor,
    Stairs,
    Pan,
    Scale,
}

/// A floor on screen.
struct Floor {
    level: Level,
    /// The map's view, moved to where this floor is.
    view: View,
    /// Its extent, in its own coordinates.
    bounds: Option<(Point, Point)>,
}

impl Floor {
    fn rect(&self) -> Option<Rect> {
        self.bounds
            .map(|(lo, hi)| Rect::from_two_pos(sp(&self.view, lo), sp(&self.view, hi)))
    }
}

/// What the map writes in the rooms.
#[derive(Clone, Copy, PartialEq)]
struct Labels {
    /// Names, where a room shows its name at all.
    names: bool,
    areas: bool,
}

impl Labels {
    const NAMES: &str = "argus.map.names";
    const AREAS: &str = "argus.map.areas";

    fn stored() -> Self {
        Labels {
            names: super::stored_choice(Self::NAMES).unwrap_or(true),
            areas: super::stored_choice(Self::AREAS).unwrap_or(false),
        }
    }

    fn store(self) {
        super::store_choice(Self::NAMES, self.names);
        super::store_choice(Self::AREAS, self.areas);
    }
}

/// What the agent needs to draw a level again: its trace, and what the
/// user has to say about it.
struct Redraw {
    level: Id,
    asset: String,
    trace: serde_json::Value,
    /// Its questions, likely answers, and the user's.
    questions: Vec<(String, Vec<String>, String)>,
    /// Anything else to change.
    note: String,
}

impl Redraw {
    /// From an import's answer; None for other drafts.
    fn from(v: &serde_json::Value, level: Id) -> Option<Self> {
        let text = |v: &serde_json::Value| v.as_str().unwrap_or("").to_owned();
        let list = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
        v["trace"].is_object().then(|| Redraw {
            level,
            asset: text(&v["asset"]),
            trace: v["trace"].clone(),
            questions: list(&v["questions"])
                .iter()
                .map(|q| {
                    let options = list(&q["options"]).iter().map(text).collect();
                    (text(&q["question"]), options, String::new())
                })
                .collect(),
            note: String::new(),
        })
    }

    /// The request, if there is anything new to go by.
    fn body(&self) -> Option<serde_json::Value> {
        let answers: Vec<_> = self
            .questions
            .iter()
            .filter(|q| !q.2.trim().is_empty())
            .map(|q| serde_json::json!({"question": q.0, "answer": q.2.trim()}))
            .collect();
        let note = self.note.trim();
        (!answers.is_empty() || !note.is_empty()).then(|| {
            serde_json::json!({
                "asset": self.asset, "level": self.level.0, "trace": self.trace,
                "answers": answers, "notes": note,
            })
        })
    }
}

impl Tool {
    const BAR: [(Tool, &'static str, egui::Key); 10] = [
        (Tool::Select, "Select", egui::Key::V),
        (Tool::Wall, "Wall", egui::Key::W),
        (Tool::Door, "Door", egui::Key::D),
        (Tool::Window, "Window", egui::Key::N),
        (Tool::Room, "Room", egui::Key::R),
        (Tool::Stairs, "Stairs", egui::Key::T),
        (Tool::Dimension, "Dimension", egui::Key::M),
        (Tool::Camera, "Camera", egui::Key::C),
        (Tool::Sensor, "Sensor", egui::Key::S),
        (Tool::Pan, "Pan", egui::Key::H),
    ];
    fn name(self) -> &'static str {
        match self {
            Tool::Scale => "Scale",
            t => Tool::BAR.iter().find(|x| x.0 == t).map_or("", |x| x.1),
        }
    }
}

struct Bg {
    tex: egui::TextureHandle,
    /// The image's real size in pixels (the texture may be smaller).
    px: [u32; 2],
}

enum Drag {
    Pan,
    Box {
        start: Pos2,
    },
    Move {
        from: Point,
        ids: Vec<Id>,
        node: Option<Id>,
    },
    Heading {
        camera: Id,
    },
    PlaceCamera {
        at: Point,
    },
    /// A point of a stairs' path.
    Step {
        stairs: Id,
        i: usize,
    },
}

/// What the pointer would do in a draw tool, for the preview.
enum Hint {
    Snap(argus_plan::snap::Snapped),
    Opening {
        wall: Id,
        offset: f64,
        side: Side,
    },
    /// Where a sensor would go, and which device.
    Sensor(SensorSpot, String),
}

/// A device's history for the card: (device, kind, `[ms, value]` points).
type History = (String, String, Vec<(i64, f64)>);

/// The reading card open on the map.
#[derive(Clone, Debug, PartialEq)]
struct Card {
    /// The device it shows (its history line).
    ieee: String,
    /// The room it was opened on, if any.
    room: Option<Id>,
}

/// How a room is labelled on the map's sensor layer.
struct RoomShow {
    tint: Option<Color32>,
    main: String,
    main_col: Color32,
    sub: String,
    sub_col: Color32,
}

pub struct PlanView {
    token: Option<String>,
    inbox: Rc<RefCell<Vec<Msg>>>,
    doc: Option<Doc>,
    error: Option<String>,
    note: Option<(String, f64)>,
    pub editing: bool,
    tool: Tool,
    level: Option<Id>,
    view: Option<View>,
    sel: Vec<Id>,
    chain: Option<(Point, Point)>, // (first, last) of a wall chain
    first_click: Option<Point>,
    typed: String,
    drag: Option<Drag>,
    preview: Option<Plan>,
    wall_thickness: f64,
    door_width: f64,
    window_width: f64,
    camera_pick: String,
    bgs: HashMap<String, Bg>,
    bg_loading: HashSet<String>,
    last_edit_ms: f64,
    focus_name: bool,
    edit: Option<Entity>,
    wall_len: Option<(Id, f64)>,
    scale_input: String,
    /// The scale tool's second point.
    scale_to: Option<Point>,
    canvas: Rect,
    hover_world: Option<Point>,
    events: Vec<MapEvent>,
    events_ms: f64,
    window: usize,
    /// Event markers drawn last frame: (screen position, index in events).
    markers: Vec<(Pos2, usize)>,
    action: Option<MapAction>,
    /// `/api/agent/status`, once fetched for the editor.
    agent: Option<serde_json::Value>,
    agent_asked: bool,
    agent_busy: Option<String>,
    /// The floor plan model while it is being changed.
    model_edit: Option<String>,
    ask_text: String,
    /// The draft under review: (summary, warnings, cost in USD).
    draft_info: Option<(String, Vec<String>, f64)>,
    /// For having the agent draw the draft again.
    redraw: Option<Redraw>,
    /// A camera being calibrated.
    calib: Option<calib::Calib>,
    /// Tracks with plan positions, for paths on the map.
    tracks: Vec<paths::TrackPath>,
    tracks_ms: f64,
    /// Live mode: only what is moving now, polled every second.
    live: bool,
    /// Paths drawn last frame: (screen points, index in tracks).
    path_hits: Vec<(Vec<Pos2>, usize)>,
    /// `/api/sensors` (None until loaded, or without Zigbee).
    sensors: Option<SensorList>,
    /// The server has no sensors.
    no_sensors: bool,
    /// The server's clock minus ours, ms.
    sensors_offset_ms: f64,
    /// The device the Sensor tool places next (IEEE address).
    sensor_pick: Option<String>,
    /// A device being dragged from the side panel onto the plan.
    drag_device: Option<String>,
    /// What the map shows on rooms; None for nothing.
    layer: Option<Layer>,
    /// The layer was chosen by hand (else it follows what's placed).
    layer_chosen: bool,
    /// What rooms are labelled with, remembered on this device.
    labels: Labels,
    /// The stairs being drawn, from the bottom step up.
    steps: Vec<Point>,
    stairs_width: f64,
    /// Whether the floors were stacked when the view was fitted.
    stacked: bool,
    card: Option<Card>,
    /// The card's history: (device, kind, points).
    history: Option<History>,
    /// Sensor rows in the side panel last frame, for scripts.
    sensor_rows: Vec<(String, [f32; 4])>,
    /// Where the reading card was drawn last frame.
    card_rect: Option<Rect>,
}

fn sp(v: &View, p: Point) -> Pos2 {
    let (x, y) = v.to_screen(p);
    pos2(x, y)
}

fn wp(v: &View, p: Pos2) -> Point {
    v.to_world((p.x, p.y))
}

impl PlanView {
    pub fn new(token: Option<String>, ctx: &egui::Context) -> Self {
        let mut v = PlanView {
            token,
            inbox: Rc::default(),
            doc: None,
            error: None,
            note: None,
            editing: false,
            tool: Tool::Select,
            level: None,
            view: None,
            sel: Vec::new(),
            chain: None,
            first_click: None,
            typed: String::new(),
            drag: None,
            preview: None,
            wall_thickness: 230.0,
            door_width: 820.0,
            window_width: 1200.0,
            camera_pick: String::new(),
            bgs: HashMap::new(),
            bg_loading: HashSet::new(),
            last_edit_ms: 0.0,
            focus_name: false,
            edit: None,
            wall_len: None,
            scale_input: String::new(),
            scale_to: None,
            canvas: Rect::NOTHING,
            hover_world: None,
            events: Vec::new(),
            events_ms: f64::NEG_INFINITY,
            window: 1,
            markers: Vec::new(),
            action: None,
            agent: None,
            agent_asked: false,
            agent_busy: None,
            model_edit: None,
            ask_text: String::new(),
            draft_info: None,
            redraw: None,
            calib: None,
            tracks: Vec::new(),
            tracks_ms: f64::NEG_INFINITY,
            live: false,
            path_hits: Vec::new(),
            sensors: None,
            no_sensors: false,
            sensors_offset_ms: 0.0,
            sensor_pick: None,
            drag_device: None,
            layer: None,
            layer_chosen: false,
            labels: Labels::stored(),
            steps: Vec::new(),
            stairs_width: 900.0,
            stacked: false,
            card: None,
            history: None,
            sensor_rows: Vec::new(),
            card_rect: None,
        };
        v.load(ctx);
        v.follow_sensors(ctx);
        v
    }

    /// Follows `/api/sensors` (a long poll) for as long as the view lives.
    fn follow_sensors(&mut self, ctx: &egui::Context) {
        let weak = Rc::downgrade(&self.inbox);
        let (token, ctx) = (self.token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let mut after: Option<u64> = None;
            let mut failures: i32 = 0;
            loop {
                let path = match after {
                    Some(v) => format!("/api/sensors?after={v}"),
                    None => "/api/sensors".to_string(),
                };
                let r = send("GET", &path, None, None, token.as_deref()).await;
                let Some(inbox) = weak.upgrade() else { return };
                match r {
                    Ok((200, body)) => match serde_json::from_str::<SensorList>(&body) {
                        Ok(list) => {
                            failures = 0;
                            after = Some(list.version);
                            inbox.borrow_mut().push(Msg::Sensors(list));
                            ctx.request_repaint();
                        }
                        Err(_) => failures += 1,
                    },
                    Ok((404, _)) => {
                        inbox.borrow_mut().push(Msg::NoSensors);
                        ctx.request_repaint();
                        return;
                    }
                    _ => failures += 1,
                }
                drop(inbox);
                sleep_ms(if failures > 0 {
                    (2000 * failures).min(30_000)
                } else {
                    250
                })
                .await;
            }
        });
    }

    /// Fetches the last 24 hours of `kind` from `ieee` for the card.
    fn fetch_history(&mut self, ctx: &egui::Context, ieee: &str, kind: &str) {
        if self
            .history
            .as_ref()
            .is_some_and(|h| h.0 == ieee && h.1 == kind)
        {
            return;
        }
        self.history = Some((ieee.to_owned(), kind.to_owned(), Vec::new()));
        let path = format!("/api/sensors/{ieee}/history?kind={kind}&hours=24");
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        let (ieee, kind) = (ieee.to_owned(), kind.to_owned());
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok((200, body)) = send("GET", &path, None, None, token.as_deref()).await
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
            {
                let pts: Vec<(i64, f64)> = v["points"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| Some((p[0].as_i64()?, p[1].as_f64()?)))
                            .collect()
                    })
                    .unwrap_or_default();
                inbox.borrow_mut().push(Msg::History(ieee, kind, pts));
                ctx.request_repaint();
            }
        });
    }

    /// The server's clock now, Unix ms.
    fn server_now(&self) -> f64 {
        now_us() as f64 / 1000.0 + self.sensors_offset_ms
    }

    fn load(&mut self, ctx: &egui::Context) {
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let msg = match send("GET", "/api/plan", None, None, token.as_deref()).await {
                Ok((200, body)) => match serde_json::from_str::<Versioned>(&body) {
                    Ok(v) => Msg::Loaded(v),
                    Err(e) => Msg::LoadFailed(format!("the plan didn't parse: {e}")),
                },
                Ok((code, _)) => Msg::LoadFailed(format!("loading the plan: HTTP {code}")),
                Err(e) => Msg::LoadFailed(e),
            };
            inbox.borrow_mut().push(msg);
            ctx.request_repaint();
        });
    }

    fn fetch_events(&mut self, ctx: &egui::Context) {
        if now_ms() - self.events_ms < EVENTS_EVERY_MS {
            return;
        }
        self.events_ms = now_ms();
        let from = super::now_us() / 1000 - WINDOWS[self.window].1 as i64;
        let path = format!("/api/events?from={from}");
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok((200, body)) = send("GET", &path, None, None, token.as_deref()).await
                && let Ok(list) = serde_json::from_str::<EventList>(&body)
            {
                inbox.borrow_mut().push(Msg::Events(list.events));
                ctx.request_repaint();
            }
        });
    }

    fn note(&mut self, msg: impl Into<String>) {
        self.note = Some((msg.into(), now_ms() + 4000.0));
    }

    /// Handles async results.
    fn poll(&mut self, ctx: &egui::Context) {
        let msgs: Vec<Msg> = self.inbox.borrow_mut().drain(..).collect();
        for m in msgs {
            match m {
                Msg::Loaded(v) => {
                    match &mut self.doc {
                        Some(d) => d.reload(v),
                        None => self.doc = Some(Doc::new(v)),
                    }
                    self.error = None;
                    let levels = &self.doc.as_ref().unwrap().plan.levels;
                    if self.level.is_none_or(|l| !levels.iter().any(|x| x.id == l)) {
                        self.level = levels.first().map(|l| l.id);
                    }
                    self.sel.clear();
                }
                Msg::LoadFailed(e) => self.error = Some(e),
                Msg::Saved(v) => {
                    if let Some(d) = &mut self.doc {
                        d.saved(v);
                    }
                }
                Msg::Conflict => {
                    self.note("The plan was changed elsewhere; reloaded it. Your last edits were not saved.");
                    self.load(ctx);
                }
                Msg::SaveFailed(e) => {
                    if let Some(d) = &mut self.doc {
                        d.save_failed();
                    }
                    self.note(format!("Couldn't save: {e}"));
                    self.last_edit_ms = now_ms() + 5000.0;
                }
                Msg::Uploaded { id, w, h } => {
                    if self.agent_ready() {
                        // A model is set up: it reads the plan, scales it and
                        // draws it as a draft to accept or discard.
                        self.import_asset(ctx, id);
                    } else {
                        self.place_background(id, w, h);
                    }
                }
                Msg::Failed(e) => self.note(e),
                Msg::Events(e) => self.events = e,
                Msg::AgentStatus(v) => self.agent = Some(v),
                Msg::PlanModel => self.model_edit = None,
                Msg::AgentBusy(b) => self.agent_busy = b,
                Msg::Draft(v) => self.take_draft(v),
                Msg::Image {
                    id,
                    size,
                    orig,
                    rgba,
                } => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
                    let tex = ctx.load_texture(format!("plan-bg-{id}"), img, Default::default());
                    self.bgs.insert(id, Bg { tex, px: orig });
                }
                Msg::Snapshot {
                    key,
                    from,
                    size,
                    orig,
                    rgba,
                } => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
                    let tex = ctx.load_texture(key.clone(), img, Default::default());
                    self.bgs.insert(key.clone(), Bg { tex, px: orig });
                    if let Some(k) = &mut self.calib {
                        k.snap = calib::Snap::Ready(key, from);
                    }
                }
                Msg::Tracks(t) => self.tracks = t,
                Msg::Sensors(list) => {
                    self.sensors_offset_ms = list.now_ms as f64 - now_us() as f64 / 1000.0;
                    self.sensors = Some(list);
                }
                Msg::NoSensors => {
                    self.no_sensors = true;
                    self.sensors = None;
                }
                Msg::History(ieee, kind, pts) => {
                    if self
                        .history
                        .as_ref()
                        .is_some_and(|h| h.0 == ieee && h.1 == kind)
                    {
                        self.history = Some((ieee, kind, pts));
                    }
                }
                Msg::SnapshotFailed(e) => {
                    if let Some(k) = &mut self.calib {
                        k.snap = calib::Snap::Failed(e);
                    }
                }
            }
        }
    }

    fn save(&mut self, ctx: &egui::Context) {
        let Some((version, commands)) = self.doc.as_mut().and_then(|d| d.begin_save()) else {
            return;
        };
        let body = serde_json::json!({ "version": version, "commands": commands }).to_string();
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let r = send(
                "POST",
                "/api/plan/commands",
                Some(&wasm_bindgen::JsValue::from_str(&body)),
                Some("application/json"),
                token.as_deref(),
            )
            .await;
            let msg = match r {
                Ok((200, b)) => serde_json::from_str::<serde_json::Value>(&b)
                    .ok()
                    .and_then(|v| v["version"].as_u64())
                    .map_or(Msg::SaveFailed("odd answer".into()), Msg::Saved),
                Ok((409, _)) => Msg::Conflict,
                Ok((code, b)) => Msg::SaveFailed(
                    serde_json::from_str::<serde_json::Value>(&b)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(String::from))
                        .unwrap_or_else(|| format!("HTTP {code}")),
                ),
                Err(e) => Msg::SaveFailed(e),
            };
            inbox.borrow_mut().push(msg);
            ctx.request_repaint();
        });
    }

    /// Applies an edit; shows why if it's refused.
    fn exec(&mut self, cmd: Command) -> bool {
        let Some(d) = &mut self.doc else { return false };
        match d.exec(cmd) {
            Ok(()) => {
                self.last_edit_ms = now_ms();
                true
            }
            Err(e) => {
                self.note(e.to_string());
                false
            }
        }
    }

    fn level(&self) -> Option<&Level> {
        let d = self.doc.as_ref()?;
        let plan = self.preview.as_ref().unwrap_or(&d.plan);
        self.level.and_then(|id| plan.level(id))
    }

    /// The floors the map shows together, lowest first: all with something
    /// on them. When there's nothing at all, the current one.
    fn shown_levels(&self) -> Vec<&Level> {
        let drawn: Vec<&Level> = self.doc.iter().flat_map(|d| &d.plan.levels).collect();
        let drawn: Vec<&Level> = drawn
            .into_iter()
            .filter(|l| plandoc::bounds(l, false).is_some())
            .collect();
        if drawn.is_empty() {
            self.level().into_iter().collect()
        } else {
            drawn
        }
    }

    /// Where the floors go on the map (not when editing).
    fn sheet(&self) -> Option<plandoc::Sheet> {
        let boxes: Vec<_> = self
            .shown_levels()
            .iter()
            .filter_map(|l| plandoc::bounds(l, false))
            .collect();
        plandoc::arrange(&boxes, self.canvas.width(), self.canvas.height())
    }

    /// What's on screen: the level being edited, or else every floor.
    fn floors(&self) -> Vec<Floor> {
        let Some(view) = self.view else {
            return Vec::new();
        };
        let floor = |l: &Level, view| Floor {
            level: l.clone(),
            view,
            bounds: plandoc::bounds(l, false),
        };
        match self.sheet().filter(|_| !self.editing) {
            Some(s) => self
                .shown_levels()
                .into_iter()
                .zip(&s.offsets)
                .map(|(l, by)| floor(l, view.shifted(*by)))
                .collect(),
            None => self.level().map(|l| floor(l, view)).into_iter().collect(),
        }
    }

    /// Zooms the map to one of its floors.
    fn fit_floor(&mut self, id: Id) {
        let Some(s) = self.sheet() else { return };
        let to = self
            .shown_levels()
            .iter()
            .zip(&s.offsets)
            .find(|(l, _)| l.id == id)
            .and_then(|(l, by)| {
                let (lo, hi) = plandoc::bounds(l, false)?;
                Some((pt(lo.x + by.x, lo.y + by.y), pt(hi.x + by.x, hi.y + by.y)))
            });
        if let Some((lo, hi)) = to {
            self.fit_to(lo, hi);
        }
    }

    fn level_id(&self) -> Id {
        self.level.unwrap_or(Id(0))
    }

    fn upload(&mut self, ctx: &egui::Context) {
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        pick_image(move |file| {
            let (inbox, token, ctx) = (inbox.clone(), token.clone(), ctx.clone());
            wasm_bindgen_futures::spawn_local(async move {
                let ct = file.type_();
                let r = send(
                    "POST",
                    "/api/plan/assets",
                    Some(&file.into()),
                    Some(if ct.is_empty() {
                        "application/octet-stream"
                    } else {
                        &ct
                    }),
                    token.as_deref(),
                )
                .await;
                let msg = match r {
                    Ok((201, b)) => {
                        let v: serde_json::Value = serde_json::from_str(&b).unwrap_or_default();
                        match (v["id"].as_str(), v["width"].as_u64(), v["height"].as_u64()) {
                            (Some(id), Some(w), Some(h)) => Msg::Uploaded {
                                id: id.into(),
                                w: w as u32,
                                h: h as u32,
                            },
                            _ => Msg::Failed("odd answer to the upload".into()),
                        }
                    }
                    Ok((_, b)) => Msg::Failed(
                        serde_json::from_str::<serde_json::Value>(&b)
                            .ok()
                            .and_then(|v| v["error"].as_str().map(String::from))
                            .unwrap_or_else(|| "the upload failed".into()),
                    ),
                    Err(e) => Msg::Failed(e),
                };
                inbox.borrow_mut().push(msg);
                ctx.request_repaint();
            });
        });
    }

    /// A new background: about 20 m wide over the plan, half see-through,
    /// then the scale tool to set it properly.
    fn place_background(&mut self, asset: String, w: u32, _h: u32) {
        let Some(l) = self.level() else { return };
        let (lo, hi) = plandoc::bounds(l, false).unwrap_or((pt(0.0, 0.0), pt(20000.0, 15000.0)));
        let span = (hi.x - lo.x).max(20000.0);
        let mm_per_px = span / w.max(1) as f64;
        let cmd = Command::SetBackground {
            level: self.level_id(),
            background: Some(Background {
                asset,
                mm_per_px,
                offset: pt(lo.x, hi.y.max(lo.y + 1000.0)),
                rotation: 0.0,
                opacity: 0.5,
            }),
        };
        if self.exec(cmd) {
            self.tool = Tool::Scale;
            self.first_click = None;
            self.scale_input.clear();
            self.note("Image added. Now click two points a known distance apart.");
        }
    }

    fn ensure_bg(&mut self, ctx: &egui::Context) {
        let wanted: Vec<Background> = if self.editing {
            self.level()
                .and_then(|l| l.background.clone())
                .into_iter()
                .collect()
        } else {
            self.shown_levels()
                .iter()
                .filter_map(|l| l.background.clone())
                .filter(|b| b.opacity > 0.0)
                .collect()
        };
        for bg in wanted {
            self.load_bg(bg, ctx);
        }
    }

    fn load_bg(&mut self, bg: Background, ctx: &egui::Context) {
        if self.bgs.contains_key(&bg.asset) || !self.bg_loading.insert(bg.asset.clone()) {
            return;
        }
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let path = format!("/api/plan/assets/{}", bg.asset);
            let msg = match fetch_image(&path, token.as_deref(), 4096).await {
                Ok((size, orig, rgba)) => Msg::Image {
                    id: bg.asset,
                    size,
                    orig,
                    rgba,
                },
                Err(e) => Msg::Failed(format!("background image: {e}")),
            };
            inbox.borrow_mut().push(msg);
            ctx.request_repaint();
        });
    }

    /// For scripts and the stats readout.
    pub fn stats(&self) -> serde_json::Value {
        let d = self.doc.as_ref();
        let l = self.level();
        let floors = self.floors();
        let sensors_stats = serde_json::json!({
            "loaded": self.sensors.is_some(),
            "devices": self.sensors.as_ref().map_or(0, |s| s.sensors.len()),
            "placed": l.map_or(0, |l| l.sensors.len()),
            "layer": self.layer.map(|x| x.label()),
            "pick": self.sensor_pick,
            "dragging": self.drag_device,
            "card": self.card.as_ref().map(|c| c.ieee.clone()),
            "rows": self.sensor_rows,
            "on_screen": floors.iter().flat_map(|f| f.level.sensors.iter().map(|s| {
                let p = sp(&f.view, s.at);
                serde_json::json!({ "device": s.device, "x": p.x, "y": p.y })
            })).collect::<Vec<_>>(),
            "rooms_on_screen": floors.iter().flat_map(|f| f.level.rooms.iter().map(|r| {
                let p = sp(&f.view, r.at);
                serde_json::json!({ "room": r.name, "level": f.level.id.0, "x": p.x, "y": p.y })
            })).collect::<Vec<_>>(),
        });
        serde_json::json!({
            "loaded": d.is_some(),
            "error": self.error,
            "note": self.note.as_ref().map(|n| n.0.clone()),
            "editing": self.editing,
            "tool": self.tool.name(),
            "level": self.level.map(|l| l.0),
            "levels": d.map(|d| d.plan.levels.iter().map(|l| l.name.clone()).collect::<Vec<_>>()),
            "version": d.map(|d| d.version),
            "dirty": d.is_some_and(|d| d.dirty()),
            "saving": d.is_some_and(|d| d.saving()),
            "can_undo": d.is_some_and(|d| d.can_undo()),
            "selection": self.sel.iter().map(|i| i.0).collect::<Vec<_>>(),
            "counts": l.map(|l| serde_json::json!({
                "walls": l.walls.len(), "openings": l.openings.len(), "rooms": l.rooms.len(),
                "dimensions": l.dimensions.len(), "cameras": l.cameras.len(),
                "background": l.background.is_some(),
            })),
            "background": l.and_then(|l| l.background.clone()),
            "view": self.view.map(|v| [v.origin.0, v.origin.1, v.scale]),
            "canvas": [self.canvas.min.x, self.canvas.min.y, self.canvas.width(), self.canvas.height()],
            "chain": self.chain.is_some(),
            "typed": self.typed,
            "images": { "loaded": self.bgs.len(), "loading": self.bg_loading.len() },
            "agent": {
                "status": self.agent,
                "busy": self.agent_busy,
                "draft": self.draft_info.as_ref().map(|(s, w, c)| serde_json::json!({
                    "summary": s, "warnings": w, "cost_usd": c,
                    "new_entities": self.doc.as_ref().map_or(0, |d| d.draft_ids().len()),
                })),
            },
            "buttons": BUTTONS.with(|b| b.borrow().clone()),
            "events": self.events.len(),
            "markers": self.markers.iter().map(|(p, i)| serde_json::json!({
                "x": p.x, "y": p.y, "camera": self.events[*i].camera, "label": self.events[*i].label,
                "start_ms": self.events[*i].start_ms,
            })).collect::<Vec<_>>(),
            "cameras_on_screen": floors.iter().flat_map(|f| f.level.cameras.iter().map(|c| {
                let p = sp(&f.view, c.at);
                serde_json::json!({ "camera": c.camera, "x": p.x, "y": p.y })
            })).collect::<Vec<_>>(),
            "floors": floors.iter().map(|f| serde_json::json!({
                "name": f.level.name,
                "rect": f.rect().map(|r| [r.min.x, r.min.y, r.width(), r.height()]),
            })).collect::<Vec<_>>(),
            "window": WINDOWS[self.window].0,
            "paths": self.paths_stats(),
            "calibrating": self.calib.as_ref().map(|k| serde_json::json!({
                "camera": k.name, "pairs": k.pairs.len(), "pending": k.pending.is_some(),
                "rms_mm": k.fit.as_ref().and_then(|f| f.as_ref().ok()).map(|f| f.rms_mm),
                "outliers": k.fit.as_ref().and_then(|f| f.as_ref().ok()).map(|f| f.outliers.clone()),
                "picture": matches!(k.snap, calib::Snap::Ready(..)),
                "image": k.image_rect.map(|r| [r.min.x, r.min.y, r.width(), r.height()]),
            })),
            "stairs": floors.iter().flat_map(|f| f.level.stairs.iter().map(|s| serde_json::json!({
                "id": s.id.0, "level": f.level.id.0, "confirmed": s.confirmed,
                "path": s.path.iter().map(|q| { let q = sp(&f.view, *q); [q.x, q.y] }).collect::<Vec<_>>(),
            }))).collect::<Vec<_>>(),
            "headings": l.map(|l| l.cameras.iter().map(|c| (c.camera.clone(), c.heading)).collect::<std::collections::BTreeMap<_, _>>()),
            "sensors": sensors_stats,
        })
    }

    /// Draws the plan in `rect`. `cameras` are the configured camera names;
    /// `admin` says whether editing is allowed.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        cameras: &[String],
        admin: bool,
    ) -> Option<MapAction> {
        let ctx = ui.ctx().clone();
        BUTTONS.with(|b| b.borrow_mut().clear());
        self.poll(&ctx);
        let wide = rect.width() >= EDIT_MIN_WIDTH;
        if self.editing && (!wide || !admin) {
            self.set_editing(false);
        }
        if let Some(d) = &self.doc
            && d.dirty()
            && !d.saving()
        {
            let wait = AUTOSAVE_MS - (now_ms() - self.last_edit_ms);
            if wait <= 0.0 {
                self.save(&ctx);
            } else {
                // Come back to save even if nothing else happens.
                ctx.request_repaint_after(std::time::Duration::from_millis(wait as u64 + 20));
            }
        }
        if self.camera_pick.is_empty()
            || (!cameras.contains(&self.camera_pick) && !cameras.is_empty())
        {
            self.camera_pick = cameras.first().cloned().unwrap_or_default();
        }
        self.ensure_bg(&ctx);
        self.auto_layer();
        if self.editing && !self.agent_asked {
            self.agent_asked = true;
            self.fetch_agent_status(&ctx);
        }

        let p = ui.painter_at(rect);
        p.rect_filled(rect, CornerRadius::ZERO, BG);
        let bar = Rect::from_min_size(rect.min, vec2(rect.width(), BAR_H));
        let mut canvas = Rect::from_min_max(pos2(rect.left(), bar.bottom()), rect.max);
        let props = self.editing.then(|| {
            let r = Rect::from_min_max(pos2(rect.right() - PROPS_W, bar.bottom()), rect.max);
            canvas.max.x = r.left();
            r
        });
        let calib_pane = (self.editing && self.calib.is_some()).then(|| {
            let r = Rect::from_min_max(
                canvas.min,
                pos2(canvas.left() + canvas.width() * 0.5, canvas.bottom()),
            );
            canvas.min.x = r.right();
            r
        });
        self.canvas = canvas;

        if self.doc.is_none() {
            let msg = self
                .error
                .clone()
                .unwrap_or_else(|| "loading the plan…".into());
            p.text(
                canvas.center(),
                Align2::CENTER_CENTER,
                msg,
                theme::regular(13.5),
                TEXT_2,
            );
            return None;
        }
        if !self.editing {
            self.fetch_events(&ctx);
            self.fetch_tracks(&ctx);
            if self.live {
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
            }
        }
        // Resized, and the floors now fit better the other way.
        if !self.editing && self.sheet().is_some_and(|s| s.stacked != self.stacked) {
            self.view = None;
        }
        if self.view.is_none() {
            self.fit();
        }
        self.canvas_ui(ui, canvas, cameras);
        if let Some(r) = calib_pane {
            self.calib_image_ui(ui, r);
        }
        self.bar_ui(ui, bar, admin && wide);
        if let Some(r) = props {
            self.props_ui(ui, r, cameras);
        }
        // A device dragged from the side panel lands where it's let go.
        if let Some(dev) = self.drag_device.clone() {
            let (released, pos) = ctx.input(|i| (i.pointer.any_released(), i.pointer.latest_pos()));
            if released {
                self.drag_device = None;
                if let (Some(pos), Some(view)) = (pos, self.view)
                    && self.editing
                    && self.canvas.contains(pos)
                {
                    let r = self.sensor_radius();
                    if let Some(spot) = self.level().map(|l| sensor_spot(l, wp(&view, pos), r)) {
                        self.place_sensor(dev, spot.at);
                    }
                }
            } else {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            }
        }
        if self.editing {
            self.draft_bar(ui, canvas);
        }
        if let Some((msg, until)) = self.note.clone() {
            if now_ms() > until {
                self.note = None;
            } else {
                let g = p.layout_no_wrap(msg, theme::regular(12.5), TEXT);
                let r = Rect::from_center_size(
                    pos2(canvas.center().x, canvas.bottom() - 28.0),
                    g.size() + vec2(28.0, 14.0),
                );
                p.rect_filled(r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
                p.rect_stroke(
                    r,
                    CornerRadius::same(theme::PILL_RADIUS),
                    Stroke::new(1.0, LINE),
                    StrokeKind::Inside,
                );
                p.galley(r.min + vec2(14.0, 7.0), g, TEXT);
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
        self.action.take()
    }

    fn set_editing(&mut self, on: bool) {
        // The editor has one floor, the map all of them.
        if on != self.editing && self.shown_levels().len() > 1 {
            self.view = None;
        }
        self.editing = on;
        if !on {
            self.sel.clear();
        }
        self.calib = None;
        self.tool = Tool::Select;
        self.steps.clear();
        self.chain = None;
        self.first_click = None;
        self.typed.clear();
        self.drag = None;
        self.preview = None;
        self.edit = None;
    }

    /// Shows the draft's new walls, rooms and cameras (wherever the agent
    /// put them), or everything if it added none.
    fn fit_draft(&mut self) {
        let r = self.canvas;
        let (Some(d), Some(l)) = (&self.doc, self.level()) else {
            return;
        };
        let ids = d.draft_ids();
        let mut pts: Vec<Point> = l
            .nodes
            .iter()
            .filter(|n| ids.contains(&n.id))
            .map(|n| n.at)
            .collect();
        for w in l.walls.iter().filter(|w| ids.contains(&w.id)) {
            pts.extend(l.wall_ends(w).map(|(a, b)| [a, b]).into_iter().flatten());
        }
        pts.extend(l.rooms.iter().filter(|x| ids.contains(&x.id)).map(|x| x.at));
        pts.extend(
            l.cameras
                .iter()
                .filter(|x| ids.contains(&x.id))
                .map(|x| x.at),
        );
        let Some(first) = pts.first().copied() else {
            return;
        };
        if r.width() < 10.0 {
            return;
        }
        let (lo, hi) = pts.iter().fold((first, first), |(lo, hi), p| {
            (
                pt(lo.x.min(p.x), lo.y.min(p.y)),
                pt(hi.x.max(p.x), hi.y.max(p.y)),
            )
        });
        let margin = (r.width().min(r.height()) * 0.08).max(60.0);
        self.view = Some(View::fit(
            lo,
            hi,
            (r.min.x, r.min.y, r.width(), r.height()),
            margin,
        ));
    }

    fn fit(&mut self) {
        let r = self.canvas;
        if r.width() < 10.0 {
            return;
        }
        let sheet = self.sheet().filter(|_| !self.editing);
        self.stacked = sheet.as_ref().is_some_and(|s| s.stacked);
        let (lo, hi) = sheet
            .map(|s| (s.min, s.max))
            .or_else(|| self.level().and_then(|l| plandoc::bounds(l, false)))
            .unwrap_or((pt(-2000.0, -2000.0), pt(18000.0, 13000.0)));
        self.fit_to(lo, hi);
    }

    fn fit_to(&mut self, lo: Point, hi: Point) {
        let mut r = self.canvas;
        // Stacked floors reach the bottom: keep them off the events legend.
        if self.stacked {
            r.max.y -= 52.0;
        }
        // Phones get the plan as large as fits.
        let floor = if self.editing {
            40.0
        } else if r.width() < 640.0 {
            24.0
        } else {
            90.0
        };
        let margin = (r.width().min(r.height()) * 0.08).max(floor);
        self.view = Some(View::fit(
            lo,
            hi,
            (r.min.x, r.min.y, r.width(), r.height()),
            margin,
        ));
    }

    fn bar_ui(&mut self, ui: &mut egui::Ui, bar: Rect, can_edit: bool) {
        let p = ui.painter().clone();
        p.hline(bar.x_range(), bar.bottom() - 0.5, Stroke::new(1.0, LINE));
        let cy = bar.center().y;
        let id = ui.scope_id().with("planbar");
        let mut x = bar.left() + 12.0;
        // Levels.
        let named = |l: &Level| (l.id, l.name.clone());
        let levels: Vec<(Id, String)> = if self.editing {
            let plan = self.doc.as_ref().map(|d| &d.plan);
            plan.iter().flat_map(|p| &p.levels).map(named).collect()
        } else {
            self.shown_levels().into_iter().map(named).collect()
        };
        let together = !self.editing && levels.len() > 1;
        for (lid, name) in &levels {
            // The map shows every floor: a pill zooms to one, Fit back out.
            if together {
                if pill(ui, &p, &mut x, cy, name, false, id.with(lid.0)).clicked() {
                    self.level = Some(*lid);
                    self.fit_floor(*lid);
                }
                continue;
            }
            let on = Some(*lid) == self.level;
            if pill(ui, &p, &mut x, cy, name, on, id.with(lid.0)).clicked() && !on {
                self.level = Some(*lid);
                self.sel.clear();
                self.chain = None;
                self.view = None;
            }
        }
        if self.editing && pill(ui, &p, &mut x, cy, "+ Level", false, id.with("addlevel")).clicked()
        {
            let n = levels.len() + 1;
            let lid = self.doc.as_ref().map_or(Id(0), |d| Id(d.plan.next_id));
            if self.exec(Command::AddLevel {
                id: Some(lid),
                name: format!("Level {n}"),
            }) {
                self.level = Some(lid);
                self.sel.clear();
            }
        }
        x += 12.0;
        if !self.editing {
            p.vline(x, (cy - 10.0)..=(cy + 10.0), Stroke::new(1.0, LINE));
            x += 12.0;
            // Narrow (a phone): one pill that cycles the windows.
            let narrow = bar.width() < 640.0;
            let shown: Vec<usize> = if narrow {
                vec![self.window]
            } else {
                (0..WINDOWS.len()).collect()
            };
            for i in shown {
                let name = WINDOWS[i].0;
                let next = if narrow { (i + 1) % WINDOWS.len() } else { i };
                if pill(
                    ui,
                    &p,
                    &mut x,
                    cy,
                    name,
                    self.window == i,
                    id.with(("win", i)),
                )
                .clicked()
                    && self.window != next
                {
                    let i = next;
                    self.window = i;
                    self.events_ms = f64::NEG_INFINITY;
                    self.events.clear();
                    self.live = false;
                    self.tracks_ms = f64::NEG_INFINITY;
                }
            }
            if pill(ui, &p, &mut x, cy, "Live", self.live, id.with("live")).clicked() {
                self.live = !self.live;
                self.tracks_ms = f64::NEG_INFINITY;
                self.tracks.clear();
            }
            if self.has_sensor_layers() {
                x += 6.0;
                p.vline(x, (cy - 10.0)..=(cy + 10.0), Stroke::new(1.0, LINE));
                x += 12.0;
                if bar.width() < 640.0 {
                    // Narrow: one pill cycling temperature, humidity, off.
                    let label = self.layer.map_or("Climate", |l| match l {
                        Layer::Temperature => "Temp",
                        Layer::Humidity => "Humidity",
                    });
                    if pill(
                        ui,
                        &p,
                        &mut x,
                        cy,
                        label,
                        self.layer.is_some(),
                        id.with("layer"),
                    )
                    .clicked()
                    {
                        self.layer = match self.layer {
                            None => Some(Layer::Temperature),
                            Some(Layer::Temperature) => Some(Layer::Humidity),
                            Some(Layer::Humidity) => None,
                        };
                        self.layer_chosen = true;
                        self.card = None;
                    }
                } else {
                    for layer in [Layer::Temperature, Layer::Humidity] {
                        let on = self.layer == Some(layer);
                        if pill(
                            ui,
                            &p,
                            &mut x,
                            cy,
                            layer.label(),
                            on,
                            id.with(layer.label()),
                        )
                        .clicked()
                        {
                            self.layer = if on { None } else { Some(layer) };
                            self.layer_chosen = true;
                            self.card = None;
                        }
                    }
                }
            }
            // Narrow: on the map instead, see `labels_pill`.
            if !narrow {
                x += 6.0;
                p.vline(x, (cy - 10.0)..=(cy + 10.0), Stroke::new(1.0, LINE));
                x += 12.0;
                let was = self.labels;
                let on = was.names;
                if pill(ui, &p, &mut x, cy, "Names", on, id.with("names")).clicked() {
                    self.labels.names = !on;
                }
                let on = was.areas;
                if pill(ui, &p, &mut x, cy, "m²", on, id.with("areas")).clicked() {
                    self.labels.areas = !on;
                }
                if self.labels != was {
                    self.labels.store();
                }
            }
        }
        if self.editing {
            p.vline(x, (cy - 10.0)..=(cy + 10.0), Stroke::new(1.0, LINE));
            x += 12.0;
            for (tool, name, _) in Tool::BAR {
                // Where the bar is short: H, or dragging with the right button.
                if tool == Tool::Pan && bar.width() < 1230.0 {
                    continue;
                }
                if pill(ui, &p, &mut x, cy, name, self.tool == tool, id.with(name)).clicked() {
                    self.set_tool(tool);
                }
            }
        }
        // Right side, right to left.
        let mut rx = bar.right() - 12.0;
        let right_pill = |ui: &mut egui::Ui, rx: &mut f32, label: &str, on: bool, salt: &str| {
            let g = p.layout_no_wrap(label.into(), theme::regular(12.5), TEXT);
            let r = Rect::from_center_size(
                pos2(*rx - (g.size().x + 24.0) / 2.0, cy),
                vec2(g.size().x + 24.0, 26.0),
            );
            *rx = r.left() - 6.0;
            draw_pill(ui, &p, r, label, on, id.with(salt))
        };
        if self.editing {
            if right_pill(ui, &mut rx, "Done", true, "done").clicked() {
                if let Some(d) = &self.doc
                    && d.dirty()
                {
                    self.save(ui.ctx());
                }
                self.set_editing(false);
            }
            let (dirty, saving, undo, redo) =
                self.doc.as_ref().map_or((false, false, false, false), |d| {
                    (d.dirty(), d.saving(), d.can_undo(), d.can_redo())
                });
            if right_pill(ui, &mut rx, "Save", dirty, "save").clicked() {
                self.save(ui.ctx());
            }
            let (txt, col) = if saving {
                ("Saving…", TEXT_2)
            } else if dirty {
                ("Unsaved", ALERT)
            } else {
                ("Saved", TEXT_3)
            };
            let g = p.layout_no_wrap(txt.into(), theme::regular(12.0), col);
            rx -= g.size().x;
            p.galley(pos2(rx, cy - g.size().y / 2.0), g, col);
            if dirty {
                p.circle_filled(pos2(rx - 8.0, cy), 3.0, ALERT);
                rx -= 8.0;
            }
            rx -= 14.0;
            if right_pill(ui, &mut rx, "Redo", false, "redo").clicked() && redo {
                self.redo();
            }
            if right_pill(ui, &mut rx, "Undo", false, "undo").clicked() && undo {
                self.undo();
            }
        } else if can_edit {
            if right_pill(ui, &mut rx, "Edit plan", false, "edit").clicked() {
                self.set_editing(true);
            }
            // Stairs the agent drew, for someone who knows them to check.
            let plan = self.doc.as_ref().map(|d| &d.plan);
            let unsure = plan.iter().flat_map(|p| &p.levels).find_map(|l| {
                let s = l.stairs.iter().find(|s| !s.confirmed)?;
                Some((l.id, s.id))
            });
            if let Some((level, stairs)) = unsure
                && right_pill(ui, &mut rx, "Check stairs", true, "stairs").clicked()
            {
                self.level = Some(level);
                self.set_editing(true);
                self.sel = vec![stairs];
                self.view = None;
            }
        }
        if right_pill(ui, &mut rx, "Fit", false, "fit").clicked() {
            self.fit();
        }
    }

    fn set_tool(&mut self, t: Tool) {
        self.tool = t;
        self.steps.clear();
        self.chain = None;
        self.first_click = None;
        self.scale_to = None;
        self.typed.clear();
    }

    fn undo(&mut self) {
        if let Some(d) = &mut self.doc
            && d.undo()
        {
            self.last_edit_ms = now_ms();
            self.after_history();
        }
    }

    fn redo(&mut self) {
        if let Some(d) = &mut self.doc
            && d.redo()
        {
            self.last_edit_ms = now_ms();
            self.after_history();
        }
    }

    fn after_history(&mut self) {
        let d = self.doc.as_ref().unwrap();
        self.sel
            .retain(|id| d.plan.levels.iter().any(|l| l.entity(*id).is_some()));
        if self.level.is_none_or(|l| d.plan.level(l).is_none()) {
            self.level = d.plan.levels.first().map(|l| l.id);
        }
        self.edit = None;
        self.chain = None;
        self.steps.clear();
    }

    fn keys(&mut self, ctx: &egui::Context) {
        if ctx.text_edit_focused() {
            return;
        }
        let (undo, redo, esc, del, enter) = ctx.input_mut(|i| {
            let redo = i.consume_key(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::Z,
            ) || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y);
            let undo = i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z);
            (
                undo,
                redo,
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                i.key_pressed(egui::Key::Enter),
            )
        });
        if !self.editing {
            return;
        }
        if undo {
            self.undo();
        }
        if redo {
            self.redo();
        }
        // Typed lengths while drawing a wall: "3600", "3.6m", "3600<90".
        if self.chain.is_some() {
            let text: String = ctx.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::Text(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect()
            });
            for ch in text.chars() {
                if ch.is_ascii_digit()
                    || ".<mc-".contains(ch)
                    || (ch == 'm' && !self.typed.is_empty())
                {
                    self.typed.push(ch);
                }
            }
            if !self.typed.is_empty() {
                if del {
                    self.typed.pop();
                    return;
                }
                if enter {
                    self.apply_typed();
                    return;
                }
            }
        }
        if enter && !self.steps.is_empty() {
            self.finish_stairs();
        }
        if esc {
            if !self.steps.is_empty() {
                self.steps.clear();
            } else if !self.typed.is_empty() {
                self.typed.clear();
            } else if self.chain.is_some() || self.first_click.is_some() || self.drag.is_some() {
                self.chain = None;
                self.first_click = None;
                self.drag = None;
                self.preview = None;
            } else if !self.sel.is_empty() {
                self.sel.clear();
            } else {
                self.set_tool(Tool::Select);
            }
        }
        if del && self.typed.is_empty() && !self.sel.is_empty() {
            self.delete_selection();
        }
        if self.chain.is_none() && self.typed.is_empty() {
            let mods = ctx.input(|i| i.modifiers);
            if !mods.command && !mods.alt {
                for (tool, _, key) in Tool::BAR {
                    if ctx.input(|i| i.key_pressed(key)) {
                        self.set_tool(tool);
                    }
                }
            }
        }
    }

    fn delete_selection(&mut self) {
        let level = self.level_id();
        let commands: Vec<Command> = self
            .sel
            .iter()
            .map(|&id| Command::DeleteEntity { level, id })
            .collect();
        // Deleting a wall may take a node selected with it: delete what's
        // still there, one by one, as a batch.
        let mut ok = Vec::new();
        let mut probe = self.doc.as_ref().unwrap().plan.clone();
        for c in commands {
            if probe.apply(&c).is_ok() {
                ok.push(c);
            }
        }
        if !ok.is_empty() && self.exec(Command::Batch { commands: ok }) {
            self.sel.clear();
        }
    }

    fn apply_typed(&mut self) {
        let Some((_, last)) = self.chain else { return };
        let Some((len, ang)) = plandoc::parse_typed(&self.typed) else {
            self.note("Type a length (3600, 3.6m) or length<angle (3600<90).");
            return;
        };
        let ang = ang.unwrap_or_else(|| {
            let to = self.hover_world.unwrap_or(last + pt(1.0, 0.0));
            let a = last.angle_to(to);
            (a / 15.0).round() * 15.0
        });
        let end = argus_plan::snap::polar(last, len, ang);
        self.typed.clear();
        self.wall_to(end, false);
    }

    fn wall_to(&mut self, end: Point, closes: bool) {
        let Some((first, last)) = self.chain else {
            self.chain = Some((end, end));
            return;
        };
        let cmd = Command::AddWall {
            level: self.level_id(),
            id: None,
            a: End::At(last),
            b: End::At(end),
            thickness: self.wall_thickness,
        };
        if self.exec(cmd) {
            self.chain = if closes || end.dist(first) < 1.0 {
                None
            } else {
                Some((first, end))
            };
        }
    }

    fn snap_opts(&self) -> SnapOptions {
        let scale = self.view.map_or(0.05, |v| v.scale) as f64;
        SnapOptions {
            grid: if scale > 0.08 { 50.0 } else { 100.0 },
            radius: 10.0 / scale,
            ..Default::default()
        }
    }

    fn canvas_ui(&mut self, ui: &mut egui::Ui, canvas: Rect, cameras: &[String]) {
        let ctx = ui.ctx().clone();
        let resp = ui.interact(
            canvas,
            ui.scope_id().with("plan-canvas"),
            Sense::click_and_drag(),
        );
        let mut view = self.view.unwrap();
        // Zoom with the wheel or a pinch, about the pointer.
        if resp.hovered() || resp.contains_pointer() {
            let (scroll, zoom, pos) = ctx.input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.zoom_delta(),
                    i.pointer.hover_pos(),
                )
            });
            let f = zoom * (scroll * 0.0015).exp();
            if let Some(pos) = pos
                && (f - 1.0).abs() > 1e-4
            {
                view.zoom_at((pos.x, pos.y), f);
            }
            // Two fingers pan (and pinch zooms, above).
            if let Some(m) = ctx.input(|i| i.multi_touch()) {
                view.origin.0 += m.translation_delta.x;
                view.origin.1 += m.translation_delta.y;
            }
        }
        self.keys(&ctx);
        let pointer = resp.hover_pos().or(resp.interact_pointer_pos());
        let world = pointer.map(|p| wp(&view, p));
        self.hover_world = world;
        let opts = self.snap_opts();
        let tol = 8.0 / view.scale as f64;

        // Pan: middle or right drag always; primary with the Pan tool or
        // when only viewing.
        let calibrating = self.editing && self.calib.is_some();
        let primary_pans = !self.editing || self.tool == Tool::Pan || calibrating;
        let panning = resp.dragged_by(egui::PointerButton::Middle)
            || resp.dragged_by(egui::PointerButton::Secondary)
            || (primary_pans && resp.dragged_by(egui::PointerButton::Primary));
        if panning {
            let d = resp.drag_delta();
            view.origin.0 += d.x;
            view.origin.1 += d.y;
            self.drag = Some(Drag::Pan);
        }
        self.view = Some(view);

        // What a draw tool would do here.
        let mut hint: Option<Hint> = None;
        // A device dragged from the side panel: the canvas isn't hovered
        // (the panel row has the pointer), so follow the pointer itself.
        let drag_world = self
            .drag_device
            .as_ref()
            .and_then(|_| ctx.input(|i| i.pointer.latest_pos()))
            .filter(|p| canvas.contains(*p))
            .map(|p| wp(&view, p));
        let hint_world = if self.drag_device.is_some() {
            drag_world
        } else {
            world
        };
        let radius = self.sensor_radius();
        if self.editing && !panning && !calibrating {
            if let (Some(w), Some(l)) = (hint_world, self.level()) {
                hint = match self.tool {
                    Tool::Sensor => self
                        .drag_device
                        .clone()
                        .or_else(|| self.sensor_pick.clone())
                        .map(|d| Hint::Sensor(sensor_spot(l, w, radius), d)),
                    Tool::Wall
                    | Tool::Stairs
                    | Tool::Dimension
                    | Tool::Room
                    | Tool::Camera
                    | Tool::Scale => {
                        let from = match self.tool {
                            Tool::Wall => self.chain.map(|c| c.1),
                            Tool::Stairs => self.steps.last().copied(),
                            Tool::Dimension | Tool::Scale => self.first_click,
                            _ => None,
                        };
                        let mut o = opts;
                        if self.tool == Tool::Scale {
                            o.grid = 0.0;
                            o.angle_step = 0.0;
                        }
                        Some(Hint::Snap(snap(l, w, from, &o)))
                    }
                    Tool::Door | Tool::Window => self.opening_hint(l, w, tol),
                    _ => None,
                };
            }
        }

        if calibrating {
            if resp.clicked()
                && let Some(w) = world
            {
                self.calib_plan_click(w);
            }
        } else if self.editing && !panning {
            self.pointer_actions(&resp, world, &hint, tol, cameras);
        }
        if !resp.dragged() && matches!(self.drag, Some(Drag::Pan)) {
            self.drag = None;
        }

        // Draw.
        let view = self.view.unwrap();
        let p = ui.painter_at(canvas);
        if self.editing {
            draw_grid(&p, &view, canvas);
        }
        let floors = self.floors();
        for f in &floors {
            let (l, view) = (&f.level, f.view);
            if let Some(bg) = &l.background
                && let Some(t) = self.bgs.get(&bg.asset)
            {
                draw_background(&p, &view, bg, t);
            }
            let hover = if self.editing && self.tool == Tool::Select && self.drag.is_none() {
                world.and_then(|w| plandoc::hit(l, w, tol))
            } else {
                None
            };
            let drafted = self.doc.as_ref().map(|d| d.draft_ids()).unwrap_or_default();
            let mut hot = self.sel.clone();
            hot.extend(drafted);
            let shows = if self.editing {
                HashMap::new()
            } else {
                self.room_shows(l)
            };
            // Camera cones' blue would read as "cold" under room tints.
            let cones = self.editing || self.layer.is_none();
            draw_level(
                &p,
                &view,
                l,
                &hot,
                hover,
                self.editing,
                &shows,
                cones,
                self.labels,
            );
            self.draw_sensors(&p, &view, l, &hot, hover);
            self.draw_calib_plan(&p, &view);
        }
        if !self.editing && !floors.is_empty() {
            if floors.len() > 1 {
                for f in &floors {
                    if let Some(r) = f.rect() {
                        p.text(
                            r.min - vec2(0.0, 12.0),
                            Align2::LEFT_BOTTOM,
                            &f.level.name,
                            theme::semibold(13.0),
                            TEXT,
                        );
                    }
                }
            }
            if !self.live {
                self.draw_events(&p, &floors, canvas, pointer);
            }
            self.draw_paths(&p, &floors);
            if resp.clicked()
                && let Some(at) = resp.interact_pointer_pos()
                && !self.card_rect.is_some_and(|r| r.contains(at))
                && !self.tap_path(at)
            {
                self.map_tap(&floors, at);
            }
            self.draw_card(&p, canvas);
            if canvas.width() < 640.0 {
                self.labels_pill(ui, &p, canvas);
            }
        } else {
            self.card_rect = None;
        }
        if let Some(Drag::Box { start }) = &self.drag
            && let Some(cur) = pointer
        {
            let r = Rect::from_two_pos(*start, cur);
            p.rect_filled(r, CornerRadius::ZERO, ACCENT.gamma_multiply(0.08));
            p.rect_stroke(
                r,
                CornerRadius::ZERO,
                Stroke::new(1.0, ACCENT),
                StrokeKind::Inside,
            );
        }
        self.draw_hint(&p, &view, &hint, pointer);
        if self.editing {
            ctx.set_cursor_icon(match self.tool {
                Tool::Pan => egui::CursorIcon::Grab,
                Tool::Select => egui::CursorIcon::Default,
                _ => egui::CursorIcon::Crosshair,
            });
        }
    }

    /// On a phone the bar is full, so one pill in the map's top right corner
    /// cycles names, names with areas, and neither.
    fn labels_pill(&mut self, ui: &mut egui::Ui, p: &egui::Painter, canvas: Rect) {
        let (label, on) = match (self.labels.names, self.labels.areas) {
            (true, false) => ("Names", true),
            (true, true) => ("Names, m²", true),
            (false, true) => ("m²", true),
            (false, false) => ("Labels", false),
        };
        let g = p.layout_no_wrap(label.into(), theme::regular(12.5), TEXT);
        let size = vec2(g.size().x + 22.0, 26.0);
        let r = Rect::from_min_size(
            pos2(canvas.right() - 12.0 - size.x, canvas.top() + 10.0),
            size,
        );
        let id = ui.scope_id().with("labels");
        if draw_pill(ui, p, r, label, on, id).clicked() {
            (self.labels.names, self.labels.areas) = match (self.labels.names, self.labels.areas) {
                (true, false) => (true, true),
                (_, true) => (false, false),
                (false, false) => (true, false),
            };
            self.labels.store();
        }
    }

    /// Event markers around each camera, newest nearest, tinted by label
    /// and fading with age; a legend; a hint under the pointer.
    fn draw_events(
        &mut self,
        p: &egui::Painter,
        floors: &[Floor],
        canvas: Rect,
        pointer: Option<Pos2>,
    ) {
        self.markers.clear();
        let now = super::now_us() as f64 / 1000.0;
        let window = WINDOWS[self.window].1;
        let mut counts: Vec<(String, usize)> = Vec::new();
        let cameras = || {
            floors
                .iter()
                .flat_map(|f| f.level.cameras.iter().map(|c| (c, sp(&f.view, c.at))))
        };
        for (c, at) in cameras() {
            let mut idx: Vec<usize> = (0..self.events.len())
                .filter(|&i| self.events[i].camera == c.camera)
                .collect();
            idx.sort_by_key(|&i| std::cmp::Reverse(self.events[i].start_ms));
            const MAX: usize = 24;
            for (k, &i) in idx.iter().take(MAX).enumerate() {
                let e = &self.events[i];
                let (dx, dy) = plandoc::marker_offset(k, c.heading, c.fov);
                let m = at + vec2(dx, dy);
                let a = plandoc::marker_alpha(now, e.start_ms as f64, window);
                p.circle_filled(m, 5.5, BG);
                p.circle_filled(m, 4.5, label_color(&e.label).gamma_multiply(a));
                self.markers.push((m, i));
            }
            if idx.len() > MAX {
                let (dx, dy) = plandoc::marker_offset(MAX, c.heading, c.fov);
                p.text(
                    at + vec2(dx, dy),
                    Align2::CENTER_CENTER,
                    format!("+{}", idx.len() - MAX),
                    theme::mono(10.0),
                    TEXT_2,
                );
            }
            for &i in &idx {
                let label = &self.events[i].label;
                match counts.iter_mut().find(|(l, _)| l == label) {
                    Some(c) => c.1 += 1,
                    None => counts.push((label.clone(), 1)),
                }
            }
        }
        // Legend, bottom left.
        counts.sort();
        let mut y = canvas.bottom() - 18.0;
        let x = canvas.left() + 16.0;
        let total: usize = counts.iter().map(|c| c.1).sum();
        let head = if total == 0 {
            format!("No events in the last {}", WINDOWS[self.window].0)
        } else {
            format!("{total} events · last {}", WINDOWS[self.window].0)
        };
        for (label, n) in counts.iter().rev() {
            p.circle_filled(pos2(x + 4.0, y), 4.0, label_color(label));
            p.text(
                pos2(x + 14.0, y),
                Align2::LEFT_CENTER,
                format!("{label} {n}"),
                theme::regular(12.0),
                TEXT_2,
            );
            y -= 18.0;
        }
        p.text(
            pos2(x, y),
            Align2::LEFT_CENTER,
            head,
            theme::regular(12.0),
            TEXT_3,
        );
        // Hint under the pointer.
        let Some(ptr) = pointer else { return };
        let hit = self
            .markers
            .iter()
            .filter(|(m, _)| m.distance(ptr) < 8.0)
            .min_by(|a, b| a.0.distance(ptr).total_cmp(&b.0.distance(ptr)));
        let text = if let Some((_, i)) = hit {
            let e = &self.events[*i];
            let (hms, _) = local_hms(e.start_ms as f64);
            let line = format!(
                "{} · {} · {hms} ({}) · tap to replay",
                e.label,
                e.camera,
                crate::ago(now, e.start_ms as f64)
            );
            Some(match &e.summary {
                Some(s) => format!("{s}\n{line}"),
                None => line,
            })
        } else {
            cameras()
                .find(|(_, at)| at.distance(ptr) < 14.0)
                .map(|(c, _)| format!("{} · tap for live view", c.camera))
        };
        if let Some(t) = text {
            p.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            let g = p.layout(t, theme::regular(12.0), TEXT, 380.0);
            let mut r = Rect::from_min_size(ptr + vec2(14.0, 12.0), g.size() + vec2(16.0, 10.0));
            if r.right() > canvas.right() - 4.0 {
                r = r.translate(vec2(-(r.width() + 28.0), 0.0));
            }
            if r.bottom() > canvas.bottom() - 4.0 {
                r = r.translate(vec2(0.0, -(r.height() + 24.0)));
            }
            p.rect_filled(r, CornerRadius::same(6), SURFACE);
            p.rect_stroke(
                r,
                CornerRadius::same(6),
                Stroke::new(1.0, LINE),
                StrokeKind::Inside,
            );
            p.galley(r.min + vec2(8.0, 5.0), g, TEXT);
        }
    }

    /// A tap on the map: an event marker opens replay there, a camera its
    /// live view.
    fn map_tap(&mut self, floors: &[Floor], at: Pos2) {
        // Fingers are blunt: a little more slack than the mouse hint.
        let marker = self
            .markers
            .iter()
            .filter(|(m, _)| m.distance(at) < 11.0)
            .min_by(|a, b| a.0.distance(at).total_cmp(&b.0.distance(at)));
        if let Some((_, i)) = marker {
            let e = &self.events[*i];
            self.action = Some(MapAction::Replay {
                camera: e.camera.clone(),
                t_ms: e.start_ms as f64,
            });
            return;
        }
        // The floor tapped, or the nearest.
        let away = |f: &&Floor| f.rect().map_or(f32::INFINITY, |r| r.distance_to_pos(at));
        let Some(Floor { level: l, view, .. }) =
            floors.iter().min_by(|a, b| away(a).total_cmp(&away(b)))
        else {
            return;
        };
        if let Some(c) = l
            .cameras
            .iter()
            .filter(|c| sp(view, c.at).distance(at) < 18.0)
            .min_by(|a, b| {
                sp(view, a.at)
                    .distance(at)
                    .total_cmp(&sp(view, b.at).distance(at))
            })
        {
            self.action = Some(MapAction::Live(c.camera.clone()));
            return;
        }
        // A sensor, or a room showing a reading: its card.
        if let Some(s) = l
            .sensors
            .iter()
            .filter(|s| sp(view, s.at).distance(at) < 16.0)
            .min_by(|a, b| {
                sp(view, a.at)
                    .distance(at)
                    .total_cmp(&sp(view, b.at).distance(at))
            })
        {
            self.card = Some(Card {
                ieee: s.device.clone(),
                room: l.room_at(s.at).map(|r| r.id),
            });
            return;
        }
        if let (Some(layer), Some(list)) = (self.layer, &self.sensors)
            && let Some(room) = l.room_at(wp(view, at))
            && let Some(s) = l.sensors.iter().find(|s| {
                l.room_at(s.at).is_some_and(|r| r.id == room.id)
                    && list.get(&s.device).is_some_and(|d| d.can(layer.kind()))
            })
        {
            self.card = Some(Card {
                ieee: s.device.clone(),
                room: Some(room.id),
            });
            return;
        }
        self.card = None;
        // Stairs go to the floor they lead to.
        let to = l.stairs.iter().find(|s| s.holds(wp(view, at)));
        if let Some(to) = to.and_then(|s| s.to) {
            self.fit_floor(to);
        }
    }

    /// Without a choice by hand, the map shows temperatures once any
    /// thermometer is placed.
    fn auto_layer(&mut self) {
        if self.layer_chosen {
            return;
        }
        self.layer = self.placed_can("temperature").then_some(Layer::Temperature);
    }

    /// Whether any placed device can report `kind`.
    fn placed_can(&self, kind: &str) -> bool {
        let (Some(d), Some(list)) = (&self.doc, &self.sensors) else {
            return false;
        };
        d.plan.levels.iter().any(|l| {
            l.sensors
                .iter()
                .any(|s| list.get(&s.device).is_some_and(|x| x.can(kind)))
        })
    }

    fn has_sensor_layers(&self) -> bool {
        self.placed_can("temperature") || self.placed_can("humidity")
    }

    /// How far (mm) from a wall a sensor snaps onto its face.
    fn sensor_radius(&self) -> f64 {
        let scale = self.view.map_or(0.05, |v| v.scale) as f64;
        (16.0 / scale).clamp(150.0, 600.0)
    }

    /// Places `device` at `at` (already snapped) and picks the next one.
    fn place_sensor(&mut self, device: String, at: Point) {
        let Some(id) = self.doc.as_ref().map(|d| Id(d.plan.next_id)) else {
            return;
        };
        let level = self.level_id();
        if self.exec(Command::PlaceSensor {
            level,
            id: Some(id),
            device,
            at,
            label: None,
        }) {
            self.sel = vec![id];
            self.sensor_pick = self.next_unplaced();
        }
    }

    /// The first device not on the plan yet.
    fn next_unplaced(&self) -> Option<String> {
        let (d, list) = (self.doc.as_ref()?, self.sensors.as_ref()?);
        sensormap::unplaced(&d.plan, list)
            .first()
            .map(|s| s.ieee.clone())
    }

    /// How each room with a sensor is labelled on the current layer.
    fn room_shows(&self, l: &Level) -> HashMap<Id, RoomShow> {
        let (Some(list), Some(layer)) = (&self.sensors, self.layer) else {
            return HashMap::new();
        };
        let now = self.server_now();
        let band = list.band;
        sensormap::room_readings(l, list, layer)
            .into_iter()
            .map(|(id, rr)| {
                let show = match (rr.status, rr.value) {
                    (Freshness::Fresh, Some(v)) => RoomShow {
                        tint: (layer == Layer::Temperature)
                            .then(|| band.tint(v))
                            .flatten()
                            .map(tint_color),
                        main: layer.fmt(v),
                        main_col: TEXT,
                        sub: rr
                            .second
                            .map(|s| match layer {
                                Layer::Temperature => format!("{s:.0}% RH"),
                                Layer::Humidity => sensormap::fmt_temp(s),
                            })
                            .unwrap_or_default(),
                        sub_col: TEXT_3,
                    },
                    (Freshness::Stale, Some(v)) => RoomShow {
                        tint: None,
                        main: layer.fmt(v),
                        main_col: TEXT_3,
                        sub: rr
                            .updated_ms
                            .map(|t| crate::ago(now, t as f64))
                            .unwrap_or_default(),
                        sub_col: TEXT_3,
                    },
                    (Freshness::Offline, _) => RoomShow {
                        tint: None,
                        main: "—".into(),
                        main_col: TEXT_3,
                        sub: "offline".into(),
                        sub_col: ALERT,
                    },
                    _ => RoomShow {
                        tint: None,
                        main: "—".into(),
                        main_col: TEXT_3,
                        sub: "no reading yet".into(),
                        sub_col: TEXT_3,
                    },
                };
                (id, show)
            })
            .collect()
    }

    /// Sensor markers: a ring where each device is, white when fresh,
    /// dashed grey when stale, red when offline. Editing names them; the
    /// map labels outdoor ones with their reading and others (doors,
    /// motion, plugs) with their state.
    fn draw_sensors(
        &self,
        p: &egui::Painter,
        view: &View,
        l: &Level,
        hot: &[Id],
        hover: Option<Id>,
    ) {
        for s in &l.sensors {
            let info = self.sensors.as_ref().and_then(|x| x.get(&s.device));
            let status = info.map_or(Freshness::Unknown, |i| i.status);
            let lit = hot.contains(&s.id) || hover == Some(s.id);
            let col = if lit {
                ACCENT
            } else {
                match status {
                    Freshness::Fresh => TEXT,
                    Freshness::Offline => ALERT,
                    _ => TEXT_3,
                }
            };
            let at = sp(view, s.at);
            draw_sensor_mark(p, at, col, status == Freshness::Stale && !lit);
            // Labels go towards the middle of the room, away from its wall.
            let room = l.room_at(s.at);
            let (off, align) = match room {
                Some(r) if s.at.x > r.at.x => (vec2(-11.0, 0.0), Align2::RIGHT_CENTER),
                _ => (vec2(11.0, 0.0), Align2::LEFT_CENTER),
            };
            let name = s
                .label
                .clone()
                .or_else(|| info.map(|i| i.name.clone()))
                .unwrap_or_else(|| s.device.clone());
            if self.editing {
                p.text(at + off, align, name, theme::mono(10.5), TEXT_2);
                continue;
            }
            let Some(info) = info else { continue };
            let outdoor = room.is_none();
            let reading = info.reading.as_ref();
            let climate = match self.layer {
                Some(layer) => reading
                    .and_then(|r| r.get(layer.kind()))
                    .map(|v| layer.fmt(v)),
                None => None,
            };
            if outdoor && let Some(v) = climate {
                let vcol = if status == Freshness::Fresh {
                    TEXT
                } else {
                    TEXT_3
                };
                p.text(
                    at + vec2(12.0, -2.0),
                    Align2::LEFT_BOTTOM,
                    name,
                    theme::semibold(12.0),
                    TEXT_2,
                );
                p.text(
                    at + vec2(12.0, 0.0),
                    Align2::LEFT_TOP,
                    v,
                    theme::mono(16.0),
                    vcol,
                );
            } else if status == Freshness::Offline && climate.is_none() {
                p.text(at + off, align, "offline", theme::mono(10.5), ALERT);
            } else if let Some(word) = info.state_word() {
                let wcol = if word == "leak" || word == "open" {
                    TEXT
                } else {
                    TEXT_2
                };
                p.text(at + off, align, word, theme::mono(10.5), wcol);
            }
        }
    }

    /// The reading card for a tapped room or sensor, bottom right.
    fn draw_card(&mut self, p: &egui::Painter, canvas: Rect) {
        self.card_rect = None;
        let Some(card) = self.card.clone() else {
            return;
        };
        let Some(s) = self
            .sensors
            .as_ref()
            .and_then(|x| x.get(&card.ieee))
            .cloned()
        else {
            return;
        };
        // The floor the sensor is on.
        let on = |l: &&&Level| l.sensors.iter().any(|x| x.device == s.ieee);
        let Some(l) = self
            .shown_levels()
            .iter()
            .find(on)
            .map(|l| (*l).clone())
            .or_else(|| self.level().cloned())
        else {
            return;
        };
        let band = self.sensors.as_ref().map(|x| x.band).unwrap_or_default();
        let place = l.sensors.iter().find(|x| x.device == s.ieee);
        let room = card.room.and_then(|id| l.room(id));
        let title = room
            .map(|r| r.name.clone())
            .or_else(|| place.and_then(|x| x.label.clone()))
            .unwrap_or_else(|| s.name.clone());
        let others = room.map_or(0, |r| {
            l.sensors
                .iter()
                .filter(|x| x.device != s.ieee && l.room_at(x.at).is_some_and(|y| y.id == r.id))
                .count()
        });
        let kind = match self.layer {
            Some(layer) if s.can(layer.kind()) => layer.kind(),
            _ if s.can("temperature") => "temperature",
            _ if s.can("humidity") => "humidity",
            _ => "",
        };
        if !kind.is_empty() {
            let ctx = p.ctx().clone();
            self.fetch_history(&ctx, &s.ieee, kind);
        }
        let now = self.server_now();
        let w = 330.0_f32.min(canvas.width() - 24.0);
        let h = if kind.is_empty() { 150.0 } else { 292.0 };
        let r = Rect::from_min_size(
            pos2(canvas.right() - w - 16.0, canvas.bottom() - h - 16.0),
            vec2(w, h),
        );
        self.card_rect = Some(r);
        p.rect_filled(r, CornerRadius::same(10), BG);
        p.rect_stroke(
            r,
            CornerRadius::same(10),
            Stroke::new(1.0, LINE),
            StrokeKind::Inside,
        );
        let x = r.left() + 18.0;
        let right = r.right() - 18.0;
        p.text(
            pos2(x, r.top() + 18.0),
            Align2::LEFT_TOP,
            &title,
            theme::semibold(13.5),
            TEXT,
        );
        let mut sub = format!("{} · {}", s.name, s.model_line());
        if others > 0 {
            sub = format!("{sub} · +{others} more here");
        }
        let g = p.layout(sub, theme::regular(12.0), TEXT_3, w - 36.0);
        p.galley(pos2(x, r.top() + 40.0), g, TEXT_3);
        let fresh = s.status == Freshness::Fresh;
        let reading = s.reading.clone().unwrap_or_default();
        let top = r.top() + 66.0;
        if !kind.is_empty() {
            let big = reading.get(kind).map_or("—".to_string(), |v| match kind {
                "temperature" => sensormap::fmt_temp(v),
                _ => format!("{v:.0}%"),
            });
            p.text(
                pos2(x, top),
                Align2::LEFT_TOP,
                big,
                theme::mono(34.0),
                if fresh { TEXT } else { TEXT_3 },
            );
            let mut y = top + 4.0;
            for (k, v) in [
                (
                    "humidity",
                    reading
                        .humidity
                        .filter(|_| kind != "humidity")
                        .map(|v| format!("{v:.0}%")),
                ),
                (
                    "temperature",
                    reading
                        .temperature
                        .filter(|_| kind != "temperature")
                        .map(sensormap::fmt_temp),
                ),
                ("pressure", reading.pressure.map(|v| format!("{v:.0} hPa"))),
                ("battery", reading.battery.map(|v| format!("{v:.0}%"))),
            ] {
                let Some(v) = v else { continue };
                p.text(
                    pos2(x + 140.0, y),
                    Align2::LEFT_TOP,
                    k,
                    theme::mono(11.0),
                    TEXT_3,
                );
                p.text(
                    pos2(right, y),
                    Align2::RIGHT_TOP,
                    v,
                    theme::mono(11.0),
                    TEXT_2,
                );
                y += 17.0;
            }
            // The last 24 hours.
            let g = Rect::from_min_max(pos2(x, top + 84.0), pos2(right, top + 164.0));
            let pts = self
                .history
                .as_ref()
                .filter(|h| h.0 == s.ieee && h.1 == kind)
                .map(|h| h.2.clone())
                .unwrap_or_default();
            p.hline(g.x_range(), g.bottom() + 0.5, Stroke::new(1.0, LINE));
            let from = now - 86_400_000.0;
            if pts.len() >= 2 {
                let lo = pts.iter().map(|q| q.1).fold(f64::INFINITY, f64::min);
                let hi = pts.iter().map(|q| q.1).fold(f64::NEG_INFINITY, f64::max);
                let span = (hi - lo).max(1.0);
                let (lo_v, hi_v) = (lo - span * 0.15, hi + span * 0.15);
                let to_screen = |t: i64, v: f64| {
                    let fx = ((t as f64 - from) / 86_400_000.0).clamp(0.0, 1.0) as f32;
                    let fy = ((v - lo_v) / (hi_v - lo_v)) as f32;
                    pos2(g.left() + fx * g.width(), g.bottom() - fy * g.height())
                };
                if kind == "temperature" && band.warm_above > lo_v && band.warm_above < hi_v {
                    let y = to_screen(0, band.warm_above).y;
                    p.add(Shape::dashed_line(
                        &[pos2(g.left(), y), pos2(g.right(), y)],
                        Stroke::new(1.0, LINE),
                        2.0,
                        3.0,
                    ));
                    p.text(
                        pos2(g.right(), y - 3.0),
                        Align2::RIGHT_BOTTOM,
                        sensormap::fmt_temp(band.warm_above),
                        theme::mono(10.0),
                        TEXT_3,
                    );
                }
                // Steps: a value holds until the next one.
                let mut line: Vec<Pos2> = Vec::new();
                for (i, q) in pts.iter().enumerate() {
                    let at = to_screen(q.0, q.1);
                    if i > 0 {
                        line.push(pos2(at.x, line.last().unwrap().y));
                    }
                    line.push(at);
                }
                line.push(pos2(g.right(), line.last().unwrap().y));
                p.add(Shape::line(line.clone(), Stroke::new(1.5, TEXT_2)));
                p.circle_filled(*line.last().unwrap(), 3.0, TEXT);
                let fmt = |v: f64| match kind {
                    "temperature" => sensormap::fmt_temp(v),
                    _ => format!("{v:.0}%"),
                };
                p.text(
                    pos2(x, g.top() - 6.0),
                    Align2::LEFT_BOTTOM,
                    format!("24 h · low {} · high {}", fmt(lo), fmt(hi)),
                    theme::mono(11.0),
                    TEXT_3,
                );
            } else {
                p.text(
                    g.center(),
                    Align2::CENTER_CENTER,
                    "no history yet",
                    theme::mono(11.0),
                    TEXT_3,
                );
            }
            p.text(
                pos2(g.left(), g.bottom() + 6.0),
                Align2::LEFT_TOP,
                "24 h ago",
                theme::mono(10.0),
                TEXT_3,
            );
            p.text(
                pos2(g.right(), g.bottom() + 6.0),
                Align2::RIGHT_TOP,
                "now",
                theme::mono(10.0),
                TEXT_3,
            );
        } else {
            let g = p.layout(s.summary(), theme::mono(13.0), TEXT, w - 36.0);
            p.galley(pos2(x, top), g, TEXT);
        }
        let (foot, fcol) = match (s.status, s.updated_ms) {
            (Freshness::Offline, _) => ("offline".to_string(), ALERT),
            (_, Some(t)) => (format!("updated {}", crate::ago(now, t as f64)), TEXT_3),
            _ => ("no reading yet".to_string(), TEXT_3),
        };
        p.text(
            pos2(x, r.bottom() - 16.0),
            Align2::LEFT_BOTTOM,
            foot,
            theme::mono(11.0),
            fcol,
        );
    }

    /// The Sensor tool's side panel: devices to place, and those placed.
    fn sensor_tool_props(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Sensor");
        self.sensor_rows.clear();
        let Some(list) = self.sensors.clone() else {
            hint(
                ui,
                if self.no_sensors {
                    "This server has no Zigbee network ([zigbee] in argus.toml)."
                } else {
                    "Loading devices…"
                },
            );
            return;
        };
        hint(
            ui,
            "Drag a device onto the plan, or pick one and click. It snaps to a wall face when it's close to one.",
        );
        let plan = self
            .doc
            .as_ref()
            .map(|d| d.plan.clone())
            .unwrap_or_default();
        let unplaced: Vec<sensormap::Sensor> = sensormap::unplaced(&plan, &list)
            .into_iter()
            .cloned()
            .collect();
        if self
            .sensor_pick
            .as_ref()
            .is_none_or(|p| !unplaced.iter().any(|s| &s.ieee == p))
        {
            self.sensor_pick = unplaced.first().map(|s| s.ieee.clone());
        }
        ui.add_space(4.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.label(
                egui::RichText::new(format!("Not on the plan · {}", unplaced.len()))
                    .font(theme::semibold(12.5))
                    .color(TEXT),
            );
            if unplaced.is_empty() {
                hint(
                    ui,
                    "Every device is placed. Pair more from the Zigbee panel.",
                );
            }
            for s in &unplaced {
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(w, 58.0), Sense::click_and_drag());
                let p = ui.painter();
                let picked = self.sensor_pick.as_deref() == Some(s.ieee.as_str());
                let dragging = self.drag_device.as_deref() == Some(s.ieee.as_str());
                if picked || resp.hovered() {
                    p.rect_filled(rect, CornerRadius::same(8), SURFACE);
                }
                p.rect_stroke(
                    rect,
                    CornerRadius::same(8),
                    Stroke::new(1.0, if picked { ACCENT } else { LINE }),
                    StrokeKind::Inside,
                );
                // A drag handle.
                for dy in [-6.0, 0.0, 6.0] {
                    for dx in [0.0, 5.0] {
                        p.circle_filled(
                            pos2(rect.left() + 12.0 + dx, rect.center().y + dy),
                            1.3,
                            TEXT_3,
                        );
                    }
                }
                let tx = rect.left() + 28.0;
                let ncol = if dragging { TEXT_3 } else { TEXT };
                p.text(
                    pos2(tx, rect.top() + 8.0),
                    Align2::LEFT_TOP,
                    &s.name,
                    theme::regular(13.0),
                    ncol,
                );
                p.text(
                    pos2(tx, rect.top() + 25.0),
                    Align2::LEFT_TOP,
                    s.model_line(),
                    theme::regular(11.5),
                    TEXT_3,
                );
                let sum = s.summary();
                let g = p.layout_job(one_line(
                    if sum.is_empty() {
                        "no reading yet".into()
                    } else {
                        sum
                    },
                    theme::mono(10.5),
                    TEXT_2,
                    rect.right() - tx - 8.0,
                ));
                p.galley(pos2(tx, rect.top() + 41.0), g, TEXT_2);
                self.sensor_rows.push((
                    s.name.clone(),
                    [rect.min.x, rect.min.y, rect.width(), rect.height()],
                ));
                if resp.drag_started() {
                    self.drag_device = Some(s.ieee.clone());
                    self.sensor_pick = Some(s.ieee.clone());
                } else if resp.clicked() {
                    self.sensor_pick = Some(s.ieee.clone());
                }
                if resp.hovered() && self.drag_device.is_none() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                }
            }
            ui.add_space(8.0);
            let placed: Vec<(Id, Id, String, String, String)> = plan
                .levels
                .iter()
                .flat_map(|l| {
                    l.sensors.iter().map(|s| {
                        let info = list.get(&s.device);
                        let name = s
                            .label
                            .clone()
                            .or_else(|| info.map(|i| i.name.clone()))
                            .unwrap_or_else(|| s.device.clone());
                        let room = l.room_at(s.at).map_or("Outside".into(), |r| r.name.clone());
                        let val = match info {
                            Some(i) if i.status == Freshness::Offline => "offline".into(),
                            Some(i) => i
                                .reading
                                .as_ref()
                                .and_then(|r| r.temperature)
                                .map(sensormap::fmt_temp)
                                .or_else(|| i.state_word().map(String::from))
                                .unwrap_or_default(),
                            None => "not paired".into(),
                        };
                        (l.id, s.id, name, room, val)
                    })
                })
                .collect();
            ui.label(
                egui::RichText::new(format!("On the plan · {}", placed.len()))
                    .font(theme::semibold(12.5))
                    .color(TEXT),
            );
            for (lid, sid, name, room, val) in placed {
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(w, 26.0), Sense::click());
                let p = ui.painter();
                if resp.hovered() {
                    p.rect_filled(rect, CornerRadius::same(6), SURFACE);
                }
                p.text(
                    pos2(rect.left() + 4.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    &name,
                    theme::regular(12.5),
                    TEXT,
                );
                p.text(
                    pos2(rect.left() + w * 0.55, rect.center().y),
                    Align2::LEFT_CENTER,
                    &room,
                    theme::regular(11.5),
                    TEXT_3,
                );
                let vcol = if val == "offline" { ALERT } else { TEXT_2 };
                p.text(
                    pos2(rect.right() - 4.0, rect.center().y),
                    Align2::RIGHT_CENTER,
                    &val,
                    theme::mono(10.5),
                    vcol,
                );
                if resp.clicked() {
                    self.level = Some(lid);
                    self.set_tool(Tool::Select);
                    self.sel = vec![sid];
                }
            }
        });
    }

    fn opening_hint(&self, l: &Level, w: Point, tol: f64) -> Option<Hint> {
        let width = if self.tool == Tool::Door {
            self.door_width
        } else {
            self.window_width
        };
        let (wall, a, b, _) = l
            .walls
            .iter()
            .filter_map(|x| {
                let (a, b) = l.wall_ends(x)?;
                let d = argus_plan::geom::project(w, a, b).2;
                (d <= x.thickness / 2.0 + tol * 2.0).then_some((x.id, a, b, d))
            })
            .min_by(|x, y| x.3.total_cmp(&y.3))?;
        let len = a.dist(b);
        if len < width {
            return None;
        }
        let (t, _, _) = argus_plan::geom::project(w, a, b);
        let offset = ((t * len / 50.0).round() * 50.0).clamp(width / 2.0, len - width / 2.0);
        let u = b - a;
        let cross = u.x * (w.y - a.y) - u.y * (w.x - a.x);
        Some(Hint::Opening {
            wall,
            offset,
            side: if cross >= 0.0 {
                Side::Left
            } else {
                Side::Right
            },
        })
    }

    fn pointer_actions(
        &mut self,
        resp: &egui::Response,
        world: Option<Point>,
        hint: &Option<Hint>,
        tol: f64,
        cameras: &[String],
    ) {
        let ctx = resp.ctx.clone();
        let shift = ctx.input(|i| i.modifiers.shift);
        let snapped = match hint {
            Some(Hint::Snap(s)) => Some(*s),
            _ => None,
        };
        let level = self.level_id();
        match self.tool {
            Tool::Wall => {
                if resp.secondary_clicked() || resp.double_clicked() {
                    self.chain = None;
                } else if resp.clicked()
                    && let Some(s) = snapped
                {
                    let closes = self.chain.is_some_and(|(first, _)| {
                        matches!(s.kind, SnapKind::Node { .. }) && s.at.dist(first) < 1.0
                    });
                    self.wall_to(s.at, closes);
                }
            }
            Tool::Stairs => {
                if resp.secondary_clicked() {
                    self.finish_stairs();
                } else if resp.clicked()
                    && let Some(s) = snapped
                {
                    // As close as a finger or a double click lands.
                    let near = (tol * 1.5).max(100.0);
                    match self.steps.last() {
                        // The last point again: done.
                        Some(q) if q.dist(world.unwrap_or(s.at)) < near => self.finish_stairs(),
                        _ => self.steps.push(s.at),
                    }
                }
            }
            Tool::Door | Tool::Window => {
                if resp.clicked()
                    && let Some(Hint::Opening { wall, offset, side }) = hint
                {
                    let door = self.tool == Tool::Door;
                    self.exec(Command::AddOpening {
                        level,
                        id: None,
                        wall: *wall,
                        kind: if door {
                            OpeningKind::Door
                        } else {
                            OpeningKind::Window
                        },
                        offset: *offset,
                        width: if door {
                            self.door_width
                        } else {
                            self.window_width
                        },
                        swing: door.then_some(Swing {
                            hinge: Hinge::Start,
                            side: *side,
                        }),
                    });
                }
            }
            Tool::Room => {
                if resp.clicked()
                    && let Some(s) = snapped
                {
                    let id = Id(self.doc.as_ref().unwrap().plan.next_id);
                    let n = self.level().map_or(0, |l| l.rooms.len()) + 1;
                    if self.exec(Command::AddRoom {
                        level,
                        id: Some(id),
                        name: format!("Room {n}"),
                        at: s.at,
                        polygon: None,
                    }) {
                        self.sel = vec![id];
                        self.focus_name = true;
                        self.set_tool(Tool::Select);
                    }
                }
            }
            Tool::Dimension => {
                if resp.clicked()
                    && let Some(s) = snapped
                {
                    match self.first_click.take() {
                        None => self.first_click = Some(s.at),
                        Some(a) if a.dist(s.at) > 1.0 => {
                            self.exec(Command::AddDimension {
                                level,
                                id: None,
                                a,
                                b: s.at,
                                offset: 600.0,
                            });
                        }
                        _ => {}
                    }
                }
            }
            Tool::Scale => {
                if resp.clicked()
                    && let Some(s) = snapped
                {
                    match (self.first_click, self.scale_to) {
                        (Some(a), None) if a.dist(s.at) > 1.0 => {
                            self.scale_to = Some(s.at);
                            self.scale_input.clear();
                            self.focus_name = true;
                        }
                        _ => {
                            self.first_click = Some(s.at);
                            self.scale_to = None;
                        }
                    }
                }
            }
            Tool::Camera => {
                if resp.drag_started_by(egui::PointerButton::Primary)
                    && let Some(s) = snapped
                {
                    // Where the button went down, not where the drag was noticed.
                    let at = ctx
                        .input(|i| i.pointer.press_origin())
                        .zip(self.view)
                        .zip(self.level())
                        .map(|((o, v), l)| snap(l, wp(&v, o), None, &self.snap_opts()).at)
                        .unwrap_or(s.at);
                    self.drag = Some(Drag::PlaceCamera { at });
                }
                let click_place = resp
                    .clicked()
                    .then_some(snapped)
                    .flatten()
                    .map(|s| (s.at, 90.0));
                let drag_place = match (&self.drag, resp.drag_stopped()) {
                    (Some(Drag::PlaceCamera { at }), true) => {
                        let to = world.unwrap_or(*at + pt(0.0, 1.0));
                        let h = if to.dist(*at) > 300.0 {
                            (at.angle_to(to) / 5.0).round() * 5.0
                        } else {
                            90.0
                        };
                        Some((*at, argus_plan::geom::norm_deg(h)))
                    }
                    _ => None,
                };
                if let Some((at, heading)) = click_place.or(drag_place) {
                    self.drag = None;
                    let name = if self.camera_pick.is_empty() {
                        "camera".to_string()
                    } else {
                        self.camera_pick.clone()
                    };
                    let id = Id(self.doc.as_ref().unwrap().plan.next_id);
                    if self.exec(Command::PlaceCamera {
                        level,
                        id: Some(id),
                        camera: name,
                        at,
                        heading,
                        fov: 90.0,
                        range: 10000.0,
                        mount_height: 2400.0,
                    }) {
                        self.sel = vec![id];
                        // Next one not yet on the plan.
                        let placed: Vec<String> = self
                            .doc
                            .as_ref()
                            .unwrap()
                            .plan
                            .levels
                            .iter()
                            .flat_map(|l| l.cameras.iter().map(|c| c.camera.clone()))
                            .collect();
                        if let Some(next) = cameras.iter().find(|c| !placed.contains(c)) {
                            self.camera_pick = next.clone();
                        }
                    }
                }
            }
            Tool::Sensor => {
                if resp.clicked()
                    && self.drag_device.is_none()
                    && let Some(Hint::Sensor(spot, dev)) = hint
                {
                    self.place_sensor(dev.clone(), spot.at);
                }
            }
            Tool::Select => self.select_actions(resp, world, tol, shift),
            Tool::Pan => {}
        }
    }

    fn select_actions(
        &mut self,
        resp: &egui::Response,
        world: Option<Point>,
        tol: f64,
        shift: bool,
    ) {
        let Some(w) = world else { return };
        let level = self.level_id();
        let Some(l) = self.doc.as_ref().and_then(|d| d.plan.level(level)).cloned() else {
            return;
        };
        let view = self.view.unwrap();
        if resp.clicked() {
            match plandoc::hit(&l, w, tol) {
                Some(id) if shift => {
                    if let Some(i) = self.sel.iter().position(|x| *x == id) {
                        self.sel.remove(i);
                    } else {
                        self.sel.push(id);
                    }
                }
                Some(id) => self.sel = vec![id],
                None if !shift => self.sel.clear(),
                None => {}
            }
            self.edit = None;
        }
        if resp.drag_started_by(egui::PointerButton::Primary) {
            let origin = resp
                .ctx
                .input(|i| i.pointer.press_origin())
                .or(resp.interact_pointer_pos());
            let press = origin.map(|p| wp(&view, p)).unwrap_or(w);
            // A point of selected stairs.
            let step = self.sel.iter().find_map(|id| {
                let s = l.stair(*id)?;
                let i = (0..s.path.len())
                    .find(|&i| sp(&view, s.path[i]).distance(sp(&view, press)) < 10.0)?;
                Some(Drag::Step { stairs: s.id, i })
            });
            // The heading handle of a selected camera.
            let handle = self.sel.iter().find_map(|id| {
                let c = l.camera(*id)?;
                let hp = sp(&view, c.at) + heading_vec(c.heading) * 34.0;
                (hp.distance(sp(&view, press)) < 10.0).then_some(c.id)
            });
            self.drag = Some(if let Some(step) = step {
                step
            } else if let Some(camera) = handle {
                Drag::Heading { camera }
            } else {
                match plandoc::hit(&l, press, tol) {
                    Some(id) => {
                        if !self.sel.contains(&id) {
                            self.sel = vec![id];
                        }
                        let node = (self.sel.len() == 1 && l.node(id).is_some()).then_some(id);
                        Drag::Move {
                            from: press,
                            ids: self.sel.clone(),
                            node,
                        }
                    }
                    None => Drag::Box {
                        start: origin.unwrap_or_default(),
                    },
                }
            });
        }
        let plan = &self.doc.as_ref().unwrap().plan;
        // Live preview while dragging, committed on release.
        let pending: Option<Command> = match &self.drag {
            Some(Drag::Move { from, ids, node }) => match node {
                Some(n) => {
                    // Snap, ignoring the node being moved.
                    let mut tmp = l.clone();
                    tmp.walls.retain(|x| x.a != *n && x.b != *n);
                    tmp.nodes.retain(|x| x.id != *n);
                    let s = snap(&tmp, w, None, &self.snap_opts());
                    Some(Command::MoveNode {
                        level,
                        node: *n,
                        to: s.at,
                    })
                }
                None => match (ids.as_slice(), ids.first().and_then(|i| l.sensor(*i))) {
                    // One sensor: it snaps to wall faces as when placed.
                    ([_], Some(s)) => {
                        let mut s = s.clone();
                        let spot = sensor_spot(&l, s.at + (w - *from), self.sensor_radius());
                        (spot.at.dist(s.at) > 0.5).then(|| {
                            s.at = spot.at;
                            Command::UpdateEntity {
                                level,
                                entity: Entity::Sensor(s),
                            }
                        })
                    }
                    _ => {
                        let g = self.snap_opts().grid;
                        let d = w - *from;
                        let by = pt((d.x / g).round() * g, (d.y / g).round() * g);
                        (by.len() > 0.0).then(|| Command::MoveEntities {
                            level,
                            ids: ids.clone(),
                            by,
                        })
                    }
                },
            },
            Some(Drag::Step { stairs, i }) => l.stair(*stairs).map(|s| {
                let mut s = s.clone();
                let from = i.checked_sub(1).or((s.path.len() > 1).then_some(i + 1));
                let mut opts = self.snap_opts();
                // Landings rarely sit on walls: keep to the grid and angles.
                opts.radius = opts.radius.min(60.0);
                s.path[*i] = snap(&l, w, from.map(|k| s.path[k]), &opts).at;
                Command::UpdateEntity {
                    level,
                    entity: Entity::Stairs(s),
                }
            }),
            Some(Drag::Heading { camera }) => l.camera(*camera).map(|c| {
                let mut c = c.clone();
                c.heading = argus_plan::geom::norm_deg((c.at.angle_to(w) / 5.0).round() * 5.0);
                Command::UpdateEntity {
                    level,
                    entity: Entity::Camera(c),
                }
            }),
            _ => None,
        };
        self.preview = pending.as_ref().and_then(|c| {
            let mut p = plan.clone();
            p.apply(c).ok().map(|_| p)
        });
        if resp.drag_stopped() {
            match self.drag.take() {
                Some(Drag::Box { start }) => {
                    if let Some(end) = resp.interact_pointer_pos().or(resp.hover_pos()) {
                        let (a, b) = (wp(&view, start), wp(&view, end));
                        let lo = pt(a.x.min(b.x), a.y.min(b.y));
                        let hi = pt(a.x.max(b.x), a.y.max(b.y));
                        let ids = plandoc::in_box(&l, lo, hi);
                        if shift {
                            for id in ids {
                                if !self.sel.contains(&id) {
                                    self.sel.push(id);
                                }
                            }
                        } else {
                            self.sel = ids;
                        }
                    }
                }
                Some(_) => {
                    if let Some(c) = pending {
                        self.exec(c);
                    }
                }
                None => {}
            }
            self.preview = None;
            self.edit = None;
        }
    }

    /// Adds the stairs just drawn. Whoever draws them knows them.
    fn finish_stairs(&mut self) {
        let path = std::mem::take(&mut self.steps);
        if path.len() < 2 {
            return;
        }
        let level = self.level_id();
        let Some(plan) = self.doc.as_ref().map(|d| &d.plan) else {
            return;
        };
        let up = plan.next_floor(level, Leads::Up);
        let leads = if up.is_none() && plan.next_floor(level, Leads::Down).is_some() {
            Leads::Down
        } else {
            Leads::Up
        };
        let mut s = Stairs {
            id: Id(plan.next_id),
            width: self.stairs_width,
            steps: 1,
            leads,
            to: plan.next_floor(level, leads),
            confirmed: true,
            path,
        };
        // About 250 mm deep each to start with, landings aside.
        let run: f64 = s.path.windows(2).map(|w| w[0].dist(w[1])).sum();
        let landings = (s.path.len() - 2) as f64 * s.width;
        s.steps = ((run - landings) / 250.0).round().clamp(1.0, 60.0) as u32;
        if self.exec(Command::AddStairs {
            level,
            id: Some(s.id),
            path: s.path,
            width: s.width,
            steps: s.steps,
            leads: s.leads,
            to: s.to,
            confirmed: s.confirmed,
        }) {
            self.set_tool(Tool::Select);
            self.sel = vec![s.id];
        }
    }

    fn draw_hint(
        &self,
        p: &egui::Painter,
        view: &View,
        hint: &Option<Hint>,
        pointer: Option<Pos2>,
    ) {
        let Some(l) = self.level() else { return };
        match hint {
            Some(Hint::Snap(s)) => {
                let at = sp(view, s.at);
                let from = match self.tool {
                    Tool::Wall => self.chain.map(|c| c.1),
                    Tool::Stairs => self.steps.last().copied(),
                    Tool::Dimension | Tool::Scale => self.first_click,
                    _ => None,
                };
                if let Some(f) = from {
                    let fs = sp(view, f);
                    let typed_end = (!self.typed.is_empty())
                        .then(|| plandoc::parse_typed(&self.typed))
                        .flatten()
                        .map(|(len, ang)| {
                            let a = ang.unwrap_or_else(|| (f.angle_to(s.at) / 15.0).round() * 15.0);
                            argus_plan::snap::polar(f, len, a)
                        });
                    let end = typed_end.unwrap_or(s.at);
                    let es = sp(view, end);
                    if self.tool == Tool::Wall {
                        let t = (self.wall_thickness as f32 * view.scale).max(2.0);
                        p.line_segment([fs, es], Stroke::new(t, WALL.gamma_multiply(0.5)));
                    }
                    p.line_segment([fs, es], Stroke::new(1.0, ACCENT));
                    let len = f.dist(end);
                    let ang = argus_plan::geom::norm_deg(f.angle_to(end));
                    let label = if self.typed.is_empty() {
                        format!("{} · {ang:.0}°", fmt_len(len))
                    } else {
                        format!("{}▏", self.typed)
                    };
                    let g = p.layout_no_wrap(label, theme::mono(11.5), TEXT);
                    let r = Rect::from_min_size(es + vec2(14.0, 10.0), g.size() + vec2(12.0, 6.0));
                    p.rect_filled(r, CornerRadius::same(6), SURFACE);
                    p.rect_stroke(
                        r,
                        CornerRadius::same(6),
                        Stroke::new(1.0, LINE),
                        StrokeKind::Inside,
                    );
                    p.galley(r.min + vec2(6.0, 3.0), g, TEXT);
                }
                for (i, q) in self.steps.iter().enumerate() {
                    let q = sp(view, *q);
                    p.circle_filled(q, 4.0, ACCENT);
                    if i > 0 {
                        let line = [sp(view, self.steps[i - 1]), q];
                        p.line_segment(line, Stroke::new(1.0, ACCENT));
                    }
                }
                match s.kind {
                    SnapKind::Node { .. } => {
                        p.rect_stroke(
                            Rect::from_center_size(at, vec2(11.0, 11.0)),
                            CornerRadius::ZERO,
                            Stroke::new(1.5, ACCENT),
                            StrokeKind::Middle,
                        );
                    }
                    SnapKind::Midpoint { .. } => {
                        p.add(Shape::convex_polygon(
                            vec![
                                at + vec2(0.0, -7.0),
                                at + vec2(6.0, 4.5),
                                at + vec2(-6.0, 4.5),
                            ],
                            Color32::TRANSPARENT,
                            Stroke::new(1.5, ACCENT),
                        ));
                    }
                    SnapKind::OnWall { .. } => {
                        let k = 5.0;
                        p.line_segment(
                            [at + vec2(-k, -k), at + vec2(k, k)],
                            Stroke::new(1.5, ACCENT),
                        );
                        p.line_segment(
                            [at + vec2(-k, k), at + vec2(k, -k)],
                            Stroke::new(1.5, ACCENT),
                        );
                    }
                    _ => {
                        p.circle_stroke(at, 4.0, Stroke::new(1.5, ACCENT));
                    }
                }
                if self.tool == Tool::Camera
                    && let Some(Drag::PlaceCamera { at: c }) = &self.drag
                    && let Some(ptr) = pointer
                {
                    p.line_segment([sp(view, *c), ptr], Stroke::new(1.0, ACCENT));
                }
            }
            Some(Hint::Opening { wall, offset, side }) => {
                let door = self.tool == Tool::Door;
                let o = argus_plan::Opening {
                    id: Id(0),
                    wall: *wall,
                    kind: if door {
                        OpeningKind::Door
                    } else {
                        OpeningKind::Window
                    },
                    offset: *offset,
                    width: if door {
                        self.door_width
                    } else {
                        self.window_width
                    },
                    swing: door.then_some(Swing {
                        hinge: Hinge::Start,
                        side: *side,
                    }),
                };
                draw_opening(p, view, l, &o, ACCENT);
            }
            Some(Hint::Sensor(spot, dev)) => {
                let at = sp(view, spot.at);
                if let Some(w) = spot.wall.and_then(|w| l.wall(w))
                    && let Some((a, b)) = l.wall_ends(w)
                {
                    // A guide along the wall face it snapped to.
                    let u = (b - a).scale(1.0 / a.dist(b).max(1.0));
                    let half = 600.0;
                    p.add(Shape::dashed_line(
                        &[
                            sp(view, spot.at - u.scale(half)),
                            sp(view, spot.at + u.scale(half)),
                        ],
                        Stroke::new(1.0, ACCENT.gamma_multiply(0.7)),
                        3.0,
                        3.0,
                    ));
                }
                draw_sensor_mark(p, at, ACCENT, false);
                let name = self
                    .sensors
                    .as_ref()
                    .and_then(|s| s.get(dev))
                    .map_or(dev.clone(), |s| s.name.clone());
                let place = l
                    .room_at(spot.at)
                    .map_or("outside".to_string(), |r| r.name.clone());
                let g = p.layout_no_wrap(format!("{name} → {place}"), theme::regular(12.5), TEXT);
                let r = Rect::from_min_size(at + vec2(16.0, -13.0), vec2(g.size().x + 26.0, 26.0));
                p.rect_filled(r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
                p.rect_stroke(
                    r,
                    CornerRadius::same(theme::PILL_RADIUS),
                    Stroke::new(1.0, ACCENT),
                    StrokeKind::Inside,
                );
                p.galley(
                    pos2(r.left() + 13.0, r.center().y - g.size().y / 2.0),
                    g,
                    TEXT,
                );
                let note = if spot.wall.is_some() {
                    "on the wall face"
                } else {
                    "free standing"
                };
                p.text(
                    pos2(r.left(), r.bottom() + 6.0),
                    Align2::LEFT_TOP,
                    note,
                    theme::mono(11.0),
                    TEXT_2,
                );
            }
            None => {}
        }
    }

    fn props_ui(&mut self, ui: &mut egui::Ui, r: Rect, cameras: &[String]) {
        let p = ui.painter().clone();
        p.rect_filled(r, CornerRadius::ZERO, BG);
        p.vline(r.left() + 0.5, r.y_range(), Stroke::new(1.0, LINE));
        let inner = r.shrink2(vec2(16.0, 14.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            ui.style_mut().spacing.interact_size.y = 26.0;
            if self.calib.is_some() {
                self.calib_props(ui);
                return;
            }
            match (self.sel.len(), self.tool) {
                (0, Tool::Scale) => self.scale_props(ui),
                (0, Tool::Wall) => {
                    heading(ui, "Wall");
                    hint(ui, "Click to start, click for each corner. Type a length (3600, 3.6m or 3600<90) and press Enter. Esc or right-click ends.");
                    num(ui, "Thickness", &mut self.wall_thickness, 10.0..=2000.0, " mm", 5.0);
                    ui.horizontal(|ui| {
                        if btn(ui, "Outside 230").clicked() {
                            self.wall_thickness = 230.0;
                        }
                        if btn(ui, "Inside 90").clicked() {
                            self.wall_thickness = 90.0;
                        }
                    });
                }
                (0, Tool::Door) => {
                    heading(ui, "Door");
                    hint(ui, "Click on a wall. It swings to the side you click on; change it after.");
                    num(ui, "Width", &mut self.door_width, 300.0..=6000.0, " mm", 10.0);
                }
                (0, Tool::Window) => {
                    heading(ui, "Window");
                    hint(ui, "Click on a wall.");
                    num(ui, "Width", &mut self.window_width, 300.0..=6000.0, " mm", 10.0);
                }
                (0, Tool::Camera) => {
                    heading(ui, "Camera");
                    hint(ui, "Pick a camera, then click where it is, or press and drag towards where it looks.");
                    egui::ComboBox::from_id_salt("camera-pick")
                        .selected_text(self.camera_pick.clone())
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for c in cameras {
                                ui.selectable_value(&mut self.camera_pick, c.clone(), c);
                            }
                        });
                }
                (0, Tool::Sensor) => self.sensor_tool_props(ui),
                (0, Tool::Stairs) => {
                    heading(ui, "Stairs");
                    hint(ui, "Click the bottom step, then the middle of each landing where they turn, then the top step. Click the last point again or press Enter to finish.");
                    num(ui, "Width", &mut self.stairs_width, 300.0..=10000.0, " mm", 10.0);
                }
                (0, Tool::Dimension) => {
                    heading(ui, "Dimension");
                    hint(ui, "Click two points.");
                }
                (0, Tool::Room) => {
                    heading(ui, "Room");
                    hint(ui, "Click inside a room to name it. Its outline comes from the walls around it.");
                }
                (0, _) => self.level_props(ui),
                (1, _) => self.entity_props(ui, cameras),
                (n, _) => {
                    heading(ui, &format!("{n} selected"));
                    hint(ui, "Drag to move them together. Delete removes them.");
                    if btn(ui, "Delete").clicked() {
                        self.delete_selection();
                    }
                }
            }
        });
    }

    fn scale_props(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Set the image's scale");
        let to = self.scale_to;
        if self.first_click.is_none() || to.is_none() {
            hint(
                ui,
                "Click two points on the image a known distance apart (e.g. the ends of a dimensioned wall).",
            );
            if btn(ui, "Cancel").clicked() {
                self.set_tool(Tool::Select);
            }
            return;
        }
        hint(ui, "The real distance between the two points:");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut self.scale_input)
                .hint_text("e.g. 3.6m")
                .desired_width(ui.available_width()),
        );
        if std::mem::take(&mut self.focus_name) {
            edit.request_focus();
        }
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (btn(ui, "Apply").clicked() || enter)
            && let (Some(a), Some(b)) = (self.first_click, to)
        {
            let input = self.scale_input.trim().to_owned();
            match argus_plan::snap::parse_length(&input) {
                // A bare number under 100 is metres: nobody measures a
                // plan's scale over 11 mm.
                Some(real) if real < 100.0 && input.parse::<f64>().is_ok() => {
                    self.apply_scale(a, b, real * 1000.0)
                }
                Some(real) => self.apply_scale(a, b, real),
                None => self.note("Type a distance such as 3600 or 3.6m."),
            }
        }
    }

    fn apply_scale(&mut self, a: Point, b: Point, real: f64) {
        let Some(bg) = self.level().and_then(|l| l.background.clone()) else {
            return;
        };
        let measured = a.dist(b);
        if measured < 1.0 {
            return;
        }
        let k = real / measured;
        // Scale about point a, so it stays put.
        let off = a + (bg.offset - a).scale(k);
        let new = Background {
            mm_per_px: bg.mm_per_px * k,
            offset: off,
            ..bg
        };
        if self.exec(Command::SetBackground {
            level: self.level_id(),
            background: Some(new),
        }) {
            self.set_tool(Tool::Select);
            self.note(format!(
                "Scale set: those points are {} apart.",
                fmt_len(real)
            ));
            self.fit();
        }
    }

    fn fetch_agent_status(&mut self, ctx: &egui::Context) {
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok((200, body)) =
                send("GET", "/api/agent/status", None, None, token.as_deref()).await
                && let Ok(v) = serde_json::from_str(&body)
            {
                inbox.borrow_mut().push(Msg::AgentStatus(v));
                ctx.request_repaint();
            }
        });
    }

    /// Sends a request to an agent endpoint; the answer becomes a draft.
    fn agent_request(
        inbox: Rc<RefCell<Vec<Msg>>>,
        token: Option<String>,
        ctx: egui::Context,
        path: &'static str,
        body: serde_json::Value,
    ) {
        wasm_bindgen_futures::spawn_local(async move {
            let mut r = send(
                "POST",
                path,
                Some(&wasm_bindgen::JsValue::from_str(&body.to_string())),
                Some("application/json"),
                token.as_deref(),
            )
            .await;
            // A drawing takes minutes: follow it until it is done.
            let job = match &r {
                Ok((202, b)) => serde_json::from_str::<serde_json::Value>(b)
                    .ok()
                    .and_then(|v| v["job"].as_u64()),
                _ => None,
            };
            if let Some(job) = job {
                let mut seen = String::new();
                let mut lost = 0;
                loop {
                    let url = format!(
                        "/api/plan/import/{job}?seen={}",
                        js_sys::encode_uri_component(&seen)
                    );
                    r = send("GET", &url, None, None, token.as_deref()).await;
                    match &r {
                        Ok((200, b)) => {
                            lost = 0;
                            let v: serde_json::Value = serde_json::from_str(b).unwrap_or_default();
                            let Some(doing) = v["doing"].as_str() else {
                                break;
                            };
                            seen = doing.to_owned();
                            let busy = Msg::AgentBusy(Some(seen.clone()));
                            inbox.borrow_mut().push(busy);
                            ctx.request_repaint();
                        }
                        // The connection dropped; the drawing goes on.
                        Err(_) if lost < 20 => {
                            lost += 1;
                            super::sleep_ms(3000).await;
                        }
                        _ => break,
                    }
                }
            }
            let msg = match r {
                Ok((200, b)) => match serde_json::from_str(&b) {
                    Ok(v) => Msg::Draft(v),
                    Err(e) => Msg::Failed(format!("The agent's answer didn't parse: {e}")),
                },
                Ok((code, b)) => Msg::Failed(
                    serde_json::from_str::<serde_json::Value>(&b)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(String::from))
                        .unwrap_or_else(|| format!("The agent failed (HTTP {code}).")),
                ),
                Err(e) => Msg::Failed(e),
            };
            let mut q = inbox.borrow_mut();
            q.push(Msg::AgentBusy(None));
            q.push(msg);
            ctx.request_repaint();
        });
    }

    /// Sets the model for floor plan work; empty for the everyday one.
    fn set_plan_model(&mut self, ctx: &egui::Context, model: &str) {
        self.agent_busy = Some("Checking the model…".into());
        let body = serde_json::json!({ "model": model }).to_string();
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let json = Some("application/json");
            let body = wasm_bindgen::JsValue::from_str(&body);
            let url = "/api/agent/plan-model";
            let r = send("PUT", url, Some(&body), json, token.as_deref()).await;
            let failed = match r {
                Ok((200, _)) => None,
                Ok((code, b)) => Some(
                    serde_json::from_str::<serde_json::Value>(&b)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(String::from))
                        .unwrap_or_else(|| format!("Couldn't change the model (HTTP {code}).")),
                ),
                Err(e) => Some(e),
            };
            let ok = failed.is_none();
            {
                let mut q = inbox.borrow_mut();
                q.push(Msg::AgentBusy(None));
                q.extend(failed.map(Msg::Failed));
                if ok {
                    q.push(Msg::PlanModel);
                }
            }
            if ok
                && let Ok((200, b)) =
                    send("GET", "/api/agent/status", None, None, token.as_deref()).await
                && let Ok(v) = serde_json::from_str(&b)
            {
                inbox.borrow_mut().push(Msg::AgentStatus(v));
            }
            ctx.request_repaint();
        });
    }

    /// Whether a model is set up for plan drafting.
    fn agent_ready(&self) -> bool {
        self.agent
            .as_ref()
            .is_some_and(|a| a["configured"].as_bool() == Some(true))
    }

    /// Has the agent draw the level from an uploaded image.
    fn import_asset(&mut self, ctx: &egui::Context, asset: String) {
        if let Some(d) = &self.doc
            && d.dirty()
        {
            self.save(ctx);
        }
        self.agent_busy = Some("The agent is reading the plan…".into());
        Self::agent_request(
            self.inbox.clone(),
            self.token.clone(),
            ctx.clone(),
            "/api/plan/import",
            serde_json::json!({ "asset": asset, "level": self.level_id().0 }),
        );
    }

    fn agent_import(&mut self, ctx: &egui::Context) {
        let (inbox, token, ctx) = (self.inbox.clone(), self.token.clone(), ctx.clone());
        let level = self.level_id().0;
        pick_image(move |file| {
            let (inbox, token, ctx) = (inbox.clone(), token.clone(), ctx.clone());
            inbox
                .borrow_mut()
                .push(Msg::AgentBusy(Some("Uploading the image…".into())));
            wasm_bindgen_futures::spawn_local(async move {
                let ct = file.type_();
                let r = send(
                    "POST",
                    "/api/plan/assets",
                    Some(&file.into()),
                    Some(if ct.is_empty() {
                        "application/octet-stream"
                    } else {
                        &ct
                    }),
                    token.as_deref(),
                )
                .await;
                let asset = match r {
                    Ok((201, b)) => serde_json::from_str::<serde_json::Value>(&b)
                        .ok()
                        .and_then(|v| v["id"].as_str().map(String::from)),
                    _ => None,
                };
                let Some(asset) = asset else {
                    let mut q = inbox.borrow_mut();
                    q.push(Msg::AgentBusy(None));
                    q.push(Msg::Failed(
                        "The image didn't upload (PNG or JPEG, at most 20 MB).".into(),
                    ));
                    ctx.request_repaint();
                    return;
                };
                inbox.borrow_mut().push(Msg::AgentBusy(Some(
                    "The agent is reading the image…".into(),
                )));
                ctx.request_repaint();
                Self::agent_request(
                    inbox,
                    token,
                    ctx,
                    "/api/plan/import",
                    serde_json::json!({ "asset": asset, "level": level }),
                );
            });
        });
    }

    fn agent_ask(&mut self, ctx: &egui::Context) {
        let text = self.ask_text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.agent_busy = Some("The agent is working on it…".into());
        Self::agent_request(
            self.inbox.clone(),
            self.token.clone(),
            ctx.clone(),
            "/api/plan/ask",
            serde_json::json!({ "text": text, "level": self.level_id().0 }),
        );
    }

    /// An agent's batch arrives: apply it as a draft for review.
    fn take_draft(&mut self, v: serde_json::Value) {
        let cmds: Vec<Command> = match serde_json::from_value(v["commands"].clone()) {
            Ok(c) => c,
            Err(e) => {
                self.note(format!("The agent's commands didn't parse: {e}"));
                return;
            }
        };
        let level = self.level_id();
        let Some(d) = &mut self.doc else { return };
        // Drawn again: the new one takes the old one's place.
        d.discard_draft();
        self.draft_info = None;
        self.redraw = None;
        match d.begin_draft(cmds) {
            Ok(()) => {
                let warnings = v["warnings"]
                    .as_array()
                    .map(|w| {
                        w.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                self.draft_info = Some((
                    v["summary"].as_str().unwrap_or("").to_owned(),
                    warnings,
                    v["run"]["cost_usd"].as_f64().unwrap_or(0.0),
                ));
                self.redraw = Redraw::from(&v, level);
                self.ask_text.clear();
                self.sel.clear();
                self.view = None;
                self.fit_draft();
                self.agent_asked = false; // refresh the spend shown
            }
            Err(e) => self.note(format!(
                "The draft doesn't fit the plan as it is here ({e}). Reload and try again."
            )),
        }
    }

    /// The bar over a draft: what the agent did, Discard and Accept.
    fn draft_bar(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        let Some((summary, warnings, cost)) = self.draft_info.clone() else {
            return;
        };
        let p = ui.painter().clone();
        let width = (canvas.width() - 32.0).min(760.0);
        let g = p.layout(summary, theme::regular(12.5), TEXT_2, width - 230.0);
        // Below the summary, however many lines that takes.
        let below = 30.0 + g.size().y.max(16.0) + 12.0;
        let r = Rect::from_min_size(
            pos2(canvas.left() + 16.0, canvas.top() + 12.0),
            vec2(width, below + 6.0 + 18.0 * warnings.len().min(3) as f32),
        );
        p.rect_filled(r, CornerRadius::same(theme::TILE_RADIUS), SURFACE);
        p.rect_stroke(
            r,
            CornerRadius::same(theme::TILE_RADIUS),
            Stroke::new(1.0, ACCENT),
            StrokeKind::Inside,
        );
        let n = self.doc.as_ref().map_or(0, |d| d.draft_ids().len());
        p.text(
            r.min + vec2(16.0, 18.0),
            Align2::LEFT_CENTER,
            format!("Draft from the agent · {n} new items · ${cost:.2}"),
            theme::semibold(13.5),
            ACCENT,
        );
        p.galley(r.min + vec2(16.0, 30.0), g, TEXT_2);
        for (i, w) in warnings.iter().take(3).enumerate() {
            p.text(
                r.min + vec2(16.0, below + 18.0 * i as f32),
                Align2::LEFT_CENTER,
                format!("⚠ {w}"),
                theme::regular(12.0),
                ALERT,
            );
        }
        let id = ui.scope_id().with("draftbar");
        let mut rx = r.right() - 14.0;
        let mut button = |ui: &mut egui::Ui, label: &str, on: bool| {
            let g = p.layout_no_wrap(label.into(), theme::regular(12.5), TEXT);
            let b = Rect::from_min_size(
                pos2(rx - g.size().x - 24.0, r.top() + 10.0),
                vec2(g.size().x + 24.0, 26.0),
            );
            rx = b.left() - 6.0;
            draw_pill(ui, &p, b, label, on, id.with(label)).clicked()
        };
        if button(ui, "Accept", true) {
            if let Some(d) = &mut self.doc {
                d.accept_draft();
            }
            self.draft_info = None;
            self.redraw = None;
            self.last_edit_ms = now_ms();
            self.note("Accepted. Ctrl+Z undoes it as one step.");
        }
        if button(ui, "Discard", false) {
            if let Some(d) = &mut self.doc {
                d.discard_draft();
            }
            self.draft_info = None;
            self.redraw = None;
            self.sel.clear();
            self.view = None;
            self.note("Draft discarded.");
        }
    }

    fn agent_props(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Agent");
        let Some(st) = self.agent.clone() else {
            hint(ui, "Checking for a model…");
            return;
        };
        if st["configured"] != true {
            let msg = st["message"]
                .as_str()
                .unwrap_or("Set up a model in argus.toml ([agent] section).");
            ui.label(
                egui::RichText::new(msg)
                    .font(theme::regular(12.5))
                    .color(ALERT),
            );
            return;
        }
        if let Some(b) = &self.agent_busy {
            ui.horizontal(|ui| {
                ui.spinner();
                hint(ui, b);
            });
            if !b.starts_with("Checking the model") {
                hint(
                    ui,
                    "Drawing a plan takes a few minutes. Keep this page open.",
                );
            }
            return;
        }
        if self.draft_info.is_some() {
            hint(
                ui,
                "Review the draft: change anything first if you like, then Accept or Discard (top left).",
            );
            self.redraw_props(ui);
            return;
        }
        if self.doc.as_ref().is_some_and(|d| d.dirty()) {
            hint(ui, "Saving your edits first…");
            return;
        }
        hint(
            ui,
            "Draw this level from a sketch, photo or exported plan. The agent drafts it; you review it before anything is saved.",
        );
        if btn(ui, "Import from image…").clicked() {
            self.agent_import(ui.ctx());
        }
        ui.add_space(4.0);
        let ed = ui.add(
            egui::TextEdit::multiline(&mut self.ask_text)
                .hint_text("Ask the agent to change the plan, e.g. \"the garage is 6.2 m deep\"")
                .desired_rows(2)
                .desired_width(ui.available_width()),
        );
        BUTTONS.with(|b| {
            b.borrow_mut().push((
                "ask-box".into(),
                [
                    ed.rect.min.x,
                    ed.rect.min.y,
                    ed.rect.width(),
                    ed.rect.height(),
                ],
            ))
        });
        let enter =
            ed.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
        if (btn(ui, "Ask").clicked() || enter) && !self.ask_text.trim().is_empty() {
            self.agent_ask(ui.ctx());
        }
        if let (Some(spent), Some(cap)) = (
            st["month_spend_usd"].as_f64(),
            st["monthly_cap_usd"].as_f64(),
        ) {
            hint(
                ui,
                &format!("${spent:.2} of ${cap:.2} spent this month, on everything"),
            );
        }
        self.model_props(ui, &st);
    }

    /// Which model does floor plan work.
    fn model_props(&mut self, ui: &mut egui::Ui, st: &serde_json::Value) {
        let everyday = st["model"].as_str().unwrap_or("");
        let own = st["plan_model"].as_str();
        ui.add_space(8.0);
        let Some(edit) = &mut self.model_edit else {
            hint(
                ui,
                &format!("Floor plan model: {}", own.unwrap_or(everyday)),
            );
            if btn(ui, "Change model").clicked() {
                self.model_edit = Some(own.unwrap_or("").to_owned());
            }
            return;
        };
        hint(
            ui,
            "Floor plan model. A stronger one draws better but costs more. Everything else stays on the everyday model.",
        );
        let ed = ui.add(
            egui::TextEdit::singleline(edit)
                .hint_text(everyday)
                .desired_width(ui.available_width()),
        );
        BUTTONS.with(|b| {
            let r = ed.rect;
            let r = [r.min.x, r.min.y, r.width(), r.height()];
            b.borrow_mut().push(("model-box".into(), r))
        });
        let model = edit.trim().to_owned();
        ui.horizontal_wrapped(|ui| {
            if btn(ui, "Use this model").clicked() {
                self.set_plan_model(ui.ctx(), &model);
            }
            if own.is_some() && btn(ui, "Use the everyday model").clicked() {
                self.set_plan_model(ui.ctx(), "");
            }
            if btn(ui, "Keep as it is").clicked() {
                self.model_edit = None;
            }
        });
    }

    /// The agent's questions about its drawing, and what else to change.
    fn redraw_props(&mut self, ui: &mut egui::Ui) {
        let Some(r) = &mut self.redraw else { return };
        let field = |ui: &mut egui::Ui, text: &mut String, hint: &str| {
            ui.add(
                egui::TextEdit::multiline(text)
                    .hint_text(hint)
                    .desired_rows(1)
                    .desired_width(ui.available_width()),
            );
        };
        for (question, options, answer) in &mut r.questions {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(question.as_str())
                    .font(theme::regular(13.0))
                    .color(TEXT),
            );
            for o in options.iter() {
                if ui.radio(answer == o, o.as_str()).clicked() {
                    *answer = o.clone();
                }
            }
            field(ui, answer, "Your answer");
        }
        ui.add_space(8.0);
        field(
            ui,
            &mut r.note,
            "Anything to fix? e.g. \"the pantry door is on the kitchen side\"",
        );
        let body = r.body();
        if let Some(body) = body
            && btn(ui, "Draw it again").clicked()
        {
            self.agent_busy = Some("The agent is drawing it again…".into());
            Self::agent_request(
                self.inbox.clone(),
                self.token.clone(),
                ui.ctx().clone(),
                "/api/plan/import",
                body,
            );
        }
        hint(
            ui,
            "Drawing it again replaces this draft and any changes you made to it. It takes a few minutes.",
        );
    }

    fn level_props(&mut self, ui: &mut egui::Ui) {
        let Some(l) = self.level().cloned() else {
            return;
        };
        heading(ui, "Level");
        let mut name = l.name.clone();
        let r = ui.add(egui::TextEdit::singleline(&mut name).desired_width(ui.available_width()));
        if r.changed() && !name.trim().is_empty() {
            self.exec(Command::RenameLevel { level: l.id, name });
        }
        let n_levels = self.doc.as_ref().map_or(1, |d| d.plan.levels.len());
        if n_levels > 1 && btn(ui, "Delete level").clicked() {
            self.exec(Command::DeleteLevel { level: l.id });
            self.after_history();
            self.view = None;
        }
        ui.add_space(8.0);
        heading(ui, "Background image");
        match l.background.clone() {
            None => {
                hint(
                    ui,
                    if self.agent_ready() {
                        "A scanned plan, a sketch or a photo of one (PNG or JPEG). The agent draws the plan from it as a draft for you to check."
                    } else {
                        "A scanned plan or a sketch to trace over. PNG or JPEG."
                    },
                );
                if btn(ui, "Upload image…").clicked() {
                    self.upload(ui.ctx());
                }
            }
            Some(bg) => {
                let mut b = bg.clone();
                ui.add(egui::Slider::new(&mut b.opacity, 0.0..=1.0).text("Opacity"));
                num(
                    ui,
                    "Scale",
                    &mut b.mm_per_px,
                    0.001..=1000.0,
                    " mm/px",
                    0.01,
                );
                num(ui, "Left", &mut b.offset.x, -1e6..=1e6, " mm", 10.0);
                num(ui, "Top", &mut b.offset.y, -1e6..=1e6, " mm", 10.0);
                num(ui, "Rotation", &mut b.rotation, -360.0..=360.0, "°", 0.1);
                let busy = ui.ctx().dragged_id().is_some() || ui.ctx().text_edit_focused();
                if b != bg && !busy {
                    self.exec(Command::SetBackground {
                        level: l.id,
                        background: Some(b),
                    });
                } else if b != bg {
                    // Show it live while dragging; commit on release.
                    let mut p = self.doc.as_ref().unwrap().plan.clone();
                    let _ = p.apply(&Command::SetBackground {
                        level: l.id,
                        background: Some(b),
                    });
                    self.preview = Some(p);
                }
                if self.agent_ready()
                    && self.agent_busy.is_none()
                    && btn(ui, "Draw it with the agent").clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.import_asset(&ctx, bg.asset.clone());
                }
                ui.horizontal(|ui| {
                    if btn(ui, "Set scale").clicked() {
                        self.set_tool(Tool::Scale);
                    }
                    if btn(ui, "Replace…").clicked() {
                        self.upload(ui.ctx());
                    }
                    if btn(ui, "Remove").clicked() {
                        self.exec(Command::SetBackground {
                            level: l.id,
                            background: None,
                        });
                    }
                });
            }
        }
        ui.add_space(8.0);
        self.agent_props(ui);
        ui.add_space(8.0);
        hint(
            ui,
            "Wheel to zoom, right-drag to pan. Ctrl+Z undoes, Ctrl+Shift+Z redoes. Keys: V W D N R T M C S H pick tools.",
        );
    }

    fn entity_props(&mut self, ui: &mut egui::Ui, cameras: &[String]) {
        let id = self.sel[0];
        let Some(l) = self
            .doc
            .as_ref()
            .and_then(|d| self.level.and_then(|lv| d.plan.level(lv)))
            .cloned()
        else {
            return;
        };
        let Some(cur) = l.entity(id) else {
            self.sel.clear();
            return;
        };
        if self.edit.as_ref().is_none_or(|e| e.id() != id) {
            self.edit = Some(cur.clone());
        }
        let mut e = self.edit.clone().unwrap();
        let level = l.id;
        let mut calibrate: Option<Id> = None;
        let others: Vec<(Id, String)> = self
            .doc
            .iter()
            .flat_map(|d| &d.plan.levels)
            .filter(|x| x.id != level)
            .map(|x| (x.id, x.name.clone()))
            .collect();
        let next = |leads| {
            let plan = self.doc.as_ref().map(|d| &d.plan);
            plan.and_then(|p| p.next_floor(level, leads))
        };
        match &mut e {
            Entity::Wall(w) => {
                heading(ui, "Wall");
                num(ui, "Thickness", &mut w.thickness, 10.0..=2000.0, " mm", 5.0);
                let len_now = l.wall_len(w);
                let mut len = match self.wall_len {
                    Some((wid, v)) if wid == id => v,
                    _ => len_now,
                };
                num(ui, "Length", &mut len, 10.0..=1e6, " mm", 10.0);
                self.wall_len = Some((id, len));
                let busy = ui.ctx().dragged_id().is_some() || ui.ctx().text_edit_focused();
                if !busy && (len - len_now).abs() > 0.5 {
                    // Keep node a, move node b along the wall.
                    if let Some((a, b)) = l.wall_ends(w) {
                        let to = argus_plan::snap::polar(a, len, a.angle_to(b));
                        self.exec(Command::MoveNode {
                            level,
                            node: w.b,
                            to,
                        });
                    }
                    self.wall_len = None;
                }
                ui.label(
                    egui::RichText::new(format!(
                        "{} openings",
                        l.openings.iter().filter(|o| o.wall == id).count()
                    ))
                    .color(TEXT_3),
                );
                if btn(ui, "Split in the middle").clicked() {
                    self.exec(Command::SplitWall {
                        level,
                        wall: id,
                        offset: len_now / 2.0,
                        node: None,
                        new_wall: None,
                    });
                }
            }
            Entity::Opening(o) => {
                heading(
                    ui,
                    if o.kind == OpeningKind::Door {
                        "Door"
                    } else {
                        "Window"
                    },
                );
                ui.horizontal(|ui| {
                    let mut door = o.kind == OpeningKind::Door;
                    ui.selectable_value(&mut door, true, "Door");
                    ui.selectable_value(&mut door, false, "Window");
                    let kind = if door {
                        OpeningKind::Door
                    } else {
                        OpeningKind::Window
                    };
                    if kind != o.kind {
                        o.kind = kind;
                        o.swing = door.then_some(Swing {
                            hinge: Hinge::Start,
                            side: Side::Left,
                        });
                    }
                });
                num(ui, "Width", &mut o.width, 100.0..=10000.0, " mm", 10.0);
                num(ui, "From wall start", &mut o.offset, 0.0..=1e6, " mm", 10.0);
                if o.kind == OpeningKind::Door {
                    let mut swings = o.swing.is_some();
                    ui.checkbox(&mut swings, "Swings (off: sliding or roller)");
                    if swings != o.swing.is_some() {
                        o.swing = swings.then_some(Swing {
                            hinge: Hinge::Start,
                            side: Side::Left,
                        });
                    }
                    if let Some(s) = &mut o.swing {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Hinge").color(TEXT_2));
                            ui.selectable_value(&mut s.hinge, Hinge::Start, "Start");
                            ui.selectable_value(&mut s.hinge, Hinge::End, "End");
                        });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Opens").color(TEXT_2));
                            ui.selectable_value(&mut s.side, Side::Left, "Left");
                            ui.selectable_value(&mut s.side, Side::Right, "Right");
                        });
                    }
                }
            }
            Entity::Room(r) => {
                heading(ui, "Room");
                let ed = ui.add(
                    egui::TextEdit::singleline(&mut r.name).desired_width(ui.available_width()),
                );
                if std::mem::take(&mut self.focus_name) {
                    ed.request_focus();
                }
                let area = argus_plan::rooms::room_polygon(&l, r)
                    .as_deref()
                    .map(argus_plan::rooms::area_m2);
                match area {
                    Some(a) => hint(ui, &format!("{a:.1} m²")),
                    None => hint(ui, "Not enclosed by walls yet."),
                }
                let mut show = r.shows_name(area);
                let tick = ui.checkbox(&mut show, "Show name on the map");
                BUTTONS.with(|b| {
                    let q = tick.rect;
                    let q = [q.min.x, q.min.y, q.width(), q.height()];
                    b.borrow_mut().push(("show-name".into(), q))
                });
                if tick.changed() {
                    r.show_name = Some(show);
                }
            }
            Entity::Dimension(d) => {
                heading(ui, "Dimension");
                hint(ui, &fmt_len(d.a.dist(d.b)));
                num(ui, "Offset", &mut d.offset, -1e5..=1e5, " mm", 10.0);
            }
            Entity::Camera(c) => {
                heading(ui, "Camera");
                egui::ComboBox::from_id_salt("camera-name")
                    .selected_text(c.camera.clone())
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for n in cameras {
                            ui.selectable_value(&mut c.camera, n.clone(), n);
                        }
                    });
                num(ui, "Heading", &mut c.heading, -720.0..=720.0, "°", 1.0);
                num(ui, "Field of view", &mut c.fov, 1.0..=360.0, "°", 1.0);
                let mut range_m = c.range / 1000.0;
                num(ui, "Range", &mut range_m, 0.5..=200.0, " m", 0.1);
                c.range = range_m * 1000.0;
                num(
                    ui,
                    "Mount height",
                    &mut c.mount_height,
                    0.0..=20000.0,
                    " mm",
                    10.0,
                );
                hint(ui, "Drag the handle on the camera to aim it.");
                ui.add_space(4.0);
                match &c.calibration {
                    Some(k) => hint(
                        ui,
                        &format!(
                            "Calibrated from {} points ({:.0} mm RMS): people and cars it sees are placed on the plan.",
                            k.pairs.len(),
                            k.rms_mm
                        ),
                    ),
                    None => hint(
                        ui,
                        "Not calibrated: what it sees isn't placed on the plan yet.",
                    ),
                }
                if btn(
                    ui,
                    if c.calibration.is_some() {
                        "Recalibrate…"
                    } else {
                        "Calibrate…"
                    },
                )
                .clicked()
                {
                    calibrate = Some(c.id);
                }
            }
            Entity::Sensor(s) => {
                heading(ui, "Sensor");
                let info = self
                    .sensors
                    .as_ref()
                    .and_then(|x| x.get(&s.device))
                    .cloned();
                match &info {
                    Some(i) => {
                        ui.label(
                            egui::RichText::new(&i.name)
                                .font(theme::regular(13.5))
                                .color(TEXT),
                        );
                        hint(ui, &i.model_line());
                        let sum = i.summary();
                        if !sum.is_empty() {
                            ui.label(
                                egui::RichText::new(sum)
                                    .font(theme::mono(11.5))
                                    .color(TEXT_2),
                            );
                        }
                    }
                    None => hint(
                        ui,
                        &format!("Device {} (not on the Zigbee network now)", s.device),
                    ),
                }
                hint(
                    ui,
                    &match l.room_at(s.at) {
                        Some(r) => format!("In {}.", r.name),
                        None => "Outside every room: shown as an outdoor sensor.".into(),
                    },
                );
                let mut label = s.label.clone().unwrap_or_default();
                ui.label(
                    egui::RichText::new("Label on the map")
                        .font(theme::regular(12.5))
                        .color(TEXT_2),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut label)
                        .hint_text(info.as_ref().map_or("", |i| i.name.as_str()))
                        .desired_width(ui.available_width()),
                );
                let t = label.trim();
                s.label = (!t.is_empty()).then(|| t.to_owned());
                hint(ui, "Drag it to move it; it snaps to a wall face nearby.");
            }
            Entity::Stairs(s) => {
                heading(ui, "Stairs");
                if s.confirmed {
                    hint(ui, "You've checked these.");
                } else {
                    hint(
                        ui,
                        "Drawn from the plan, so please check them: which way is up, where they turn and how many steps this floor shows.",
                    );
                    if btn(ui, "These are right").clicked() {
                        s.confirmed = true;
                    }
                }
                ui.add_space(6.0);
                let was = s.leads;
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("From here").color(TEXT_2));
                    ui.selectable_value(&mut s.leads, Leads::Up, "Up");
                    ui.selectable_value(&mut s.leads, Leads::Down, "Down");
                });
                if s.leads != was {
                    s.to = next(s.leads);
                }
                if !others.is_empty() {
                    let name = |id: Option<Id>| {
                        others
                            .iter()
                            .find(|o| Some(o.0) == id)
                            .map_or("Not set".to_owned(), |o| o.1.clone())
                    };
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("To").color(TEXT_2));
                        egui::ComboBox::from_id_salt("stairs-to")
                            .selected_text(name(s.to))
                            .show_ui(ui, |ui| {
                                for o in &others {
                                    ui.selectable_value(&mut s.to, Some(o.0), &o.1);
                                }
                                ui.selectable_value(&mut s.to, None, "Not set");
                            });
                    });
                }
                ui.horizontal(|ui| {
                    let label = egui::RichText::new("Steps")
                        .font(theme::regular(12.5))
                        .color(TEXT_2);
                    ui.add_sized(vec2(96.0, 24.0), egui::Label::new(label));
                    ui.add(egui::DragValue::new(&mut s.steps).range(1..=60).speed(0.1));
                });
                num(ui, "Width", &mut s.width, 300.0..=10000.0, " mm", 10.0);
                hint(
                    ui,
                    "The arrow points the way you walk from this floor. Drag the dots to move the ends and turns.",
                );
                if btn(ui, "Swap top and bottom").clicked() {
                    s.path.reverse();
                }
            }
            Entity::Node(n) => {
                heading(ui, "Joint");
                num(ui, "x", &mut n.at.x, -1e6..=1e6, " mm", 10.0);
                num(ui, "y", &mut n.at.y, -1e6..=1e6, " mm", 10.0);
            }
        }
        // The calibration isn't edited here: keep the plan's, so a stale
        // copy never undoes a calibration made meanwhile.
        if let (Entity::Camera(c), Entity::Camera(now)) = (&mut e, &cur) {
            c.calibration = now.calibration.clone();
        }
        // Commit once nothing is being dragged or typed.
        let busy = ui.ctx().dragged_id().is_some() || ui.ctx().text_edit_focused();
        if e != cur && !busy {
            if self.exec(Command::UpdateEntity {
                level,
                entity: e.clone(),
            }) {
                self.edit = None;
            } else {
                self.edit = Some(cur);
            }
        } else {
            self.edit = Some(e);
        }
        ui.add_space(6.0);
        if btn(ui, "Delete").clicked() {
            self.delete_selection();
        }
        if let Some(camera) = calibrate {
            let ctx = ui.ctx().clone();
            self.start_calibration(&ctx, level, camera);
        }
    }
}

/// ("HH:MM:SS", "YYYY-MM-DD") in the viewer's local time.
fn local_hms(ms: f64) -> (String, String) {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms));
    (
        format!(
            "{:02}:{:02}:{:02}",
            d.get_hours(),
            d.get_minutes(),
            d.get_seconds()
        ),
        format!(
            "{:04}-{:02}-{:02}",
            d.get_full_year(),
            d.get_month() + 1,
            d.get_date()
        ),
    )
}

fn heading_vec(deg: f64) -> egui::Vec2 {
    let r = deg.to_radians();
    vec2(r.cos() as f32, -(r.sin() as f32))
}

/// A side-panel button, recorded for scripts like the toolbar's.
fn btn(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let r = ui.button(label);
    BUTTONS.with(|b| {
        b.borrow_mut().push((
            label.to_owned(),
            [r.rect.min.x, r.rect.min.y, r.rect.width(), r.rect.height()],
        ))
    });
    r
}

fn heading(ui: &mut egui::Ui, s: &str) {
    ui.label(
        egui::RichText::new(s)
            .font(theme::semibold(15.0))
            .color(TEXT),
    );
}

fn hint(ui: &mut egui::Ui, s: &str) {
    ui.label(
        egui::RichText::new(s)
            .font(theme::regular(12.5))
            .color(TEXT_2),
    );
}

fn num(
    ui: &mut egui::Ui,
    label: &str,
    v: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    suffix: &str,
    speed: f64,
) {
    ui.horizontal(|ui| {
        ui.add_sized(
            vec2(96.0, 24.0),
            egui::Label::new(
                egui::RichText::new(label)
                    .font(theme::regular(12.5))
                    .color(TEXT_2),
            ),
        );
        ui.add(
            egui::DragValue::new(v)
                .range(range)
                .suffix(suffix)
                .speed(speed)
                .max_decimals(2),
        );
    });
}

/// A pill in a toolbar row, advancing `x`.
fn pill(
    ui: &mut egui::Ui,
    p: &egui::Painter,
    x: &mut f32,
    cy: f32,
    label: &str,
    on: bool,
    id: egui::Id,
) -> egui::Response {
    let g = p.layout_no_wrap(label.into(), theme::regular(12.5), TEXT);
    let r = Rect::from_min_size(pos2(*x, cy - 13.0), vec2(g.size().x + 22.0, 26.0));
    *x = r.right() + 6.0;
    draw_pill(ui, p, r, label, on, id)
}

fn draw_pill(
    ui: &mut egui::Ui,
    p: &egui::Painter,
    r: Rect,
    label: &str,
    on: bool,
    id: egui::Id,
) -> egui::Response {
    BUTTONS.with(|b| {
        b.borrow_mut()
            .push((label.to_owned(), [r.min.x, r.min.y, r.width(), r.height()]))
    });
    let resp = ui.interact(r, id, Sense::click());
    p.rect_filled(r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
    p.rect_stroke(
        r,
        CornerRadius::same(theme::PILL_RADIUS),
        Stroke::new(1.0, if on || resp.hovered() { ACCENT } else { LINE }),
        StrokeKind::Inside,
    );
    p.text(
        r.center(),
        Align2::CENTER_CENTER,
        label,
        theme::regular(12.5),
        if on || resp.hovered() { TEXT } else { TEXT_2 },
    );
    resp
}

fn draw_grid(p: &egui::Painter, v: &View, r: Rect) {
    let step = [100.0f32, 500.0, 1000.0, 5000.0, 10000.0]
        .into_iter()
        .find(|s| s * v.scale >= 22.0)
        .unwrap_or(10000.0);
    let lo = wp(v, r.left_bottom());
    let hi = wp(v, r.right_top());
    let major = |w: f64| (w / (step as f64 * 5.0)).round() * step as f64 * 5.0 == w;
    let mut x = (lo.x / step as f64).floor() * step as f64;
    while x <= hi.x {
        let sx = sp(v, pt(x, 0.0)).x;
        let c = if major(x) {
            LINE
        } else {
            LINE.gamma_multiply(0.45)
        };
        p.vline(sx, r.y_range(), Stroke::new(1.0, c));
        x += step as f64;
    }
    let mut y = (lo.y / step as f64).floor() * step as f64;
    while y <= hi.y {
        let sy = sp(v, pt(0.0, y)).y;
        let c = if major(y) {
            LINE
        } else {
            LINE.gamma_multiply(0.45)
        };
        p.hline(r.x_range(), sy, Stroke::new(1.0, c));
        y += step as f64;
    }
}

fn draw_background(p: &egui::Painter, v: &View, b: &Background, t: &Bg) {
    let (w, h) = (t.px[0] as f64 * b.mm_per_px, t.px[1] as f64 * b.mm_per_px);
    let (s, c) = b.rotation.to_radians().sin_cos();
    let rot = |x: f64, y: f64| b.offset + pt(x * c - y * s, x * s + y * c);
    let corners = [rot(0.0, 0.0), rot(w, 0.0), rot(w, -h), rot(0.0, -h)];
    let uvs = [
        pos2(0.0, 0.0),
        pos2(1.0, 0.0),
        pos2(1.0, 1.0),
        pos2(0.0, 1.0),
    ];
    let tint = Color32::WHITE.gamma_multiply(b.opacity as f32);
    let mut m = Mesh::with_texture(t.tex.id());
    for (q, uv) in corners.iter().zip(uvs) {
        m.vertices.push(egui::epaint::Vertex {
            pos: sp(v, *q),
            uv,
            color: tint,
        });
    }
    m.add_triangle(0, 1, 2);
    m.add_triangle(0, 2, 3);
    p.add(Shape::mesh(m));
}

fn fill_poly(p: &egui::Painter, v: &View, poly: &[Point], color: Color32) {
    let mut m = Mesh::default();
    for q in poly {
        m.colored_vertex(sp(v, *q), color);
    }
    for t in plandoc::triangulate(poly) {
        m.add_triangle(t[0] as u32, t[1] as u32, t[2] as u32);
    }
    p.add(Shape::mesh(m));
}

/// Draws a level: rooms, walls, openings, dimensions, cameras.
#[allow(clippy::too_many_arguments)]
fn draw_level(
    p: &egui::Painter,
    v: &View,
    l: &Level,
    sel: &[Id],
    hover: Option<Id>,
    editing: bool,
    shows: &HashMap<Id, RoomShow>,
    cones: bool,
    labels: Labels,
) {
    let hot = |id: Id| sel.contains(&id) || hover == Some(id);
    for r in &l.rooms {
        if let Some(poly) = argus_plan::rooms::room_polygon(l, r) {
            let c = if hot(r.id) {
                ACCENT.gamma_multiply(0.10)
            } else if l.background.is_some() {
                // Let a traced image show through.
                ROOM.gamma_multiply(0.45)
            } else {
                ROOM
            };
            fill_poly(p, v, &poly, c);
            if let Some(t) = shows.get(&r.id).and_then(|s| s.tint) {
                fill_poly(p, v, &poly, t);
            }
        }
    }
    for s in &l.stairs {
        draw_stairs(p, v, s, hot(s.id), editing && sel.contains(&s.id));
    }
    // Camera cones under the walls.
    for c in l.cameras.iter().filter(|_| cones) {
        let cone = camera_cone(c, 24);
        let col = if hot(c.id) {
            ACCENT.gamma_multiply(0.20)
        } else {
            ACCENT.gamma_multiply(0.09)
        };
        let pts: Vec<Pos2> = cone.iter().map(|q| sp(v, *q)).collect();
        let mut m = Mesh::default();
        for q in &pts {
            m.colored_vertex(*q, col);
        }
        for i in 1..pts.len() - 1 {
            m.add_triangle(0, i as u32, i as u32 + 1);
        }
        p.add(Shape::mesh(m));
        let edge = Stroke::new(1.0, ACCENT.gamma_multiply(0.35));
        p.line_segment([pts[0], pts[1]], edge);
        p.line_segment([pts[0], *pts.last().unwrap()], edge);
        p.add(Shape::line(
            pts[1..].to_vec(),
            Stroke::new(1.0, ACCENT.gamma_multiply(0.18)),
        ));
    }
    for w in &l.walls {
        let c = if hot(w.id) { ACCENT } else { WALL };
        for piece in argus_plan::outline::wall_pieces(l, w) {
            fill_poly(p, v, &piece, c);
        }
    }
    for o in &l.openings {
        let c = if hot(o.id) { ACCENT } else { TEXT_2 };
        draw_opening(p, v, l, o, c);
    }
    if editing {
        for n in &l.nodes {
            if hot(n.id) {
                p.circle_filled(sp(v, n.at), 4.0, ACCENT);
            }
        }
    }
    for d in &l.dimensions {
        let col = if hot(d.id) { ACCENT } else { TEXT_3 };
        let (a, b) = plandoc::offset_line(d.a, d.b, d.offset);
        let (sa, sb) = (sp(v, a), sp(v, b));
        let st = Stroke::new(1.0, col);
        p.line_segment([sp(v, d.a), sa], Stroke::new(1.0, col.gamma_multiply(0.5)));
        p.line_segment([sp(v, d.b), sb], Stroke::new(1.0, col.gamma_multiply(0.5)));
        p.line_segment([sa, sb], st);
        for e in [sa, sb] {
            p.line_segment([e + vec2(-4.0, 4.0), e + vec2(4.0, -4.0)], st);
        }
        let mid = sa + (sb - sa) / 2.0;
        let g = p.layout_no_wrap(fmt_len(d.a.dist(d.b)), theme::mono(11.0), col);
        let r = Rect::from_center_size(mid, g.size() + vec2(8.0, 2.0));
        p.rect_filled(r, CornerRadius::same(3), BG);
        p.galley(r.min + vec2(4.0, 1.0), g, col);
    }
    for r in &l.rooms {
        let at = sp(v, r.at);
        let poly = argus_plan::rooms::room_polygon(l, r);
        let area = poly.as_deref().map(argus_plan::rooms::area_m2);
        let labelled = r.shows_name(area);
        let named = labels.names && labelled;
        // The editor names every room, those the map doesn't fainter.
        if named || editing || hot(r.id) {
            let col = if hot(r.id) {
                ACCENT
            } else if named {
                TEXT_2
            } else {
                TEXT_3
            };
            p.text(
                at,
                Align2::CENTER_BOTTOM,
                &r.name,
                theme::semibold(13.0),
                col,
            );
        }
        if let Some(s) = shows.get(&r.id) {
            // Small rooms (a phone) get the reading alone, smaller.
            let small = poly.as_ref().is_some_and(|poly| {
                let lo = poly.iter().map(|q| q.x).fold(f64::INFINITY, f64::min);
                let hi = poly.iter().map(|q| q.x).fold(f64::NEG_INFINITY, f64::max);
                ((hi - lo) as f32) * v.scale < 120.0
            });
            p.text(
                at + vec2(0.0, 2.0),
                Align2::CENTER_TOP,
                &s.main,
                theme::mono(if small { 14.0 } else { 19.0 }),
                s.main_col,
            );
            if !s.sub.is_empty() && !small {
                p.text(
                    at + vec2(0.0, 26.0),
                    Align2::CENTER_TOP,
                    &s.sub,
                    theme::mono(10.5),
                    s.sub_col,
                );
            }
        } else if let Some(area) = area.filter(|_| labels.areas && labelled) {
            p.text(
                at + vec2(0.0, 3.0),
                Align2::CENTER_TOP,
                format!("{area:.1} m²"),
                theme::mono(10.5),
                TEXT_3,
            );
        }
    }
    for c in &l.cameras {
        let at = sp(v, c.at);
        let col = if hot(c.id) {
            ACCENT
        } else {
            ACCENT.gamma_multiply(0.85)
        };
        let hv = heading_vec(c.heading);
        p.line_segment([at, at + hv * 14.0], Stroke::new(2.0, col));
        p.circle_filled(at, 7.0, SURFACE);
        p.circle_stroke(at, 7.0, Stroke::new(1.5, col));
        p.circle_filled(at, 2.5, col);
        // The name goes behind the camera, away from its cone and markers.
        let side = |v: f32| {
            if v > 0.3 {
                egui::Align::Max
            } else if v < -0.3 {
                egui::Align::Min
            } else {
                egui::Align::Center
            }
        };
        p.text(
            at - hv * 13.0,
            Align2([side(hv.x), side(hv.y)]),
            &c.camera,
            theme::mono(11.0),
            TEXT,
        );
        if editing && sel.contains(&c.id) {
            let h = at + hv * 34.0;
            p.line_segment([at, h], Stroke::new(1.0, ACCENT));
            p.circle_filled(h, 5.0, ACCENT);
        }
    }
}

/// Stairs: their steps, and an arrow the way you walk from this floor.
/// Dashed until someone has checked them. `handles` shows the path's points.
fn draw_stairs(p: &egui::Painter, v: &View, s: &Stairs, hot: bool, handles: bool) {
    let shape = s.shape();
    let col = if hot { ACCENT } else { TEXT_3 };
    let thin = Stroke::new(1.0, col);
    let line = |a: Point, b: Point| {
        let ends = [sp(v, a), sp(v, b)];
        if s.confirmed {
            p.line_segment(ends, thin);
        } else {
            p.add(Shape::dashed_line(&ends, thin, 4.0, 3.0));
        }
    };
    for q in &shape.parts {
        fill_poly(p, v, q, col.gamma_multiply(0.10));
        // The sides; the ends are step edges, or open onto a landing.
        line(q[0], q[1]);
        line(q[3], q[2]);
    }
    for (a, b) in &shape.treads {
        line(*a, *b);
    }
    let away: Vec<Pos2> = s.away().iter().map(|q| sp(v, *q)).collect();
    let col = if hot { ACCENT } else { TEXT_2 };
    let arrow = Stroke::new(1.5, col);
    if let [.., a, z] = away[..] {
        p.add(Shape::line(away.clone(), arrow));
        p.circle_filled(away[0], 2.5, col);
        let u = (z - a).normalized() * 7.0;
        for side in [u.rot90(), -u.rot90()] {
            p.line_segment([z, z - u + side * 0.6], arrow);
        }
        let word = match s.leads {
            Leads::Up => "Up",
            Leads::Down => "Down",
        };
        let text = if s.confirmed {
            word.to_owned()
        } else {
            format!("{word}?")
        };
        // Beside the first step, back the way you come.
        let back = (away[0] - away[1]).normalized();
        let align = if back.x > 0.3 {
            Align2::LEFT_CENTER
        } else if back.x < -0.3 {
            Align2::RIGHT_CENTER
        } else {
            Align2::CENTER_CENTER
        };
        p.text(
            away[0] + back * 8.0,
            align,
            text,
            theme::semibold(11.0),
            col,
        );
    }
    if handles {
        for q in &s.path {
            p.circle_filled(sp(v, *q), 5.0, ACCENT);
            p.circle_stroke(sp(v, *q), 5.0, Stroke::new(1.0, BG));
        }
    }
}

/// Text on one line, cut short with "…" past `width`.
fn one_line(text: String, font: egui::FontId, color: Color32, width: f32) -> egui::text::LayoutJob {
    let mut job =
        egui::text::LayoutJob::single_section(text, egui::TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping {
        max_width: width,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    job
}

fn tint_color(t: Tint) -> Color32 {
    match t {
        Tint::Cold => TEMP_COLD,
        Tint::Warm => TEMP_WARM,
        Tint::Hot => TEMP_HOT,
    }
    .gamma_multiply(0.18)
}

/// A sensor's marker: a ring with a dot, dashed when its reading is stale.
fn draw_sensor_mark(p: &egui::Painter, at: Pos2, col: Color32, dashed: bool) {
    p.circle_filled(at, 6.5, BG);
    if dashed {
        let n = 10;
        for i in 0..n {
            let a0 = i as f32 / n as f32 * std::f32::consts::TAU;
            let a1 = a0 + std::f32::consts::TAU / n as f32 * 0.55;
            p.line_segment(
                [
                    at + vec2(a0.cos(), a0.sin()) * 6.5,
                    at + vec2(a1.cos(), a1.sin()) * 6.5,
                ],
                Stroke::new(1.5, col),
            );
        }
    } else {
        p.circle_stroke(at, 6.5, Stroke::new(1.5, col));
    }
    p.circle_filled(at, 2.0, col);
}

fn draw_opening(p: &egui::Painter, v: &View, l: &Level, o: &argus_plan::Opening, col: Color32) {
    let Some((c, u, t)) = opening_frame(l, o) else {
        return;
    };
    let n = pt(-u.y, u.x);
    let hw = o.width / 2.0;
    let st = Stroke::new(1.2, col);
    let (j1, j2) = (c - u.scale(hw), c + u.scale(hw));
    // Jambs.
    for j in [j1, j2] {
        p.line_segment(
            [sp(v, j + n.scale(t / 2.0)), sp(v, j - n.scale(t / 2.0))],
            st,
        );
    }
    match o.kind {
        OpeningKind::Window => {
            let quad = [
                j1 + n.scale(t * 0.18),
                j2 + n.scale(t * 0.18),
                j2 - n.scale(t * 0.18),
                j1 - n.scale(t * 0.18),
            ];
            fill_poly(p, v, &quad, col.gamma_multiply(0.25));
            for k in [-0.18, 0.18] {
                p.line_segment([sp(v, j1 + n.scale(t * k)), sp(v, j2 + n.scale(t * k))], st);
            }
        }
        OpeningKind::Door => match o.swing {
            None => {
                p.line_segment(
                    [sp(v, j1), sp(v, j2)],
                    Stroke::new(1.0, col.gamma_multiply(0.6)),
                );
            }
            Some(s) => {
                let (hinge, other) = match s.hinge {
                    Hinge::Start => (j1, j2),
                    Hinge::End => (j2, j1),
                };
                let side = match s.side {
                    Side::Left => n,
                    Side::Right => n.scale(-1.0),
                };
                let leaf_end = hinge + side.scale(o.width);
                p.line_segment([sp(v, hinge), sp(v, leaf_end)], Stroke::new(1.6, col));
                let a0 = (leaf_end - hinge).y.atan2((leaf_end - hinge).x);
                let a1 = (other - hinge).y.atan2((other - hinge).x);
                let mut d = a1 - a0;
                while d > std::f64::consts::PI {
                    d -= std::f64::consts::TAU;
                }
                while d < -std::f64::consts::PI {
                    d += std::f64::consts::TAU;
                }
                let arc: Vec<Pos2> = (0..=16)
                    .map(|i| {
                        let a = a0 + d * i as f64 / 16.0;
                        sp(v, hinge + pt(a.cos(), a.sin()).scale(o.width))
                    })
                    .collect();
                p.add(Shape::dashed_line(
                    &arc,
                    Stroke::new(1.0, col.gamma_multiply(0.7)),
                    4.0,
                    3.0,
                ));
            }
        },
    }
}
