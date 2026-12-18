//! The garage door panel, for every signed-in device: the door's state,
//! the garage camera live with the doorway zone, one button named by what
//! it does (hold to open, hold to close, stop, cancel), "keep open", and
//! the movement log. The top bar's Garage pill shows the state and opens
//! it.
//!
//! The server decides everything that matters: a close is armed and only
//! fires once the camera shows an empty doorway (see the server's
//! `garage` module). The app shows what it's waiting for.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Rect, Sense, Shape, Stroke, StrokeKind, pos2, vec2,
};
use serde_json::{Value, json};

use super::garage_setup::{Outcome, Page, Setup, StatusSink, worth_offering};
use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEMP_WARM, TEXT, TEXT_2, TEXT_3};
use super::{UNAUTHORIZED, get_text, now_ms, sleep_ms};
use crate::garage::{
    Action, Status, Tone, action, doorway_text, duration, headline, pill_text, progress, time_left,
    tone, what_text,
};

pub const WIDTH: f32 = 440.0;
/// How long a hold takes, ms.
const HOLD_MS: f64 = 1000.0;
/// The green for "no one in the doorway" (the vehicle colour).
const GOOD: Color32 = Color32::from_rgb(0x7F, 0xC8, 0xA9);
/// The person colour, for what's blocking the doorway.
const PERSON: Color32 = Color32::from_rgb(0xF4, 0xA2, 0x61);

thread_local! {
    /// Buttons drawn this frame, (key, [x, y, w, h]), for scripts.
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

fn remember(key: &str, r: Rect) {
    BUTTONS.with(|b| {
        b.borrow_mut()
            .push((key.to_owned(), [r.min.x, r.min.y, r.width(), r.height()]))
    });
}

#[derive(Default)]
struct Shared {
    status: Option<Status>,
    /// Server time minus page time, so durations line up.
    skew_ms: f64,
    open: bool,
    /// The last command's refusal, and when it came.
    error: Option<(String, f64)>,
    busy: bool,
    /// When the main button was pressed (for hold-to-act).
    hold_since: Option<f64>,
    held: bool,
    generation: u64,
    /// Not set up, but a switch and a door sensor are paired and this is
    /// the computer: the top bar offers to set it up.
    offer: bool,
    /// A setup page to open at the next frame.
    pending: Option<Page>,
    /// Open the Zigbee panel (from the setup, to pair a device).
    want_zigbee: bool,
}

#[derive(Default)]
pub struct Garage {
    shared: Rc<RefCell<Shared>>,
    setup: Setup,
}

/// The local "HH:MM" for Unix ms (the device's time zone).
fn hm(ms: f64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms));
    format!("{:02}:{:02}", d.get_hours(), d.get_minutes())
}

/// "Today", "Yesterday" or "Sat 12 Dec" for Unix ms.
fn day_label(ms: f64, now: f64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms));
    let n = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(now));
    let same = |a: &js_sys::Date, b: &js_sys::Date| {
        a.get_full_year() == b.get_full_year()
            && a.get_month() == b.get_month()
            && a.get_date() == b.get_date()
    };
    if same(&d, &n) {
        return "Today".into();
    }
    let y = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(now - 86_400_000.0));
    if same(&d, &y) {
        return "Yesterday".into();
    }
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {}",
        DAYS[d.get_day() as usize % 7],
        d.get_date(),
        MONTHS[d.get_month() as usize % 12]
    )
}

fn tone_color(t: Tone) -> Color32 {
    match t {
        Tone::Calm => TEXT,
        Tone::Open => TEMP_WARM,
        Tone::Fault => ALERT,
        Tone::Unknown => TEXT_3,
    }
}

impl Garage {
    pub fn is_open(&self) -> bool {
        self.shared.borrow().open
    }

    /// The server has a garage door set up.
    pub fn available(&self) -> bool {
        self.shared
            .borrow()
            .status
            .as_ref()
            .is_some_and(|s| s.configured)
    }

