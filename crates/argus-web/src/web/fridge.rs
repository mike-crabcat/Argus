//! The Today screen: what the fridge tablet shows all day, and any device
//! can open from the top bar. Big clock and date, the weather now, the next
//! hours and days, the family, and the house (garage door, rooms, the front
//! door). At night it goes dark to a dim clock; a touch wakes it. When
//! someone comes to the doorbell, their camera pops up full screen.
//!
//! The family card lists today's plans from Google Calendar (tomorrow's
//! once today's are done); a tap opens the week in [`super::plans`].
//!
//! Everything here is read-only and comes from `/api/home`,
//! `/api/weather`, `/api/sensors`, `/api/calendar` and `/api/events`; the
//! setup lives in [`super::family`].

use std::cell::RefCell;
use std::f32::consts::TAU;
use std::rc::Rc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};

use super::plans;
use super::theme::{self, ACCENT, BG, LINE, SURFACE, TEMP_WARM, TEXT, TEXT_2, TEXT_3};
use super::voice;
use super::{UNAUTHORIZED, get_text, now_ms, sleep_ms};
use crate::calendar::{CalStatus, Event, EventList as CalEvents, clock12};
use crate::home::{
    EventList, HomeInfo, Sky, Weather, colour_rgb, condition, deg, greeting, is_visitor, long_date,
    new_visitor, rain_line, short_hour,
};
use crate::lists::{ListsInfo, Reminder, RemindersInfo, for_today};
use crate::sensormap::SensorList;

/// How long a touch keeps the screen awake at night, ms.
const WAKE_MS: f64 = 60_000.0;
/// How long a visitor stays on screen unless closed, ms.
const VISITOR_MS: f64 = 90_000.0;

thread_local! {
    /// Buttons drawn this frame, (key, [x, y, w, h]), for scripts.
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

pub fn buttons() -> Vec<(String, [f32; 4])> {
    BUTTONS.with(|b| b.borrow().clone())
}

fn remember(key: &str, r: Rect) {
    BUTTONS.with(|b| {
        b.borrow_mut()
            .push((key.to_owned(), [r.min.x, r.min.y, r.width(), r.height()]))
    });
}

/// What the screen asks the app to do.
pub enum FridgeAction {
    Garage,
    Calendar,
    /// The Lists panel; true opens it on reminders.
    Lists(bool),
    /// Teach Argus this person's face: (id, name, colour).
    Face(String, String, Color32),
    /// Teach Argus this person's voice: (id, name, colour).
    Voice(String, String, Color32),
}

#[derive(Default)]
struct Shared {
    home: Option<HomeInfo>,
    weather: Option<Weather>,
    weather_error: Option<String>,
    sensors: Option<SensorList>,
    /// The newest doorbell person event seen, and the last one's start.
    seen: Option<i64>,
    last_visitor_ms: Option<i64>,
    /// Showing a visitor: (camera, since, page ms).
    visitor: Option<(String, f64)>,
    /// The event showing, and who Argus thinks it is.
    visitor_event: Option<i64>,
    visitor_who: Option<crate::home::EventWho>,
    /// `/api/greeter`, while someone is at the door.
    greeter: Option<serde_json::Value>,
    /// The event whose greeter news was last said out loud.
    announced: Option<(i64, String)>,
    /// This is the fridge (only it says the greeter's news out loud).
    is_fridge: bool,
    /// The calendar, and the events from today to the day after tomorrow.
    cal: Option<CalStatus>,
    events: Vec<Event>,
    /// Set to read the calendar again now.
    cal_poke: bool,
    lists: Option<ListsInfo>,
    reminders: Option<RemindersInfo>,
    /// Argus has a speech model key, so the talk button shows.
    voice_on: bool,
    generation: u64,
}

#[derive(Default)]
pub struct Fridge {
    shared: Rc<RefCell<Shared>>,
    /// Awake at night until this page time.
    awake_until: f64,
    /// How tall the one-column layout drew last frame.
    content_h: f32,
    token: Option<String>,
    /// Tapping a person teaches Argus their face or voice (the fridge, or
    /// admin).
    can_teach: bool,
    /// The person tapped: asking "face or voice?".
    teach: Option<(String, String, Color32)>,
    /// How old the doorbell picture is, while its video is starting.
    pub visitor_age: Option<String>,
}

/// Local wall-clock parts now: (hour, minute, weekday, day, month).
fn clock() -> (u32, u32, u32, u32, u32) {
    let d = js_sys::Date::new_0();
    (
        d.get_hours(),
        d.get_minutes(),
        d.get_day(),
        d.get_date(),
        d.get_month(),
    )
}

fn wall_ms() -> f64 {
    js_sys::Date::now()
}

fn local_hour(ms: i64) -> u32 {
    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms as f64)).get_hours()
}

fn weekday_short(ms: i64, today: bool) -> String {
    if today {
        return "Today".into();
    }
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms as f64 + 12.0 * 3.6e6));
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][d.get_day() as usize % 7].into()
}