    /// The camera the panel shows, while it's open.
    pub fn camera(&self) -> Option<String> {
        let s = self.shared.borrow();
        if !s.open {
            return None;
        }
        if self.setup.is_open() {
            return self.setup.camera();
        }
        s.status.as_ref().and_then(|s| s.camera.clone())
    }

    pub fn close(&mut self) {
        let mut s = self.shared.borrow_mut();
        s.open = false;
        s.hold_since = None;
        s.pending = None;
        drop(s);
        self.setup.close();
    }

    pub fn show(&mut self) {
        let mut s = self.shared.borrow_mut();
        s.open = true;
        s.error = None;
        let configured = s.status.as_ref().is_some_and(|s| s.configured);
        if !configured && s.offer {
            s.pending = Some(Page::Devices);
        }
    }

    /// The setup asked for the Zigbee panel.
    pub fn take_want_zigbee(&mut self) -> bool {
        std::mem::take(&mut self.shared.borrow_mut().want_zigbee)
    }

    pub fn forget(&mut self) {
        let generation = self.shared.borrow().generation + 1;
        *self.shared.borrow_mut() = Shared {
            generation,
            ..Shared::default()
        };
        self.setup.close();
    }

    /// After signing in: whether there's a garage door, and follow it
    /// (long polls) while signed in.
    pub fn probe(&mut self, token: Option<String>, ctx: &egui::Context) {
        self.forget();
        let generation = self.shared.borrow().generation;
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let mut after: Option<u64> = None;
            loop {
                if sh.borrow().generation != generation {
                    return;
                }
                let path = match after {
                    Some(v) => format!("/api/garage?after={v}"),
                    None => "/api/garage".into(),
                };
                match get_text(&path, token.as_deref()).await {
                    Ok(body) => match serde_json::from_str::<Status>(&body) {
                        Ok(st) => {
                            let (configured, can_set_up) = (st.configured, st.can_set_up);
                            after = configured.then_some(st.version);
                            if !set_status(&sh, generation, st) {
                                return;
                            }
                            ctx.request_repaint();
                            if !configured {
                                if !can_set_up {
                                    return;
                                }
                                // Not set up: whether to offer it, then
                                // look again now and then.
                                let offer = match get_text("/api/garage/settings", token.as_deref())
                                    .await
                                {
                                    Ok(b) => serde_json::from_str::<crate::garage::Settings>(&b)
                                        .is_ok_and(|st| worth_offering(&st)),
                                    Err(_) => false,
                                };
                                {
                                    let mut s = sh.borrow_mut();
                                    if s.generation != generation {
                                        return;
                                    }
                                    s.offer = offer;
                                }
                                ctx.request_repaint();
                                sleep_ms(4000).await;
                            }
                        }
                        Err(_) => return,
                    },
                    Err(e) if e == UNAUTHORIZED => return,
                    Err(_) => {
                        after = None;
                        sleep_ms(5000).await;
                    }
                }
            }
        });
    }

    /// The top bar pill's state: (text, dot colour), if there's a door.
    pub fn pill(&self) -> Option<(String, Color32)> {
        let s = self.shared.borrow();
        if s.offer && s.status.as_ref().is_some_and(|s| !s.configured) {
            return Some(("set up".into(), TEXT_3));
        }
        let st = s.status.as_ref().filter(|s| s.configured)?;
        let now = now_wall() + s.skew_ms;
        let t = tone(st);
        Some((
            pill_text(st, now),
            match t {
                Tone::Calm | Tone::Unknown => TEXT_3,
                c => tone_color(c),
            },
        ))
    }

    pub fn stats(&self) -> Value {
        let s = self.shared.borrow();
        json!({
            "available": s.status.as_ref().is_some_and(|s| s.configured),
            "open": s.open,
            "phase": s.status.as_ref().map(|s| s.phase.clone()),
            "armed": s.status.as_ref().is_some_and(|s| s.armed.is_some()),
            "error": s.error.as_ref().map(|e| e.0.clone()),
            "holding": s.hold_since.is_some(),
            "offer": s.offer,
            "tested": s.status.as_ref().is_some_and(|s| s.tested),
            "test_stage": s.status.as_ref().and_then(|s| s.test.as_ref().map(|t| t.stage.clone())),
            "setup": self.setup.stats(),
            "buttons": BUTTONS.with(|b| b.borrow().clone()),
            "setup_buttons": super::garage_setup::buttons(),
        })
    }

    /// Sends a command (`open`, `close`, `stop`, `cancel`) or a snooze.
    fn send(
        &self,
        path: &str,
        body: Option<Value>,
        method: &str,
        token: Option<String>,
        ctx: &egui::Context,
    ) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        let generation = {
            let mut s = sh.borrow_mut();
            s.busy = true;
            s.error = None;
            s.generation
        };
        let path = path.to_owned();
        let method = method.to_owned();
        wasm_bindgen_futures::spawn_local(async move {
            let body = body.map(|b| b.to_string());
            let r = super::request(&method, &path, body.as_deref(), token.as_deref()).await;
            {
                let mut s = sh.borrow_mut();
                if s.generation != generation {
                    return;
                }
                s.busy = false;
                match r {
                    Ok(text) => {
                        drop(s);
                        if let Ok(st) = serde_json::from_str::<Status>(&text) {
                            set_status(&sh, generation, st);
                        }
                    }
                    Err(e) => s.error = Some((e, now_ms())),
                }
            }
            ctx.request_repaint();
        });
    }

    /// The panel, on the right below the top bar (full width on phones).
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        panel: Rect,
        token: Option<String>,
        video: Option<(egui::TextureId, (u32, u32))>,
    ) {
        BUTTONS.with(|b| b.borrow_mut().clear());
        if !self.is_open() {
            return;
        }
        let p = ui.painter().clone();
        p.rect_filled(panel, CornerRadius::ZERO, BG);
        p.vline(panel.left() + 0.5, panel.y_range(), Stroke::new(1.0, LINE));
        let _ = ui.interact(panel, ui.scope_id().with("garage-bg"), Sense::click());
        let inner = panel.shrink2(vec2(16.0, 12.0));
        let (status, skew, error, busy) = {
            let s = self.shared.borrow();
            (s.status.clone(), s.skew_ms, s.error.clone(), s.busy)
        };
        let now = now_wall() + skew;
        let mut send: Option<(&'static str, Option<Value>, &'static str)> = None;
        let mut close_panel = false;
        let mut open_page: Option<Page> = None;
        // A setup page asked for.
        let pending = self.shared.borrow_mut().pending.take();
        if let Some(page) = pending {
            self.setup.open(
                if page == Page::Test {
                    Page::Settings
                } else {
                    page
                },
                token.clone(),
                ui.ctx(),
            );
            if page == Page::Test {
                self.setup.open_page_from_settings(Page::Test);
            }
        }
        if self.setup.is_open() {
            let sh = self.shared.clone();
            let c = ui.ctx().clone();
            let sink: StatusSink = Rc::new(move |text: String| {
                if let Ok(st) = serde_json::from_str::<Status>(&text) {
                    let generation = sh.borrow().generation;
                    set_status(&sh, generation, st);
                    c.request_repaint();
                }
            });
            let mut outcome = None;
            ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width() - 10.0);
                        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                        outcome = self
                            .setup
                            .ui(ui, status.as_ref(), token.clone(), video, &sink);
                    });
            });
            let configured = status.as_ref().is_some_and(|s| s.configured);
            match outcome {
                Some(Outcome::Done) => {
                    self.setup.close();
                    if !configured {
                        self.close();
                    }
                }
                Some(Outcome::Saved) => {
                    // Follow the door again: it may be newly set up.
                    let open = self.is_open();
                    self.probe(token.clone(), ui.ctx());
                    self.shared.borrow_mut().open = open;
                }
                Some(Outcome::Zigbee) => {
                    self.shared.borrow_mut().want_zigbee = true;
                    self.close();
                }
                None => {}
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.close();
            }
            return;
        }
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width() - 10.0);
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    let title = status
                        .as_ref()
                        .map_or("Garage door".to_string(), |s| s.name.clone());
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .font(theme::semibold(17.0))
                                .color(TEXT),
                        );
                        if busy {
                            ui.spinner();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let r = draw_pill(ui, "Close", Kind::Plain, true);
                            remember("close-panel", r.rect);
                            if r.clicked() {
                                close_panel = true;
                            }
                            if status.as_ref().is_some_and(|s| s.configured) {
                                let r = draw_pill(ui, "Settings", Kind::Plain, true);
                                remember("settings", r.rect);
                                if r.clicked() {
                                    open_page = Some(Page::Settings);
                                }
                            }
                        });
                    });
                    let Some(st) = status.clone() else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new("Loading").color(TEXT_2));
                        });
                        return;
                    };
                    hero(ui, &st, now);
                    if !st.tested {
                        ui.horizontal_wrapped(|ui| {
                            note(
                                ui,
                                "Argus doesn't close this door until the door test has passed.",
                                TEMP_WARM,
                            );
                            let r = draw_pill(ui, "Run the door test", Kind::Primary, true);
                            remember("run-test", r.rect);
                            if r.clicked() {
                                open_page = Some(Page::Test);
                            }
                        });
                    }
                    if let Some(f) = &st.fault
                        && st.phase != "closed"
                    {
                        note(ui, &f.message, ALERT);
                    }
                    camera(ui, &st, video);
                    // The main button.
                    if let Some(cmd) = self.main_button(ui, &st, now) {
                        send = Some((cmd, None, "POST"));
                    }
                    if let Some((e, at)) = &error
                        && now_ms() - at < 8000.0
                    {
                        note(ui, e, ALERT);
                    }
                    // Keep open: pauses left-open alerts and auto-close.
                    let snoozed = st.snooze_until_ms.filter(|u| *u > now);
                    if let Some(u) = snoozed {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Alerts and auto-close paused until {}",
                                    hm(u)
                                ))
                                .font(theme::regular(12.5))
                                .color(TEXT_2),
                            );
                            let r = draw_pill(ui, "Resume", Kind::Plain, true);
                            remember("resume", r.rect);
                            if r.clicked() {
                                send = Some(("snooze", None, "DELETE"));
                            }
                        });
                    } else if matches!(st.phase.as_str(), "open" | "opening") {
                        ui.horizontal_wrapped(|ui| {
                            let r = draw_pill(ui, "Keep open 1 h", Kind::Plain, true);
                            remember("keep-hour", r.rect);
                            if r.clicked() {
                                send = Some(("snooze", Some(json!({"minutes": 60})), "POST"));
                            }
                            let r = draw_pill(ui, "Keep open until morning", Kind::Plain, true);
                            remember("keep-morning", r.rect);
                            if r.clicked() {
                                send = Some(("snooze", Some(json!({"until": "morning"})), "POST"));
                            }
                        });
                    }
                    settings(ui, &st);
                    history(ui, &st, now);
                });
        });
        if let Some(page) = open_page {
            self.shared.borrow_mut().pending = Some(page);
            ui.ctx().request_repaint();
        }
        if let Some((cmd, body, method)) = send {
            self.send(&format!("/api/garage/{cmd}"), body, method, token, ui.ctx());
        }
        if close_panel || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close();
        }
    }

    /// The big button. Open and close are held for a second; stop and
    /// cancel are taps. Returns the command to send.
    fn main_button(&self, ui: &mut egui::Ui, st: &Status, now: f64) -> Option<&'static str> {
        let act = action(st);
        let (r, resp) = ui.allocate_exact_size(
            vec2(ui.available_width(), 56.0),
            if matches!(act, Action::None(_)) {
                Sense::hover()
            } else {
                Sense::click_and_drag()
            },
        );
        remember("main", r);
        let p = ui.painter();
        let radius = CornerRadius::same(12);
        let mut fire = None;
        let (label, sub, fill, text, border) = match &act {
            Action::Open => ("Hold to open", None, TEXT, BG, TEXT),
            Action::Close => ("Hold to close", None, TEXT, BG, TEXT),
            Action::Stop => ("Stop", None, SURFACE, TEXT, TEXT_2),
            Action::Cancel => {
                let a = st.armed.clone().unwrap_or_default();
                let left = duration(a.until_ms - now);
                (
                    "Cancel close",
                    Some(format!(
                        "{} · waiting for the doorway to clear · gives up in {left}",
                        if a.auto { "Auto-close" } else { "Close" }
                    )),
                    SURFACE,
                    TEXT,
                    ACCENT,
                )
            }
            Action::None(_) => ("Not available", None, SURFACE, TEXT_3, LINE),
        };
        p.rect_filled(r, radius, fill);
        p.rect_stroke(r, radius, Stroke::new(1.0, border), StrokeKind::Inside);
        p.text(
            pos2(
                r.center().x,
                r.center().y - if sub.is_some() { 8.0 } else { 0.0 },
            ),
            Align2::CENTER_CENTER,
            label,
            theme::semibold(16.0),
            text,
        );
        if let Some(sub) = &sub {
            p.text(
                pos2(r.center().x, r.center().y + 12.0),
                Align2::CENTER_CENTER,
                sub,
                theme::regular(11.5),
                TEXT_2,
            );
        }
        let mut sh = self.shared.borrow_mut();
        match act {
            Action::Open | Action::Close => {
                // On a touch screen egui turns a press held for 0.8 s into
                // a long touch (a right click) and lets go of the button,
                // so after the press starts, follow the finger itself.
                let still_held = sh.hold_since.is_some()
                    && ui.input(|i| {
                        i.pointer.primary_down()
                            && i.pointer.press_origin().is_some_and(|o| r.contains(o))
                            && i.pointer
                                .latest_pos()
                                .is_some_and(|at| r.expand(24.0).contains(at))
                    });
                if resp.is_pointer_button_down_on() || still_held {
                    let since = *sh.hold_since.get_or_insert(now_ms());
                    let frac = ((now_ms() - since) / HOLD_MS).min(1.0) as f32;
                    let bar = Rect::from_min_size(
                        pos2(r.left() + 12.0, r.bottom() - 7.0),
                        vec2((r.width() - 24.0) * frac, 3.0),
                    );
                    p.rect_filled(bar, CornerRadius::same(2), BG.gamma_multiply(0.6));
                    if frac >= 1.0 && !sh.held {
                        sh.held = true;
                        fire = Some(if act == Action::Open { "open" } else { "close" });
                    }
                    ui.ctx().request_repaint();
                } else {
                    sh.hold_since = None;
                    sh.held = false;
                }
            }
            Action::Stop if resp.clicked() => fire = Some("stop"),
            Action::Cancel if resp.clicked() => fire = Some("cancel"),
            _ => {}
        }
        drop(sh);
        let hint = match &act {
            Action::Open => "Hold for a second. A tap does nothing.".to_string(),
            Action::Close => format!(
                "Closes once the doorway has been clear for {}. Argus stops it if someone walks in.",
                duration(st.clear_ms.max(1000.0))
            ),
            Action::Stop => "Stop sends one more pulse to the switch.".into(),
            Action::Cancel => "The door closes by itself when the doorway clears.".into(),
            Action::None(why) => why.clone(),
        };
        note(ui, &hint, TEXT_3);
        fire
    }
}

/// Saves a status; false if it's for an old sign-in.
fn set_status(sh: &Rc<RefCell<Shared>>, generation: u64, st: Status) -> bool {
    let mut s = sh.borrow_mut();
    if s.generation != generation {
        return false;
    }
    if st.now_ms > 0.0 {
        s.skew_ms = st.now_ms - now_wall();
    }
    s.status = Some(st);
    true
}

/// The page's wall clock, Unix ms.
fn now_wall() -> f64 {
    js_sys::Date::now()
}

fn note(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .font(theme::regular(12.5))
                .color(color),
        )
        .wrap(),
    );
}

/// The state, large, with how long and who; a bar while it moves.
fn hero(ui: &mut egui::Ui, st: &Status, now: f64) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
    ui.painter().text(
        pos2(r.left(), r.center().y),
        Align2::LEFT_CENTER,
        headline(st),
        theme::semibold(36.0),
        tone_color(tone(st)),
    );
    let mut line = Vec::new();
    match (st.phase.as_str(), &st.moving) {
        ("opening" | "closing", Some(m)) => {
            line.push(time_left(m, st.travel_ms, now));
            line.push(m.by.clone());
        }
        (_, _) => {
            if let Some(since) = st.since_ms {
                if st.phase == "open" {
                    line.push(format!("for {}", duration(now - since)));
                }
                line.push(format!("since {}", hm(since)));
            }
            if let Some(e) = st
                .log
                .iter()
                .find(|e| e.what == "opened" || e.what == "closed")
                && matches!(
                    (st.phase.as_str(), e.what.as_str()),
                    ("open", "opened") | ("closed", "closed")
                )
            {
                line.push(e.by.clone());
            }
        }
    }
    if !line.is_empty() {
        note(ui, &line.join(" · "), TEXT_2);
    }
    if let Some(m) = &st.moving {
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(bar, CornerRadius::same(2), LINE);
        let f = progress(m, st.travel_ms, now);
        p.rect_filled(
            Rect::from_min_size(bar.min, vec2(bar.width() * f, bar.height())),
            CornerRadius::same(2),
            TEMP_WARM,
        );
        ui.ctx().request_repaint();
    }
}