/// `text`, cut short with "…" to fit `width`.
pub(super) fn fit_text(p: &egui::Painter, text: &str, font: egui::FontId, width: f32) -> String {
    let wide = |t: &str| p.layout_no_wrap(t.to_owned(), font.clone(), TEXT).size().x;
    if wide(text) <= width {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let t: String = chars.iter().collect::<String>().trim_end().to_owned() + "…";
        if wide(&t) <= width {
            return t;
        }
    }
    "…".into()
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

impl Fridge {
    /// Starts following the household, weather, sensors and doorbell
    /// while signed in. Safe to call again after signing in afresh.
    pub fn start(&mut self, token: Option<String>, ctx: &egui::Context) {
        self.token = token.clone();
        let generation = {
            let mut s = self.shared.borrow_mut();
            let g = s.generation + 1;
            *s = Shared {
                generation: g,
                ..Shared::default()
            };
            g
        };
        self.follow_greeter(token.clone(), ctx);
        let alive = {
            let sh = self.shared.clone();
            move || sh.borrow().generation == generation
        };
        // The household and the sensors, every minute.
        {
            let (sh, ctx, token, alive) = (
                self.shared.clone(),
                ctx.clone(),
                token.clone(),
                alive.clone(),
            );
            wasm_bindgen_futures::spawn_local(async move {
                while alive() {
                    match get_text("/api/home", token.as_deref()).await {
                        Ok(b) => sh.borrow_mut().home = serde_json::from_str(&b).ok(),
                        Err(e) if e == UNAUTHORIZED => return,
                        Err(_) => {}
                    }
                    if let Ok(b) = get_text("/api/sensors", token.as_deref()).await {
                        sh.borrow_mut().sensors = serde_json::from_str(&b).ok();
                    }
                    if let Ok(b) = get_text("/api/voice", token.as_deref()).await {
                        sh.borrow_mut().voice_on = serde_json::from_str::<serde_json::Value>(&b)
                            .is_ok_and(|v| v["configured"] == true);
                    }
                    ctx.request_repaint();
                    sleep_ms(60_000).await;
                }
            });
        }
        // The weather: the server caches it, so asking often is cheap.
        {
            let (sh, ctx, token, alive) = (
                self.shared.clone(),
                ctx.clone(),
                token.clone(),
                alive.clone(),
            );
            wasm_bindgen_futures::spawn_local(async move {
                while alive() {
                    let wait = match get_text("/api/weather", token.as_deref()).await {
                        Ok(b) => {
                            let mut s = sh.borrow_mut();
                            match serde_json::from_str::<Weather>(&b) {
                                Ok(w) => {
                                    s.weather = Some(w);
                                    s.weather_error = None;
                                }
                                Err(e) => s.weather_error = Some(e.to_string()),
                            }
                            5 * 60_000
                        }
                        Err(e) if e == UNAUTHORIZED => return,
                        Err(e) => {
                            sh.borrow_mut().weather_error = Some(e);
                            60_000
                        }
                    };
                    ctx.request_repaint();
                    sleep_ms(wait).await;
                }
            });
        }
        // The calendar: Argus reads Google every two minutes, so a minute
        // here is plenty (and a change made here is shown at once).
        {
            let (sh, ctx, token, alive) = (
                self.shared.clone(),
                ctx.clone(),
                token.clone(),
                alive.clone(),
            );
            wasm_bindgen_futures::spawn_local(async move {
                while alive() {
                    sh.borrow_mut().cal_poke = false;
                    match get_text("/api/calendar", token.as_deref()).await {
                        Ok(b) => sh.borrow_mut().cal = serde_json::from_str(&b).ok(),
                        Err(e) if e == UNAUTHORIZED => return,
                        Err(_) => {}
                    }
                    let on = sh
                        .borrow()
                        .cal
                        .as_ref()
                        .is_some_and(|c| c.connected && !c.calendars.is_empty());
                    if on {
                        let from = plans::midnight(wall_ms(), 0);
                        let to = plans::midnight(wall_ms(), 3);
                        let path = format!("/api/calendar/events?from={from}&to={to}");
                        if let Ok(b) = get_text(&path, token.as_deref()).await
                            && let Ok(l) = serde_json::from_str::<CalEvents>(&b)
                        {
                            sh.borrow_mut().events = l.events;
                        }
                    } else {
                        sh.borrow_mut().events.clear();
                    }
                    // Reminders and lists ride along.
                    if let Ok(b) = get_text("/api/reminders", token.as_deref()).await {
                        sh.borrow_mut().reminders = serde_json::from_str(&b).ok();
                    }
                    if let Ok(b) = get_text("/api/lists", token.as_deref()).await {
                        sh.borrow_mut().lists = serde_json::from_str(&b).ok();
                    }
                    ctx.request_repaint();
                    for _ in 0..60 {
                        if !alive() || sh.borrow().cal_poke {
                            break;
                        }
                        sleep_ms(1_000).await;
                    }
                }
            });
        }
        // The doorbell: a person there, or the button pressed, pops up
        // (a press also chimes).
        {
            let (sh, ctx) = (self.shared.clone(), ctx.clone());
            wasm_bindgen_futures::spawn_local(async move {
                let mut first = true;
                while alive() {
                    let cam = sh
                        .borrow()
                        .home
                        .as_ref()
                        .and_then(|h| h.settings.doorbell.clone());
                    let Some(cam) = cam else {
                        sleep_ms(5_000).await;
                        continue;
                    };
                    let from = wall_ms() as i64 - 12 * 3_600_000;
                    let path = format!("/api/events?from={from}&cameras={cam}");
                    match get_text(&path, token.as_deref()).await {
                        Ok(b) => {
                            let list: EventList = serde_json::from_str(&b).unwrap_or_default();
                            let now = wall_ms() as i64;
                            let mut s = sh.borrow_mut();
                            let people = list.events.iter().filter(|e| is_visitor(e));
                            if let Some(last) = people.clone().max_by_key(|e| e.start_ms) {
                                s.last_visitor_ms = Some(last.start_ms);
                            }
                            // The first look only learns what's old.
                            let newest = people.map(|e| e.id).max();
                            if first {
                                s.seen = newest;
                            } else if let Some(v) = new_visitor(&list.events, s.seen, now) {
                                s.visitor = Some((v.camera.clone(), now_ms()));
                                s.visitor_event = Some(v.id);
                                s.visitor_who = None;
                                s.seen = Some(v.id);
                                if v.label.as_deref() == Some("ring") {
                                    voice::ding();
                                }
                            }
                            // The name comes a moment after the event.
                            if let Some(id) = s.visitor_event
                                && let Some(e) = list.events.iter().find(|e| e.id == id)
                                && e.who.is_some()
                            {
                                s.visitor_who = e.who.clone();
                            }
                            first = false;
                            drop(s);
                            ctx.request_repaint();
                        }
                        Err(e) if e == UNAUTHORIZED => return,
                        Err(_) => {}
                    }
                    sleep_ms(3_000).await;
                }
            });
        }
    }

    /// Follows the door greeter: often while someone's at the door.
    fn follow_greeter(&self, token: Option<String>, ctx: &egui::Context) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        let generation = sh.borrow().generation;
        wasm_bindgen_futures::spawn_local(async move {
            while sh.borrow().generation == generation {
                let showing = sh.borrow().visitor.is_some();
                match get_text("/api/greeter", token.as_deref()).await {
                    Ok(b) => {
                        let v: Option<serde_json::Value> = serde_json::from_str(&b).ok();
                        let mut s = sh.borrow_mut();
                        let busy = v.as_ref().is_some_and(|v| {
                            matches!(v["status"]["state"].as_str(), Some("waiting" | "talking"))
                        });
                        // The greeter answering pops the door up too.
                        if busy
                            && s.visitor.is_none()
                            && let Some(cam) =
                                v.as_ref().and_then(|v| v["status"]["camera"].as_str())
                        {
                            s.visitor = Some((cam.to_owned(), now_ms()));
                        }
                        // Say who it is, once per visitor.
                        if let Some(v) = &v {
                            let st = &v["status"];
                            let told = st["told"] == true
                                && v["settings"]["announce_fridge"] == true
                                && s.is_fridge;
                            let ev = st["event"].as_i64().unwrap_or(0);
                            let name = st["visitor"]["name"].as_str().unwrap_or("").to_owned();
                            if told && s.announced.as_ref() != Some(&(ev, name.clone())) {
                                s.announced = Some((ev, name));
                                let text = greeter_news(st);
                                voice::announce(&text);
                            }
                        }
                        s.greeter = v;
                        drop(s);
                        ctx.request_repaint();
                    }
                    Err(e) if e == UNAUTHORIZED => return,
                    Err(_) => {}
                }
                sleep_ms(if showing { 1_000 } else { 3_000 }).await;
            }
        });
    }

    /// Reads the calendar, reminders and lists again now (after a change
    /// in a panel).
    pub fn poke_calendar(&self) {
        self.shared.borrow_mut().cal_poke = true;
    }

    /// Ticks a reminder off from the Today card.
    fn tick_reminder(&self, id: &str) {
        let (sh, token) = (self.shared.clone(), self.token.clone());
        if let Some(r) = sh.borrow_mut().reminders.as_mut() {
            r.reminders.retain(|x| x.id != id);
        }
        let path = format!("/api/reminders/{id}");
        wasm_bindgen_futures::spawn_local(async move {
            let _ = super::request("PUT", &path, Some(r#"{"done":true}"#), token.as_deref()).await;
            sh.borrow_mut().cal_poke = true;
        });
    }

    /// Argus has a speech model, so Talk shows.
    pub fn voice_on(&self) -> bool {
        self.shared.borrow().voice_on
    }

    pub fn stop(&mut self) {
        self.shared.borrow_mut().generation += 1;
    }

    /// The camera to show live: the doorbell, while someone's there.
    pub fn visitor_camera(&self) -> Option<String> {
        let mut s = self.shared.borrow_mut();
        if let Some((_, since)) = &s.visitor
            && now_ms() - since > VISITOR_MS
        {
            s.visitor = None;
        }
        s.visitor.as_ref().map(|(c, _)| c.clone())
    }

    /// Whether the fridge is in its dark night mode right now (other
    /// devices showing Today never go dark).
    pub fn is_night(&self) -> bool {
        let s = self.shared.borrow();
        let Some(home) = &s.home else { return false };
        let (h, m, ..) = clock();
        home.settings.night.contains(h * 60 + m) && now_ms() > self.awake_until
    }

    pub fn stats(&self) -> serde_json::Value {
        let night = self.is_night();
        let s = self.shared.borrow();
        serde_json::json!({
            "people": s.home.as_ref().map_or(0, |h| h.people.len()),
            "weather": s.weather.is_some(),
            "visitor": s.visitor.as_ref().map(|v| v.0.clone()),
            "night": night,
            "calendar": s.cal.as_ref().is_some_and(|c| c.connected),
            "events": s.events.len(),
            "reminders": s.reminders.as_ref().map_or(0, |r| r.reminders.len()),
            "voice_on": s.voice_on,
            "voice": voice::now().state,
            "wake": voice::wake().0,
            "captions": voice::now().lines.len(),
        })
    }

    /// Draws the screen into `area`. `garage` is the door's state line and
    /// dot, if there is one; `video` the visitor's camera. Only the fridge
    /// (`fridge`) goes dark at night.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        garage: Option<(String, Color32)>,
        admin: bool,
        fridge: bool,
        video: Option<(egui::TextureId, (u32, u32))>,
    ) -> Option<FridgeAction> {
        BUTTONS.with(|b| b.borrow_mut().clear());
        self.can_teach = admin || fridge;
        self.shared.borrow_mut().is_fridge = fridge;
        let p = ui.painter_at(area);
        p.rect_filled(area, CornerRadius::ZERO, BG);
        let touched = ui.input(|i| i.pointer.any_pressed());
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));

        if self.visitor_camera().is_some() {
            self.awake_until = now_ms() + WAKE_MS;
            return self.visitor_ui(ui, area, video);
        }
        if fridge && self.is_night() {
            // A touch anywhere wakes it for a minute.
            if touched {
                self.awake_until = now_ms() + WAKE_MS;
            }
            self.night_ui(&p, area);
            let _ = ui.interact(area, ui.scope_id().with("fridge-night"), Sense::click());
            return None;
        }

        // Phones and upright tablets: one column that scrolls.
        let column = area.width() < 760.0 || area.height() > area.width() * 1.15;
        let mut action = if column {
            self.column_ui(ui, area, garage, admin)
        } else {
            self.today(ui, &p, area, garage, admin, false).0
        };
        if self.voice_ui(ui, area, column, !fridge) {
            action = None;
        }
        // A person tapped: face or voice?
        if let Some(FridgeAction::Face(id, name, c)) = action.take() {
            self.teach = Some((id, name, c));
        } else if action.is_some() {
            return action;
        }
        // A call (say, from the wake word) comes first.
        if voice::now().active() {
            self.teach = None;
        }
        if let Some(t) = self.teach.clone() {
            return self.teach_ui(ui, area, t);
        }
        None
    }

    /// "Teach Argus about Sarah": her face or her voice.
    fn teach_ui(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        (id, name, c): (String, String, Color32),
    ) -> Option<FridgeAction> {
        let k = (area.width() / 1200.0).clamp(0.8, 1.4);
        let p = ui.painter_at(area);
        p.rect_filled(area, CornerRadius::ZERO, Color32::from_black_alpha(200));
        let scrim = ui.interact(area, ui.scope_id().with("teach-scrim"), Sense::click());
        let cw = (area.width() - 40.0).min(560.0 * k);
        let about = p.layout(
            "Their face, so the doorbell knows them, or their voice, so Argus knows who's \
             asking."
                .into(),
            theme::regular(15.0 * k),
            TEXT_2,
            cw - 72.0 * k,
        );
        let card = Rect::from_center_size(
            area.center(),
            vec2(
                cw,
                36.0 * k + 44.0 * k + 22.0 * k + about.size().y + 32.0 * k + 64.0 * k + 36.0 * k,
            ),
        );
        p.rect_filled(card, CornerRadius::same(theme::TILE_RADIUS * 2), SURFACE);
        p.rect_stroke(
            card,
            CornerRadius::same(theme::TILE_RADIUS * 2),
            Stroke::new(1.0, LINE),
            StrokeKind::Inside,
        );
        let _ = ui.interact(card, ui.scope_id().with("teach-card"), Sense::click());
        let top = card.top() + 36.0 * k;
        let r = 22.0 * k;
        let cc = pos2(card.left() + 36.0 * k + r, top + r);
        p.circle_filled(cc, r, c.linear_multiply(0.22));
        p.circle_stroke(cc, r, Stroke::new(1.5, c));
        p.text(
            cc,
            Align2::CENTER_CENTER,
            name.chars()
                .next()
                .map(|ch| ch.to_uppercase().to_string())
                .unwrap_or_default(),
            theme::semibold(18.0 * k),
            c,
        );
        p.text(
            pos2(cc.x + r + 16.0 * k, cc.y),
            Align2::LEFT_CENTER,
            format!("Teach Argus about {name}"),
            theme::semibold(24.0 * k),
            TEXT,
        );
        p.galley(
            pos2(card.left() + 36.0 * k, top + 2.0 * r + 22.0 * k),
            about,
            TEXT_2,
        );
        let bw = (card.width() - 36.0 * 2.0 * k - 16.0 * k) / 2.0;
        let by = card.bottom() - 36.0 * k - 64.0 * k;
        let mut pick = None;
        for (i, (label, key)) in [("Face", "teach-face"), ("Voice", "teach-voice")]
            .into_iter()
            .enumerate()
        {
            let b = Rect::from_min_size(
                pos2(card.left() + 36.0 * k + i as f32 * (bw + 16.0 * k), by),
                vec2(bw, 64.0 * k),
            );
            remember(key, b);
            let resp = ui.interact(b, ui.scope_id().with(key), Sense::click());
            p.rect_filled(b, CornerRadius::same(theme::PILL_RADIUS), BG);
            p.rect_stroke(
                b,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            p.text(
                b.center(),
                Align2::CENTER_CENTER,
                label,
                theme::semibold(19.0 * k),
                TEXT,
            );
            if resp.clicked() {
                pick = Some(i);
            }
        }
        let action = match pick {
            Some(0) => Some(FridgeAction::Face(id, name, c)),
            Some(_) => Some(FridgeAction::Voice(id, name, c)),
            None => None,
        };
        if action.is_some() || scrim.clicked() {
            self.teach = None;
        }
        action
    }

    /// The talk button, bottom left, and the call card while talking.
    /// True when voice took the touch.
    /// The fridge's own Talk is in its dock, so `button` is false there.
    fn voice_ui(&mut self, ui: &mut egui::Ui, area: Rect, column: bool, button: bool) -> bool {
        if !self.shared.borrow().voice_on {
            return false;
        }
        let now = voice::now();
        let k = if column {
            (area.width() / 820.0).clamp(0.8, 1.3)
        } else {
            (area.width() / 1200.0).clamp(0.7, 1.4)
        };
        if now.active() {
            self.awake_until = now_ms() + WAKE_MS;
            let (done, r) = voice::overlay(ui, area, &now, k.max(0.85));
            remember("voice-done", r);
            if done {
                voice::stop();
            }
            return true;
        }
        // Get the call ready before the tap: the fridge keeps one open all
        // the time; other screens open one when someone touches them.
        if now.state == "idle" {
            if !button {
                voice::warm(self.token.as_deref(), true);
            } else if ui.input(|i| i.pointer.any_pressed()) {
                voice::warm(self.token.as_deref(), false);
            }
        }
        let pad = (area.width() * 0.035).clamp(20.0, 48.0);
        let d = 72.0 * k.max(0.9);
        let c = pos2(
            area.left() + pad + d / 2.0,
            area.bottom() - pad - d / 2.0 + 6.0,
        );
        let p = ui.painter_at(area);
        // "Say “Hi Argus”" while the wake word is listening: beside the
        // Talk button, or bottom left on the fridge (its Talk is in the dock).
        let (wake, phrase) = voice::wake();
        if wake == "listening" && !phrase.is_empty() {
            let at = if button {
                pos2(c.x + d / 2.0 + 16.0 * k, c.y)
            } else {
                pos2(area.left() + pad, area.bottom() - 16.0 * k)
            };
            p.circle_filled(at + vec2(5.0 * k, 0.0), 4.0 * k, ACCENT);
            p.text(
                at + vec2(16.0 * k, 0.0),
                Align2::LEFT_CENTER,
                format!("Say “{phrase}”"),
                theme::regular(16.0 * k),
                TEXT_2,
            );
        }
        if !button {
            return false;
        }
        let (pressed, r) = voice::talk_button(ui, &p, c, d);
        remember("talk", r);
        if pressed {
            voice::start(self.token.as_deref());
            ui.ctx().request_repaint();
        }
        pressed
    }

    fn column_ui(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        garage: Option<(String, Color32)>,
        admin: bool,
    ) -> Option<FridgeAction> {
        let mut action = None;
        let height = self.content_h.max(area.height());
        ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("fridge-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(area.width(), height), Sense::hover());
                    let p = ui.painter().clone();
                    let (a, bottom) = self.today(ui, &p, r, garage, admin, true);
                    action = a;
                    self.content_h = bottom - r.top();
                });
        });
        action
    }

    /// The day screen into `area`: two columns, or one (`column`) that is
    /// as tall as it needs. Returns what was asked and where it ended.
    fn today(
        &self,
        ui: &mut egui::Ui,
        p: &egui::Painter,
        area: Rect,
        garage: Option<(String, Color32)>,
        admin: bool,
        column: bool,
    ) -> (Option<FridgeAction>, f32) {
        let s = self.shared.borrow();
        let (h, m, wd, day, month) = clock();
        let pad = (area.width() * 0.035).clamp(20.0, 48.0);
        let inner = area.shrink(pad);
        let split = inner.left() + inner.width() * 0.52;
        let left = if column {
            inner
        } else {
            Rect::from_min_max(inner.min, pos2(split - pad * 0.5, inner.bottom()))
        };
        // Scale type to the screen: an 11" tablet is about 1200 px wide; a
        // column is read closer up.
        let k = if column {
            (area.width() / 820.0).clamp(0.8, 1.3)
        } else {
            (area.width() / 1200.0).clamp(0.7, 1.4)
        };

        // Left: greeting, clock, date.
        let mut y = left.top();
        p.text(
            pos2(left.left(), y),
            Align2::LEFT_TOP,
            greeting(h),
            theme::regular(20.0 * k),
            TEXT_2,
        );
        y += 30.0 * k;
        let (h12, ap) = match h {
            0 => (12, "am"),
            1..=11 => (h, "am"),
            12 => (12, "pm"),
            _ => (h - 12, "pm"),
        };
        let t = p.text(
            pos2(left.left() - 4.0 * k, y),
            Align2::LEFT_TOP,
            format!("{h12}:{m:02}"),
            theme::semibold(120.0 * k),
            TEXT,
        );
        p.text(
            pos2(t.right() + 10.0 * k, t.bottom() - 26.0 * k),
            Align2::LEFT_BOTTOM,
            ap,
            theme::regular(28.0 * k),
            TEXT_2,
        );
        y = t.bottom() - 6.0 * k;
        p.text(
            pos2(left.left(), y),
            Align2::LEFT_TOP,
            long_date(wd, day, month),
            theme::regular(28.0 * k),
            TEXT,
        );
        y += 64.0 * k;

        // The weather now.
        match &s.weather {
            Some(w) => {
                let (words, sky) = condition(w.now.code);
                let icon = 72.0 * k;
                draw_sky(
                    p,
                    pos2(left.left() + icon / 2.0, y + icon / 2.0),
                    icon,
                    sky,
                    w.now.is_day,
                );
                let tr = p.text(
                    pos2(left.left() + icon + 20.0 * k, y + icon / 2.0),
                    Align2::LEFT_CENTER,
                    deg(w.now.temp),
                    theme::semibold(64.0 * k),
                    TEXT,
                );
                let x = tr.right() + 20.0 * k;
                p.text(
                    pos2(x, y + icon / 2.0 - 2.0 * k),
                    Align2::LEFT_BOTTOM,
                    words,
                    theme::regular(22.0 * k),
                    TEXT,
                );
                if let Some(d) = w.days.first() {
                    // Which place the forecast is for ("Perth, Western
                    // Australia"), so a wrong pick in Set up shows.
                    let place = s
                        .home
                        .as_ref()
                        .and_then(|h| h.settings.place.as_ref())
                        .map(
                            |pl| match pl.region.as_deref().and_then(|r| r.split(',').next()) {
                                Some(r) => format!("{}, {}", pl.name, r.trim()),
                                None => pl.name.clone(),
                            },
                        );
                    let font = theme::regular(17.0 * k);
                    let top = y + icon / 2.0 + 4.0 * k;
                    p.text(
                        pos2(x, top),
                        Align2::LEFT_TOP,
                        format!("High {} · Low {}", deg(d.max), deg(d.min)),
                        font.clone(),
                        TEXT_2,
                    );
                    if let Some(pl) = place {
                        let font = theme::regular(14.0 * k);
                        let pl = fit_text(p, &pl, font.clone(), (left.right() - x).max(40.0));
                        p.text(pos2(x, top + 23.0 * k), Align2::LEFT_TOP, pl, font, TEXT_3);
                    }
                }
                y += icon + 12.0 * k;
                if let Some(r) = rain_line(w.days.first().and_then(|d| d.rain)) {
                    p.text(
                        pos2(left.left(), y),
                        Align2::LEFT_TOP,
                        r,
                        theme::regular(17.0 * k),
                        ACCENT,
                    );
                }
                y += 40.0 * k;
                // The next hours, then the next days.
                let n = 6.min(w.hours.len());
                let col = left.width() / 6.0;
                for (i, hr) in w.hours.iter().take(n).enumerate() {
                    let cx = left.left() + col * (i as f32 + 0.5);
                    let label = if i == 0 {
                        "Now".to_string()
                    } else {
                        short_hour(local_hour(hr.t_ms))
                    };
                    p.text(
                        pos2(cx, y),
                        Align2::CENTER_TOP,
                        label,
                        theme::regular(14.0 * k),
                        TEXT_2,
                    );
                    draw_sky(
                        p,
                        pos2(cx, y + 42.0 * k),
                        30.0 * k,
                        condition(hr.code).1,
                        (6..19).contains(&local_hour(hr.t_ms)),
                    );
                    p.text(
                        pos2(cx, y + 66.0 * k),
                        Align2::CENTER_TOP,
                        deg(hr.temp),
                        theme::semibold(17.0 * k),
                        TEXT,
                    );
                }
                y += 112.0 * k;
                p.hline(left.x_range(), y, Stroke::new(1.0, LINE));
                y += 18.0 * k;
                let days: Vec<_> = w.days.iter().take(5).collect();
                let col = left.width() / days.len().max(1) as f32;
                for (i, d) in days.iter().enumerate() {
                    let cx = left.left() + col * (i as f32 + 0.5);
                    p.text(
                        pos2(cx, y),
                        Align2::CENTER_TOP,
                        weekday_short(d.t_ms, i == 0),
                        theme::regular(14.0 * k),
                        TEXT_2,
                    );
                    draw_sky(
                        p,
                        pos2(cx, y + 42.0 * k),
                        30.0 * k,
                        condition(d.code).1,
                        true,
                    );
                    p.text(
                        pos2(cx, y + 66.0 * k),
                        Align2::CENTER_TOP,
                        format!("{} {}", deg(d.max), deg(d.min)),
                        theme::regular(15.0 * k),
                        TEXT,
                    );
                }
                y += 96.0 * k;
            }
            None => {
                let msg = match (&s.home, &s.weather_error) {
                    (Some(h), _) if h.settings.place.is_none() => {
                        "Set where the house is to see the weather."
                    }
                    (_, Some(_)) => "The weather isn't available right now.",
                    _ => "Getting the weather…",
                };
                p.text(
                    pos2(left.left(), y),
                    Align2::LEFT_TOP,
                    msg,
                    theme::regular(18.0 * k),
                    TEXT_2,
                );
                y += 40.0 * k;
            }
        }

        // Right (or below): the family, then the house.
        let right = if column {
            Rect::from_min_max(pos2(inner.left(), y + 16.0 * k), inner.max)
        } else {
            Rect::from_min_max(pos2(split + pad * 0.5, inner.top()), inner.max)
        };
        let mut y = right.top();
        let card =
            |y: f32, h: f32| Rect::from_min_size(pos2(right.left(), y), vec2(right.width(), h));
        let people = s
            .home
            .as_ref()
            .map(|h| h.people.clone())
            .unwrap_or_default();
        // How many rows the name chips wrap to, for the card's height.
        let chip_rows = {
            let (mut x, mut rows) = (0.0, 1);
            let room = right.width() - 32.0 * k;
            for person in &people {
                let name = p.layout_no_wrap(person.name.clone(), theme::regular(17.0 * k), TEXT);
                let w = 46.0 * k + name.size().x + 24.0 * k;
                if x + w > room && x > 0.0 {
                    x = 0.0;
                    rows += 1;
                }
                x += w;
            }
            rows
        };
        // The house: garage, rooms, the front door.
        let mut rooms: Vec<(String, f64)> = s
            .sensors
            .as_ref()
            .map(|l| {
                l.sensors
                    .iter()
                    .filter(|x| x.status != argus_sensors::Freshness::Offline)
                    .filter_map(|x| Some((x.name.clone(), x.reading.as_ref()?.temperature?)))
                    .take(4)
                    .collect()
            })
            .unwrap_or_default();
        let row_h = 52.0 * k;
        let fixed_rows = garage.is_some() as usize
            + s.home
                .as_ref()
                .is_some_and(|h| h.settings.doorbell.is_some()) as usize;

        // Today's plans (or tomorrow's, once today's are over).
        let now = wall_ms();
        let today_mid = plans::midnight(now, 0);
        let cal_on = s
            .cal
            .as_ref()
            .is_some_and(|c| c.connected && !c.calendars.is_empty());
        let (heading, plan): (&str, (f64, Vec<&Event>)) = {
            let left: Vec<&Event> = plans::events_on(&s.events, today_mid)
                .into_iter()
                .filter(|e| e.all_day || e.end_ms as f64 > now)
                .collect();
            if left.is_empty() && cal_on {
                let tomorrow = plans::midnight(now, 1);
                (
                    "Tomorrow",
                    (tomorrow, plans::events_on(&s.events, tomorrow)),
                )
            } else {
                ("Today", (today_mid, left))
            }
        };
        let plan_row = 38.0 * k;
        let chips_h = if people.is_empty() {
            40.0 * k
        } else {
            46.0 * chip_rows as f32 * k
        };
        let fam_base = 52.0 * k + chips_h + 40.0 * k;
        // Two columns share the height: the plans come first, then the
        // house drops rooms to fit.
        let avail = right.height() - 16.0 * k - 70.0 * k;
        let most = if column {
            6
        } else {
            let house_min = 58.0 * k + row_h * fixed_rows.max(1) as f32;
            let room = avail - house_min - fam_base - 10.0 * k;
            ((room / plan_row).floor() as i32).clamp(1, 6) as usize
        };
        // Today's reminders come first.
        let rems: Vec<&Reminder> = s
            .reminders
            .as_ref()
            .map(|r| for_today(&r.reminders, plans::midnight(now, 1) as i64))
            .unwrap_or_default();
        let (heading, plan) = if !rems.is_empty() && heading == "Tomorrow" {
            ("Today", (plan.0, Vec::new()))
        } else {
            (heading, plan)
        };
        let any = cal_on || !rems.is_empty();
        let total = rems.len() + plan.1.len();
        let fit = if total > most {
            (most - 1).max(1)
        } else {
            total
        };
        let shown_rems = rems.len().min(fit);
        let shown = fit - shown_rems;
        let more = total - fit;
        let lines = if !any || total == 0 {
            1
        } else {
            fit + (more > 0) as usize
        };
        let fam = card(y, fam_base + plan_row * lines as f32 + 10.0 * k);
        if !column {
            let left = avail - fam.height() - 58.0 * k - row_h * fixed_rows as f32;
            rooms.truncate((left / row_h).floor().max(0.0) as usize);
        }
        let rows = fixed_rows + rooms.len();
        let house_h = 58.0 * k + row_h * rows.max(1) as f32;
        panel(p, fam);
        let fam_resp = ui.interact(fam, ui.scope_id().with("fridge-plans"), Sense::click());
        let mut face_pick = None;
        remember("plans", fam);
        p.text(
            fam.min + vec2(20.0, 18.0) * k,
            Align2::LEFT_TOP,
            "Family",
            theme::semibold(18.0 * k),
            TEXT,
        );
        if people.is_empty() {
            p.text(
                fam.min + vec2(20.0, 52.0) * k,
                Align2::LEFT_TOP,
                if admin {
                    "Add the family in Settings, Family."
                } else {
                    "No one added yet."
                },
                theme::regular(16.0 * k),
                TEXT_2,
            );
        } else {
            let mut x = fam.left() + 20.0 * k;
            let mut row = fam.top() + 70.0 * k;
            for person in &people {
                let start = x;
                let r = 18.0 * k;
                let name = p.layout_no_wrap(person.name.clone(), theme::regular(17.0 * k), TEXT);
                let w = r * 2.0 + 10.0 * k + name.size().x + 24.0 * k;
                if x + w > fam.right() - 12.0 * k && x > fam.left() + 20.0 * k {
                    x = fam.left() + 20.0 * k;
                    row += 46.0 * k;
                }
                let c = rgb(colour_rgb(&person.colour));
                p.circle_filled(pos2(x + r, row), r, c.linear_multiply(0.22));
                p.circle_stroke(pos2(x + r, row), r, Stroke::new(1.5, c));
                p.text(
                    pos2(x + r, row),
                    Align2::CENTER_CENTER,
                    person.initial(),
                    theme::semibold(16.0 * k),
                    c,
                );
                p.galley(
                    pos2(x + r * 2.0 + 10.0 * k, row - name.size().y / 2.0),
                    name,
                    TEXT,
                );
                x += w;
                if self.can_teach {
                    let hit = Rect::from_min_max(
                        pos2(start, row - r - 4.0 * k),
                        pos2(x - 20.0 * k, row + r + 4.0 * k),
                    );
                    let id = ui.scope_id().with(("fridge-person", &person.id));
                    remember(&format!("person-{}", person.name), hit);
                    if ui.interact(hit, id, Sense::click()).clicked() {
                        face_pick = Some(FridgeAction::Face(
                            person.id.clone(),
                            person.name.clone(),
                            c,
                        ));
                    }
                }
            }
        }
        let mut py = fam.top() + 52.0 * k + chips_h + 4.0 * k;
        p.hline(
            (fam.left() + 20.0 * k)..=(fam.right() - 20.0 * k),
            py,
            Stroke::new(1.0, LINE),
        );
        py += 12.0 * k;
        let inside = fam.width() - 40.0 * k;
        let mut ticked = None;
        if !any {
            p.text(
                pos2(fam.left() + 20.0 * k, py),
                Align2::LEFT_TOP,
                if admin {
                    "Connect Google Calendar in Settings, Calendar, to see the family's plans here."
                } else {
                    "The family's plans will show here once Google Calendar is connected."
                },
                theme::regular(14.0 * k),
                TEXT_3,
            );
        } else {
            p.text(
                pos2(fam.left() + 20.0 * k, py),
                Align2::LEFT_TOP,
                heading,
                theme::semibold(15.0 * k),
                ACCENT,
            );
            py += 28.0 * k;
            if total == 0 {
                p.text(
                    pos2(fam.left() + 20.0 * k, py + plan_row / 2.0),
                    Align2::LEFT_CENTER,
                    "Nothing planned. Tap to add something.",
                    theme::regular(16.0 * k),
                    TEXT_2,
                );
            }
            let time_w = 150.0 * k;
            for r in rems.iter().take(shown_rems) {
                let cy = py + plan_row / 2.0;
                let due = r.due_ms as f64 <= now;
                let c = super::lists::person_colour(r.person.as_deref(), &people);
                let tick = Rect::from_center_size(
                    pos2(fam.left() + 24.0 * k, cy),
                    vec2(30.0 * k, 30.0 * k),
                );
                remember(&format!("tick-{}", r.text), tick.expand(6.0 * k));
                if super::lists::tick_box(ui, p, tick, false, &r.text) {
                    ticked = Some(r.id.clone());
                }
                let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(r.due_ms as f64));
                p.text(
                    pos2(fam.left() + 44.0 * k, cy),
                    Align2::LEFT_CENTER,
                    if due {
                        "Now".to_string()
                    } else {
                        clock12(d.get_hours(), d.get_minutes())
                    },
                    theme::regular(15.0 * k),
                    if due { super::theme::ALERT } else { TEXT_2 },
                );
                let who = r
                    .person
                    .as_deref()
                    .and_then(|id| people.iter().find(|p| p.id == id))
                    .map(|o| o.name.clone());
                let who_w = who.as_ref().map_or(0.0, |w| {
                    p.layout_no_wrap(w.clone(), theme::regular(15.0 * k), c)
                        .size()
                        .x
                        + 12.0 * k
                });
                let room = inside - time_w - 14.0 * k - who_w;
                let tr = p.text(
                    pos2(fam.left() + 34.0 * k + time_w, cy),
                    Align2::LEFT_CENTER,
                    fit_text(p, &r.text, theme::semibold(17.0 * k), room),
                    theme::semibold(17.0 * k),
                    TEXT,
                );
                if let Some(w) = who {
                    p.text(
                        pos2(tr.right() + 12.0 * k, cy),
                        Align2::LEFT_CENTER,
                        w,
                        theme::regular(15.0 * k),
                        c,
                    );
                }
                py += plan_row;
            }
            for e in plan.1.iter().take(shown) {
                let cy = py + plan_row / 2.0;
                let c = plans::colour(e, &people);
                p.rect_filled(
                    Rect::from_center_size(
                        pos2(fam.left() + 22.0 * k, cy),
                        vec2(4.0 * k, plan_row - 12.0 * k),
                    ),
                    CornerRadius::same(2),
                    c,
                );
                p.text(
                    pos2(fam.left() + 34.0 * k, cy),
                    Align2::LEFT_CENTER,
                    plans::when_label(e, plan.0),
                    theme::regular(15.0 * k),
                    TEXT_2,
                );
                let who = plans::owner(e, &people).map(|o| o.name.clone());
                let who_w = who.as_ref().map_or(0.0, |w| {
                    p.layout_no_wrap(w.clone(), theme::regular(15.0 * k), c)
                        .size()
                        .x
                        + 12.0 * k
                });
                let room = inside - time_w - 14.0 * k - who_w;
                let title = fit_text(p, &e.title, theme::semibold(17.0 * k), room);
                let tr = p.text(
                    pos2(fam.left() + 34.0 * k + time_w, cy),
                    Align2::LEFT_CENTER,
                    title,
                    theme::semibold(17.0 * k),
                    TEXT,
                );
                if let Some(w) = who {
                    p.text(
                        pos2(tr.right() + 12.0 * k, cy),
                        Align2::LEFT_CENTER,
                        w,
                        theme::regular(15.0 * k),
                        c,
                    );
                }
                py += plan_row;
            }
            if more > 0 {
                p.text(
                    pos2(fam.left() + 34.0 * k, py + plan_row / 2.0),
                    Align2::LEFT_CENTER,
                    format!("and {more} more"),
                    theme::regular(15.0 * k),
                    TEXT_3,
                );
            }
        }
        let mut action = None;
        // (The tick is sent once the screen's state is let go, below.)
        if face_pick.is_some() {
            action = face_pick;
        } else if ticked.is_none() && fam_resp.clicked() {
            action = Some(if cal_on {
                FridgeAction::Calendar
            } else {
                FridgeAction::Lists(true)
            });
        }
        y = fam.bottom() + 16.0 * k;

        let house = card(y, house_h);
        panel(p, house);
        p.text(
            house.min + vec2(20.0, 18.0) * k,
            Align2::LEFT_TOP,
            "House",
            theme::semibold(18.0 * k),
            TEXT,
        );
        let mut ry = house.top() + 52.0 * k;
        let line = |ry: f32| {
            p.hline(
                (house.left() + 20.0 * k)..=(house.right() - 20.0 * k),
                ry,
                Stroke::new(1.0, LINE),
            );
        };
        if let Some((state, dot)) = &garage {
            let r = Rect::from_min_size(pos2(house.left(), ry), vec2(house.width(), row_h));
            let resp = ui.interact(r, ui.scope_id().with("fridge-garage"), Sense::click());
            remember("garage", r);
            if resp.clicked() {
                action = Some(FridgeAction::Garage);
            }
            p.text(
                pos2(r.left() + 20.0 * k, r.center().y),
                Align2::LEFT_CENTER,
                "Garage door",
                theme::regular(17.0 * k),
                if resp.hovered() { TEXT } else { TEXT_2 },
            );
            let tr = p.text(
                pos2(r.right() - 20.0 * k, r.center().y),
                Align2::RIGHT_CENTER,
                state,
                theme::semibold(17.0 * k),
                TEXT,
            );
            p.circle_filled(pos2(tr.left() - 12.0 * k, r.center().y), 4.5 * k, *dot);
            ry += row_h;
        }
        for (name, t) in &rooms {
            line(ry);
            p.text(
                pos2(house.left() + 20.0 * k, ry + row_h / 2.0),
                Align2::LEFT_CENTER,
                name,
                theme::regular(17.0 * k),
                TEXT_2,
            );
            p.text(
                pos2(house.right() - 20.0 * k, ry + row_h / 2.0),
                Align2::RIGHT_CENTER,
                format!("{t:.1}°"),
                theme::semibold(17.0 * k),
                TEXT,
            );
            ry += row_h;
        }
        if s.home
            .as_ref()
            .is_some_and(|h| h.settings.doorbell.is_some())
        {
            line(ry);
            let text = match s.last_visitor_ms {
                Some(t) => format!("Last visitor {}", crate::ago(wall_ms(), t as f64)),
                None => "No visitors today".into(),
            };
            p.text(
                pos2(house.left() + 20.0 * k, ry + row_h / 2.0),
                Align2::LEFT_CENTER,
                "Front door",
                theme::regular(17.0 * k),
                TEXT_2,
            );
            p.text(
                pos2(house.right() - 20.0 * k, ry + row_h / 2.0),
                Align2::RIGHT_CENTER,
                text,
                theme::regular(17.0 * k),
                TEXT,
            );
            ry += row_h;
        }
        if rows == 0 {
            p.text(
                pos2(house.left() + 20.0 * k, ry + row_h / 2.0),
                Align2::LEFT_CENTER,
                "Nothing to show yet.",
                theme::regular(16.0 * k),
                TEXT_2,
            );
        }
        let s_lists = s.lists.clone();
        drop(s);
        if let Some(id) = ticked {
            self.tick_reminder(&id);
        }

        // Bottom right (or under the house): the cameras, and the setup
        // for the computer.
        let mut bx = right.right();
        let by = if column {
            house.bottom() + 46.0 * k
        } else {
            right.bottom() - 22.0 * k
        };
        let mut button = |label: &str, key: &str| -> bool {
            let g = p.layout_no_wrap(label.into(), theme::regular(16.0 * k), TEXT_2);
            let r = Rect::from_center_size(
                pos2(bx - (g.size().x + 40.0 * k) / 2.0, by),
                vec2(g.size().x + 40.0 * k, 44.0 * k),
            );
            let resp = ui.interact(r, ui.scope_id().with(("fridge-btn", key)), Sense::click());
            remember(key, r);
            p.rect_filled(r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
            p.rect_stroke(
                r,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            p.galley(
                r.center() - g.size() / 2.0,
                g,
                if resp.hovered() { TEXT } else { TEXT_2 },
            );
            bx = r.left() - 12.0 * k;
            resp.clicked()
        };
        if cal_on && button("Calendar", "calendar") {
            action = Some(FridgeAction::Calendar);
        }
        let lists_label = match s_lists.as_ref().and_then(|l| l.lists.first()) {
            Some(l) if l.open().count() > 0 => format!("{} · {}", l.name, l.open().count()),
            _ => "Lists".to_string(),
        };
        if button(&lists_label, "lists") {
            action = Some(FridgeAction::Lists(false));
        }
        let _ = ry;
        (action, by + 22.0 * k + pad)
    }

    fn night_ui(&self, p: &egui::Painter, area: Rect) {
        p.rect_filled(area, CornerRadius::ZERO, Color32::BLACK);
        let (h, m, wd, day, month) = clock();
        let k = (area.width() / 1200.0).clamp(0.7, 1.4);
        let c = area.center() - vec2(0.0, 30.0 * k);
        let h12 = match h % 12 {
            0 => 12,
            x => x,
        };
        p.text(
            c,
            Align2::CENTER_CENTER,
            format!("{h12}:{m:02}"),
            theme::semibold(140.0 * k),
            TEXT_3.linear_multiply(0.8),
        );
        let mut line = long_date(wd, day, month);
        if let Some(w) = &self.shared.borrow().weather {
            line = format!("{line} · {}", deg(w.now.temp));
        }
        p.text(
            c + vec2(0.0, 100.0 * k),
            Align2::CENTER_CENTER,
            line,
            theme::regular(22.0 * k),
            TEXT_3.linear_multiply(0.7),
        );
    }

    fn visitor_ui(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        video: Option<(egui::TextureId, (u32, u32))>,
    ) -> Option<FridgeAction> {
        let p = ui.painter_at(area);
        let k = (area.width() / 1200.0).clamp(0.7, 1.4);
        p.rect_filled(area, CornerRadius::ZERO, BG);
        let _ = ui.interact(
            area,
            ui.scope_id().with("fridge-visitor-bg"),
            Sense::click(),
        );
        // Who it is, once Argus has looked (a few seconds in).
        let (who, event) = {
            let s = self.shared.borrow();
            let named = s.visitor_who.as_ref().and_then(|w| {
                let (pid, sure) = w.named()?;
                let person = s.home.as_ref()?.people.iter().find(|p| p.id == pid)?;
                Some((person.clone(), sure, w.confirmed))
            });
            (named, s.visitor_event)
        };
        let title = crate::home::visitor_title(
            who.as_ref().map(|w| w.0.name.as_str()),
            who.as_ref().is_some_and(|w| w.1),
        );
        let mut tx = area.left() + 32.0 * k;
        if let Some((person, ..)) = &who {
            let c = rgb(colour_rgb(&person.colour));
            let r = 20.0 * k;
            let cc = pos2(tx + r, area.top() + 46.0 * k);
            p.circle_filled(cc, r, c.linear_multiply(0.22));
            p.circle_stroke(cc, r, Stroke::new(1.5, c));
            p.text(
                cc,
                Align2::CENTER_CENTER,
                person.initial(),
                theme::semibold(18.0 * k),
                c,
            );
            tx += r * 2.0 + 14.0 * k;
        }
        p.text(
            pos2(tx, area.top() + 28.0 * k),
            Align2::LEFT_TOP,
            title,
            theme::semibold(30.0 * k),
            TEXT,
        );
        let top = area.top() + 90.0 * k;
        let room = Rect::from_min_max(
            pos2(area.left() + 32.0 * k, top),
            pos2(area.right() - 32.0 * k, area.bottom() - 32.0 * k),
        );
        let aspect = video.map_or(16.0 / 9.0, |(_, (w, h))| w as f32 / h.max(1) as f32);
        let size = fit(room.size(), aspect);
        let r = Rect::from_center_size(room.center(), size);
        p.rect_filled(r, CornerRadius::same(theme::TILE_RADIUS), SURFACE);
        match video {
            Some((tex, _)) => {
                p.image(
                    tex,
                    r,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                p.text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    "Connecting to the doorbell…",
                    theme::regular(18.0 * k),
                    TEXT_2,
                );
            }
        }
        if let Some(age) = &self.visitor_age {
            let g = p.layout_no_wrap(age.clone(), theme::regular(17.0 * k), TEXT);
            let pad = vec2(12.0, 6.0) * k;
            let size = g.size() + pad * 2.0;
            let at = pos2(r.left() + 12.0 * k, r.top() + 12.0 * k);
            p.rect_filled(
                Rect::from_min_size(at, size),
                CornerRadius::same(theme::PILL_RADIUS),
                BG.gamma_multiply(0.85),
            );
            p.galley(at + pad, g, TEXT);
        }
        self.greeter_card(ui, &p, r, k);
        // Close, top right.
        let g = p.layout_no_wrap("Close".into(), theme::regular(17.0 * k), TEXT);
        let cr = Rect::from_center_size(
            pos2(
                area.right() - 32.0 * k - (g.size().x + 44.0 * k) / 2.0,
                area.top() + 46.0 * k,
            ),
            vec2(g.size().x + 44.0 * k, 46.0 * k),
        );
        let resp = ui.interact(
            cr,
            ui.scope_id().with("fridge-visitor-close"),
            Sense::click(),
        );
        remember("close-visitor", cr);
        p.rect_filled(cr, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
        p.rect_stroke(
            cr,
            CornerRadius::same(theme::PILL_RADIUS),
            Stroke::new(1.0, ACCENT),
            StrokeKind::Inside,
        );
        p.galley(cr.center() - g.size() / 2.0, g, TEXT);
        if resp.clicked() {
            self.shared.borrow_mut().visitor = None;
        }
        // "Yes, it's Sarah" / "Not Sarah", left of Close, until answered.
        if let (Some((person, sure, false)), Some(event)) = (&who, event) {
            let mut right = cr.left() - 12.0 * k;
            let mut answer = None;
            let mut button = |label: String, key: &str, yes: bool| {
                let g = p.layout_no_wrap(label, theme::regular(17.0 * k), TEXT);
                let w = g.size().x + 44.0 * k;
                let r = Rect::from_min_size(pos2(right - w, cr.top()), vec2(w, cr.height()));
                right -= w + 12.0 * k;
                let resp = ui.interact(r, ui.scope_id().with(key), Sense::click());
                remember(key, r);
                p.rect_filled(r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
                p.rect_stroke(
                    r,
                    CornerRadius::same(theme::PILL_RADIUS),
                    Stroke::new(1.0, LINE),
                    StrokeKind::Inside,
                );
                p.galley(r.center() - g.size() / 2.0, g, TEXT);
                if resp.clicked() {
                    answer = Some(yes);
                }
            };
            button(format!("Not {}", person.name), "visitor-not", false);
            if !*sure {
                button(format!("Yes, it's {}", person.name), "visitor-yes", true);
            }
            if let Some(yes) = answer {
                let body = if yes {
                    serde_json::json!({ "person": person.id })
                } else {
                    serde_json::json!({ "person": null })
                };
                {
                    let mut s = self.shared.borrow_mut();
                    if let Some(w) = s.visitor_who.as_mut() {
                        w.confirmed = true;
                        if !yes {
                            w.person = None;
                            w.level = "unknown".into();
                        } else {
                            w.level = "sure".into();
                        }
                    }
                }
                let token = self.token.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let _ = super::request(
                        "POST",
                        &format!("/api/faces/events/{event}/confirm"),
                        Some(&body.to_string()),
                        token.as_deref(),
                    )
                    .await;
                });
            }
        }
        None
    }
}