/// The garage camera, live, with the doorway zone and what's in it.
fn camera(ui: &mut egui::Ui, st: &Status, video: Option<(egui::TextureId, (u32, u32))>) {
    if st.camera.is_none() {
        note(
            ui,
            "No camera is set for the doorway, so Argus won't close the door.",
            TEXT_3,
        );
        return;
    }
    let w = ui.available_width();
    let aspect = video.map_or(16.0 / 9.0, |(_, (vw, vh))| vw as f32 / vh.max(1) as f32);
    let h = (w / aspect).min(300.0);
    let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();
    let radius = CornerRadius::same(theme::TILE_RADIUS);
    p.rect_filled(r, radius, SURFACE);
    let pic = match video {
        Some((tex, (vw, vh))) => {
            let (x, y, fw, fh) = crate::layout::fit(r.width(), r.height(), vw as f32 / vh as f32);
            let pr = Rect::from_min_size(r.min + vec2(x, y), vec2(fw, fh));
            egui::Image::new((tex, pr.size()))
                .corner_radius(radius)
                .paint_at(ui, pr);
            Some(pr)
        }
        None => {
            p.text(
                r.center(),
                Align2::CENTER_CENTER,
                "Connecting to the camera…",
                theme::regular(12.5),
                TEXT_3,
            );
            None
        }
    };
    let p = ui.painter();
    if let Some(pr) = pic {
        let frac = |b: [f32; 4]| {
            Rect::from_min_max(
                pos2(pr.left() + b[0] * pr.width(), pr.top() + b[1] * pr.height()),
                pos2(pr.left() + b[2] * pr.width(), pr.top() + b[3] * pr.height()),
            )
        };
        if let Some(z) = st.doorway_box.filter(|z| *z != [0.0, 0.0, 1.0, 1.0]) {
            let zr = frac(z).shrink(1.0);
            let pts = vec![
                zr.left_top(),
                zr.right_top(),
                zr.right_bottom(),
                zr.left_bottom(),
                zr.left_top(),
            ];
            p.extend(Shape::dashed_line(
                &pts,
                Stroke::new(1.2, ACCENT.gamma_multiply(0.8)),
                6.0,
                5.0,
            ));
        }
        if let Some(b) = st.blocker_box {
            let br = frac(b);
            p.rect_stroke(
                br,
                CornerRadius::same(3),
                Stroke::new(2.0, PERSON),
                StrokeKind::Outside,
            );
            if let Some(label) = &st.doorway.label {
                let t = format!("{label} {:.0}%", st.doorway.score.unwrap_or(0.0) * 100.0);
                let g = p.layout_no_wrap(t, theme::mono(11.0), BG);
                let tr = Rect::from_min_size(
                    pos2(br.left() - 2.0, (br.top() - g.size().y - 6.0).max(pr.top())),
                    g.size() + vec2(10.0, 4.0),
                );
                p.rect_filled(tr, CornerRadius::same(3), PERSON);
                p.galley(tr.min + vec2(5.0, 2.0), g, BG);
            }
        }
    }
    // The camera's name, like a tile.
    let name = st.camera.clone().unwrap_or_default();
    let g = p.layout_no_wrap(name, theme::mono(11.0), TEXT);
    let lr = Rect::from_min_size(r.min + vec2(10.0, 10.0), g.size() + vec2(22.0, 8.0));
    p.rect_filled(lr, CornerRadius::same(4), BG.gamma_multiply(0.8));
    p.circle_filled(pos2(lr.left() + 9.0, lr.center().y), 3.0, ALERT);
    p.galley(pos2(lr.left() + 17.0, lr.top() + 4.0), g, TEXT);
    // What the doorway check says.
    let (text, good) = doorway_text(&st.doorway);
    let (dot, color) = match good {
        Some(true) => (GOOD, TEXT),
        Some(false) => (ALERT, TEXT),
        None => (TEXT_3, TEXT_2),
    };
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
    let p = ui.painter();
    p.circle_filled(pos2(row.left() + 5.0, row.center().y), 4.0, dot);
    let g = p.layout(text, theme::regular(13.0), color, row.width() - 16.0);
    p.galley(
        pos2(row.left() + 16.0, row.center().y - g.size().y / 2.0),
        g,
        color,
    );
}

/// Settings in short: auto-close, alerts, devices.
fn settings(ui: &mut egui::Ui, st: &Status) {
    ui.add_space(4.0);
    let auto = match (&st.auto_close_at, st.auto_close_empty_minutes) {
        (Some(at), Some(m)) => format!("{at} if open · after {m} min empty"),
        (Some(at), None) => format!("{at} if still open"),
        (None, Some(m)) => format!("after {m} min with no one there"),
        (None, None) => "off".into(),
    };
    let left_open = if st.left_open_minutes == 0 {
        "off".to_string()
    } else {
        format!("after {} min", st.left_open_minutes)
    };
    let sensor = match (st.sensor_online, st.sensor_battery) {
        (false, _) => "offline".to_string(),
        (true, Some(b)) => format!("battery {b:.0}%"),
        (true, None) => "online".to_string(),
    };
    let rows = [
        ("Auto-close", auto),
        ("Left-open alert", left_open),
        (
            "Night alerts",
            if st.night.is_empty() {
                "off".into()
            } else {
                st.night.clone()
            },
        ),
        ("Door sensor", sensor),
        (
            "Switch",
            if st.switch_online {
                "online"
            } else {
                "offline"
            }
            .into(),
        ),
    ];
    for (k, v) in rows {
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
        let p = ui.painter();
        p.text(
            r.left_center(),
            Align2::LEFT_CENTER,
            k,
            theme::regular(12.5),
            TEXT_2,
        );
        let bad = v == "offline";
        p.text(
            r.right_center(),
            Align2::RIGHT_CENTER,
            v,
            theme::regular(12.5),
            if bad { ALERT } else { TEXT },
        );
    }
}