impl Fridge {
    /// The greeter's card over the door's video: what Argus has found
    /// out, the last few things said, and the house's answers.
    fn greeter_card(&mut self, ui: &mut egui::Ui, p: &egui::Painter, video: Rect, k: f32) {
        let g = self.shared.borrow().greeter.clone();
        let Some(g) = g else { return };
        let st = &g["status"];
        let state = st["state"].as_str().unwrap_or("");
        let (st, live) = match state {
            "waiting" | "talking" => (st.clone(), true),
            // The call just ended: keep showing what was found.
            _ if st["last"].is_object()
                && st["last"]["event"].as_i64().is_some()
                && st["last"]["event"].as_i64() == self.shared.borrow().visitor_event =>
            {
                (st["last"].clone(), false)
            }
            _ => return,
        };
        let w = (video.width() * 0.9).min(760.0 * k);
        let mut lines: Vec<(String, Color32, f32)> = Vec::new();
        let headline = if st["told"] == true {
            greeter_news(&st)
        } else if state == "waiting" {
            "Someone rang. Argus will answer in a moment unless you get it.".into()
        } else if live {
            "Argus is talking to them…".into()
        } else {
            "Argus talked to them.".into()
        };
        lines.push((headline, TEXT, 20.0));
        let said: Vec<&serde_json::Value> = st["lines"].as_array().into_iter().flatten().collect();
        for l in said.iter().rev().take(3).rev() {
            let who = match l["who"].as_str() {
                Some("visitor") => "Them",
                Some("house") => "You",
                _ => "Argus",
            };
            let t = format!("{who}: {}", l["text"].as_str().unwrap_or(""));
            lines.push((t, TEXT_2, 15.0));
        }
        if let Some(a) = st["answer"].as_str() {
            lines.push((format!("Answered: {a}"), ACCENT, 15.0));
        }
        // Lay the text out to measure the card.
        let galleys: Vec<_> = lines
            .into_iter()
            .map(|(t, c, size)| p.layout(t, theme::regular(size * k), c, w - 40.0 * k))
            .collect();
        let buttons: &[(&str, &str)] = match (state, live) {
            ("waiting", true) => &[("I'll get it", "got_it")],
            ("talking", true) => &[
                ("Coming", "coming"),
                ("Leave it at the door", "leave_it"),
                ("Can't come now", "cant_come"),
                ("Hang up", "end"),
            ],
            _ => &[],
        };
        let text_h: f32 = galleys.iter().map(|g| g.size().y + 6.0 * k).sum();
        let bh = if buttons.is_empty() { 0.0 } else { 54.0 * k };
        let h = text_h + bh + 32.0 * k;
        let card = Rect::from_min_size(
            pos2(video.center().x - w / 2.0, video.bottom() - h - 16.0 * k),
            vec2(w, h),
        );
        p.rect_filled(
            card,
            CornerRadius::same(theme::TILE_RADIUS),
            BG.linear_multiply(0.92),
        );
        p.rect_stroke(
            card,
            CornerRadius::same(theme::TILE_RADIUS),
            Stroke::new(1.0, LINE),
            StrokeKind::Inside,
        );
        let mut y = card.top() + 16.0 * k;
        for g in galleys {
            let gh = g.size().y;
            p.galley(pos2(card.left() + 20.0 * k, y), g, TEXT);
            y += gh + 6.0 * k;
        }
        let mut x = card.left() + 20.0 * k;
        let mut pressed = None;
        for (label, action) in buttons {
            let g = p.layout_no_wrap((*label).into(), theme::regular(16.0 * k), TEXT);
            let r =
                Rect::from_min_size(pos2(x, y + 6.0 * k), vec2(g.size().x + 36.0 * k, 42.0 * k));
            x = r.right() + 10.0 * k;
            let key = format!("greeter-{action}");
            let resp = ui.interact(r, ui.scope_id().with(&key), Sense::click());
            remember(&key, r);
            p.rect_filled(r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
            p.rect_stroke(
                r,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(1.0, ACCENT),
                StrokeKind::Inside,
            );
            p.galley(r.center() - g.size() / 2.0, g, TEXT);
            if resp.clicked() {
                pressed = Some(*action);
            }
        }
        if let Some(action) = pressed {
            let token = self.token.clone();
            let sh = self.shared.clone();
            let body = serde_json::json!({ "action": action }).to_string();
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(b) =
                    super::request("POST", "/api/greeter/answer", Some(&body), token.as_deref())
                        .await
                {
                    sh.borrow_mut().greeter = serde_json::from_str(&b).ok();
                }
            });
        }
    }
}