/// The movement log, newest first, grouped by day.
fn history(ui: &mut egui::Ui, st: &Status, now: f64) {
    if st.log.is_empty() {
        return;
    }
    let mut day = String::new();
    for e in st.log.iter().take(20) {
        let d = day_label(e.at_ms, now);
        if d != day {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(d.to_uppercase())
                    .font(theme::mono(11.0))
                    .color(TEXT_3),
            );
            day = d;
        }
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
        let p = ui.painter();
        p.hline(r.x_range(), r.top() + 0.5, Stroke::new(1.0, LINE));
        p.text(
            pos2(r.left(), r.center().y),
            Align2::LEFT_CENTER,
            hm(e.at_ms),
            theme::mono(12.0),
            TEXT_2,
        );
        let color = match e.what.as_str() {
            "opened" => TEMP_WARM,
            "closed" => TEXT,
            _ => ALERT,
        };
        p.text(
            pos2(r.left() + 56.0, r.top() + 13.0),
            Align2::LEFT_CENTER,
            what_text(&e.what),
            theme::regular(13.5),
            color,
        );
        p.text(
            pos2(r.left() + 56.0, r.top() + 29.0),
            Align2::LEFT_CENTER,
            &e.by,
            theme::regular(11.5),
            TEXT_2,
        );
    }
}

/// The door glyph: a roof line over a door with slats (open: fewer).
fn glyph(p: &egui::Painter, c: egui::Pos2, s: f32, open: bool, color: Color32) {
    let st = Stroke::new(1.3, color);
    let pt = |x: f32, y: f32| pos2(c.x + x * s, c.y + y * s);
    p.add(Shape::line(
        vec![
            pt(-1.0, -0.2),
            pt(0.0, -1.0),
            pt(1.0, -0.2),
            pt(1.0, 1.0),
            pt(-1.0, 1.0),
            pt(-1.0, -0.2),
        ],
        st,
    ));
    let ys: &[f32] = if open { &[-0.05] } else { &[-0.05, 0.3, 0.65] };
    for y in ys {
        p.line_segment([pt(-0.6, *y), pt(0.6, *y)], st);
    }
}

/// The top bar's Garage pill: the door glyph, and on wider screens the
/// state ("open 14m"). Returns whether it was clicked.
pub fn bar_pill(
    ui: &egui::Ui,
    rect: Rect,
    id: egui::Id,
    active: bool,
    state: &(String, Color32),
    compact: bool,
) -> bool {
    let resp = ui.interact(rect, id, Sense::click());
    let p = ui.painter();
    let (text, dot) = state;
    let warn = *dot != TEXT_3;
    p.rect_filled(rect, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::PILL_RADIUS),
        Stroke::new(
            1.0,
            if resp.hovered() || active {
                ACCENT
            } else if warn {
                *dot
            } else {
                LINE
            },
        ),
        StrokeKind::Inside,
    );
    let cy = rect.center().y;
    let open = text.starts_with("open") || text == "opening" || text == "closing";
    if compact {
        glyph(
            p,
            pos2(rect.center().x, cy),
            6.0,
            open,
            if warn { *dot } else { TEXT_2 },
        );
        return resp.clicked();
    }
    let color = if resp.hovered() || active {
        TEXT
    } else {
        TEXT_2
    };
    glyph(
        p,
        pos2(rect.left() + 16.0, cy),
        5.5,
        open,
        if warn { *dot } else { color },
    );
    let l = p.text(
        pos2(rect.left() + 28.0, cy),
        Align2::LEFT_CENTER,
        "Garage",
        theme::regular(12.5),
        color,
    );
    p.text(
        pos2(l.right() + 6.0, cy),
        Align2::LEFT_CENTER,
        text,
        theme::mono(11.5),
        if warn { *dot } else { TEXT_2 },
    );
    resp.clicked()
}

/// How wide the pill is for this state.
pub fn pill_width(ui: &egui::Ui, state: &(String, Color32), compact: bool) -> f32 {
    if compact {
        return 40.0;
    }
    let p = ui.painter();
    let l = p
        .layout_no_wrap("Garage".into(), theme::regular(12.5), TEXT)
        .size()
        .x;
    let v = p
        .layout_no_wrap(state.0.clone(), theme::mono(11.5), TEXT)
        .size()
        .x;
    28.0 + l + 6.0 + v + 14.0
}