/// What the greeter found out, in a sentence: "Dave from Acme Plumbing is
/// at the door. Says: the boiler. Face not recognised."
fn greeter_news(st: &serde_json::Value) -> String {
    let v = &st["visitor"];
    let name = v["name"].as_str();
    let from = v["from"].as_str();
    let who = match (name, from) {
        (Some(n), Some(f)) => format!("{n} from {f}"),
        (Some(n), None) => n.to_owned(),
        (None, Some(f)) => format!("Someone from {f}"),
        (None, None) => "Someone".into(),
    };
    let mut t = format!("{who} is at the door.");
    if let Some(r) = v["reason"].as_str() {
        t.push_str(&format!(" Says: {r}."));
    }
    if let Some(m) = v["message"].as_str() {
        t.push_str(&format!(" Message: {m}."));
    }
    let f = &st["face"];
    if let Some(h) = f["household"].as_str() {
        t.push_str(&format!(" It's {h}."));
    } else if let Some(m) = f["maybe"].as_str() {
        t.push_str(&format!(" Looks like {m}, not sure."));
    } else if f["seen"].as_str().is_some_and(|s| s != "none") {
        t.push_str(" Face not recognised.");
    }
    t
}

/// The largest size with `aspect` that fits in `room`.
fn fit(room: Vec2, aspect: f32) -> Vec2 {
    if room.x / room.y > aspect {
        vec2(room.y * aspect, room.y)
    } else {
        vec2(room.x, room.x / aspect)
    }
}

/// A card: the surface colour with a hairline.
fn panel(p: &egui::Painter, r: Rect) {
    p.rect_filled(r, CornerRadius::same(theme::TILE_RADIUS), SURFACE);
    p.rect_stroke(
        r,
        CornerRadius::same(theme::TILE_RADIUS),
        Stroke::new(1.0, LINE),
        StrokeKind::Inside,
    );
}

/// A small line drawing of the sky, `size` across, centred on `c`.
fn draw_sky(p: &egui::Painter, c: Pos2, size: f32, sky: Sky, day: bool) {
    let s = size / 2.0;
    let w = (size / 26.0).max(1.2);
    let sun = TEMP_WARM;
    let cloud = TEXT_2;
    let rain = ACCENT;
    let draw_sun = |c: Pos2, r: f32| {
        if day {
            p.circle_stroke(c, r * 0.45, Stroke::new(w, sun));
            for i in 0..8 {
                let a = i as f32 / 8.0 * TAU;
                let d = vec2(a.cos(), a.sin());
                p.line_segment([c + d * r * 0.65, c + d * r * 0.9], Stroke::new(w, sun));
            }
        } else {
            // A crescent: the moon, with the background bitten out.
            p.circle_filled(c, r * 0.55, TEXT_2);
            p.circle_filled(c + vec2(r * 0.28, -r * 0.18), r * 0.48, BG);
        }
    };
    let draw_cloud = |c: Pos2, r: f32| {
        let pts = [
            (vec2(-0.45, 0.1), 0.32),
            (vec2(-0.1, -0.12), 0.42),
            (vec2(0.32, 0.05), 0.34),
        ];
        for (o, rr) in pts {
            p.circle_filled(c + o * r, rr * r, SURFACE);
            p.circle_stroke(c + o * r, rr * r, Stroke::new(w, cloud));
        }
        p.rect_filled(
            Rect::from_min_max(c + vec2(-0.45, 0.1) * r, c + vec2(0.32, 0.39) * r),
            CornerRadius::ZERO,
            SURFACE,
        );
        p.line_segment(
            [c + vec2(-0.45, 0.42) * r, c + vec2(0.32, 0.39) * r],
            Stroke::new(w, cloud),
        );
    };
    match sky {
        Sky::Clear => draw_sun(c, s),
        Sky::PartlyCloudy => {
            draw_sun(c + vec2(-0.25, -0.25) * s, s * 0.8);
            draw_cloud(c + vec2(0.15, 0.2) * s, s * 0.85);
        }
        Sky::Cloudy => draw_cloud(c, s),
        Sky::Fog => {
            for i in 0..3 {
                let y = c.y + (i as f32 - 1.0) * s * 0.35;
                p.line_segment(
                    [pos2(c.x - s * 0.7, y), pos2(c.x + s * 0.7, y)],
                    Stroke::new(w, cloud),
                );
            }
        }
        Sky::Drizzle | Sky::Rain | Sky::Storm | Sky::Snow => {
            draw_cloud(c + vec2(0.0, -0.2) * s, s);
            let drops = if sky == Sky::Drizzle { 2 } else { 3 };
            for i in 0..drops {
                let x = c.x + (i as f32 - (drops - 1) as f32 / 2.0) * s * 0.4;
                let y0 = c.y + s * 0.35;
                match sky {
                    Sky::Snow => {
                        p.circle_filled(pos2(x, y0 + s * 0.2), w * 1.3, TEXT);
                    }
                    Sky::Storm if i == 1 => {
                        p.line_segment(
                            [pos2(x + s * 0.1, y0), pos2(x - s * 0.1, y0 + s * 0.3)],
                            Stroke::new(w * 1.2, sun),
                        );
                        p.line_segment(
                            [
                                pos2(x - s * 0.1, y0 + s * 0.3),
                                pos2(x + s * 0.08, y0 + s * 0.55),
                            ],
                            Stroke::new(w * 1.2, sun),
                        );
                    }
                    _ => {
                        p.line_segment(
                            [pos2(x + s * 0.06, y0), pos2(x - s * 0.06, y0 + s * 0.4)],
                            Stroke::new(w, rain),
                        );
                    }
                }
            }
        }
    }
}
