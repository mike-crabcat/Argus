//! Setting the garage door up, in the garage panel: four pages (Devices,
//! Doorway, Test, Alerts) the first time, then a Settings page whose rows
//! open the same pages one at a time.
//!
//! Only the computer (the main token) can change anything; phones see the
//! Settings page read-only. The server checks and applies each save at
//! once (see the server's `garage::setup`).

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Rect, Sense, Shape, Stroke, StrokeKind, pos2, vec2,
};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{get_text, request, sleep_ms};
use crate::garage::{
    Detections, Grip, Settings, Status, channel_label, drag_zone, overlaps, preview_doorway,
    stop_text, valid_hm, valid_span, value_text,
};

const GOOD: Color32 = Color32::from_rgb(0x7F, 0xC8, 0xA9);
const PERSON: Color32 = Color32::from_rgb(0xF4, 0xA2, 0x61);
const ANIMAL: Color32 = Color32::from_rgb(0xB4, 0xA7, 0xF5);
const WARM: Color32 = theme::TEMP_WARM;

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

/// Buttons drawn this frame, for scripts.
pub fn buttons() -> Vec<(String, [f32; 4])> {
    BUTTONS.with(|b| b.borrow().clone())
}

/// Takes a `GET /api/garage` body (a test step's answer), so the door
/// panel shows it at once.
pub type StatusSink = Rc<dyn Fn(String)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Devices,
    Doorway,
    Test,
    Alerts,
    Settings,
}

impl Page {
    fn name(self) -> &'static str {
        match self {
            Page::Devices => "devices",
            Page::Doorway => "doorway",
            Page::Test => "test",
            Page::Alerts => "alerts",
            Page::Settings => "settings",
        }
    }
}

/// What the panel should do after a frame of the setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Back to the door.
    Done,
    /// Saved: follow the door again (it may be newly set up).
    Saved,
    /// Open the Zigbee panel (to pair a device).
    Zigbee,
}

/// The text fields of the Alerts page.
#[derive(Default, Clone)]
struct Texts {
    name: String,
    left_open: String,
    night: String,
    auto_at: String,
    auto_empty: String,
    on_left_open: bool,
    on_night: bool,
    on_auto_at: bool,
    on_auto_empty: bool,
}

#[derive(Default)]
struct Shared {
    settings: Option<Settings>,
    /// The settings being edited, as JSON.
    draft: Value,
    texts: Texts,
    page: Option<Page>,
    /// Opened from the Settings page: one page, then back.
    from_settings: bool,
    error: Option<String>,
    busy: bool,
    detections: Option<Detections>,
    /// The camera detections are followed for.
    det_camera: Option<String>,
    /// A zone drag: what moves, where it started, the zone then.
    drag: Option<(Grip, egui::Pos2, [f32; 4])>,
    confirm_remove: bool,
    generation: u64,
}

#[derive(Default)]
pub struct Setup {
    sh: Rc<RefCell<Shared>>,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_owned()
}

fn n(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

fn zone_of(v: &Value) -> [f32; 4] {
    let z: Vec<f32> = v
        .get("doorway")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_f64())
                .map(|x| x as f32)
                .collect()
        })
        .unwrap_or_default();
    if z.len() == 4 {
        [z[0], z[1], z[2], z[3]]
    } else {
        [0.0, 0.0, 1.0, 1.0]
    }
}

fn block_of(v: &Value) -> Vec<String> {
    v.get("block")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

impl Texts {
    fn from(v: &Value) -> Texts {
        let left = n(v, "left_open_minutes").unwrap_or(15);
        let night = s(v, "night");
        let at = s(v, "auto_close_at");
        let empty = n(v, "auto_close_empty_minutes");
        Texts {
            name: s(v, "name"),
            left_open: if left == 0 {
                "15".into()
            } else {
                left.to_string()
            },
            on_left_open: left > 0,
            night: if night.is_empty() {
                "22:00-06:00".into()
            } else {
                night.clone()
            },
            on_night: !night.is_empty(),
            auto_at: if at.is_empty() {
                "22:00".into()
            } else {
                at.clone()
            },
            on_auto_at: !at.is_empty(),
            auto_empty: empty.unwrap_or(30).to_string(),
            on_auto_empty: empty.is_some(),
        }
    }

    /// Writes the fields into `v`; the first problem, if any.
    fn apply(&self, v: &mut Value) -> Result<(), String> {
        let name = self.name.trim();
        v["name"] = json!(if name.is_empty() { "Garage door" } else { name });
        let minutes = |t: &str, what: &str| -> Result<u64, String> {
            t.trim()
                .parse::<u64>()
                .ok()
                .filter(|m| (1..=24 * 60).contains(m))
                .ok_or_else(|| format!("{what}: minutes, 1 to 1440."))
        };
        v["left_open_minutes"] = json!(if self.on_left_open {
            minutes(&self.left_open, "Left open")?
        } else {
            0
        });
        if self.on_night && !valid_span(&self.night) {
            return Err("Night hours look like 22:00-06:00.".into());
        }
        v["night"] = json!(if self.on_night { self.night.trim() } else { "" });
        if self.on_auto_at && !valid_hm(&self.auto_at) {
            return Err("Auto-close time looks like 22:00.".into());
        }
        v["auto_close_at"] = if self.on_auto_at {
            json!(self.auto_at.trim())
        } else {
            Value::Null
        };
        v["auto_close_empty_minutes"] = if self.on_auto_empty {
            json!(minutes(&self.auto_empty, "Auto-close when empty")?)
        } else {
            Value::Null
        };
        Ok(())
    }
}

impl Setup {
    pub fn is_open(&self) -> bool {
        self.sh.borrow().page.is_some()
    }

    pub fn close(&mut self) {
        let mut s = self.sh.borrow_mut();
        s.page = None;
        s.generation += 1;
        s.drag = None;
    }

    /// The camera the page shows, if any.
    pub fn camera(&self) -> Option<String> {
        let s = self.sh.borrow();
        match s.page {
            Some(Page::Doorway | Page::Test) => s
                .draft
                .get("camera")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        }
    }

    pub fn stats(&self) -> Value {
        let s = self.sh.borrow();
        json!({
            "page": s.page.map(Page::name),
            "error": s.error,
            "busy": s.busy,
            "draft": s.draft,
            "loaded": s.settings.is_some(),
        })
    }

    /// Opens a page: the wizard from Devices for a new garage, or the
    /// Settings page.
    pub fn open(&mut self, page: Page, token: Option<String>, ctx: &egui::Context) {
        {
            let mut s = self.sh.borrow_mut();
            s.generation += 1;
            s.page = Some(page);
            s.from_settings = false;
            s.error = None;
            s.confirm_remove = false;
        }
        self.follow(token, ctx);
    }

    /// From the Settings page: one page, then back.
    pub fn open_page_from_settings(&mut self, page: Page) {
        let mut s = self.sh.borrow_mut();
        s.page = Some(page);
        s.from_settings = true;
    }

    /// Follows the settings (live device values) while a page is open, and
    /// detections on the page's camera.
    fn follow(&self, token: Option<String>, ctx: &egui::Context) {
        let generation = self.sh.borrow().generation;
        let (sh, c) = (self.sh.clone(), ctx.clone());
        let t = token.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let mut first = true;
            loop {
                if sh.borrow().generation != generation {
                    return;
                }
                if let Ok(body) = get_text("/api/garage/settings", t.as_deref()).await
                    && let Ok(st) = serde_json::from_str::<Settings>(&body)
                {
                    let mut s = sh.borrow_mut();
                    if s.generation != generation {
                        return;
                    }
                    if first {
                        let draft = st.config.clone().unwrap_or_else(|| st.defaults.clone());
                        s.texts = Texts::from(&draft);
                        s.draft = draft;
                        first = false;
                    }
                    s.settings = Some(st);
                    drop(s);
                    c.request_repaint();
                }
                sleep_ms(2000).await;
            }
        });
        let (sh, c) = (self.sh.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            loop {
                if sh.borrow().generation != generation {
                    return;
                }
                let cam = {
                    let s = sh.borrow();
                    match s.page {
                        Some(Page::Doorway | Page::Test) => s
                            .draft
                            .get("camera")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        _ => None,
                    }
                };
                match cam {
                    Some(cam) => {
                        let path = format!("/api/garage/detections/{cam}");
                        if let Ok(body) = get_text(&path, token.as_deref()).await
                            && let Ok(d) = serde_json::from_str::<Detections>(&body)
                        {
                            let mut s = sh.borrow_mut();
                            if s.generation != generation {
                                return;
                            }
                            s.detections = Some(d);
                            s.det_camera = Some(cam);
                            drop(s);
                            c.request_repaint();
                        }
                        sleep_ms(400).await;
                    }
                    None => sleep_ms(1000).await,
                }
            }
        });
    }

    /// Sends a request; on success `then` gets the body.
    fn send(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
        token: Option<String>,
        ctx: &egui::Context,
        then: impl FnOnce(&mut Shared, String) + 'static,
    ) {
        let (sh, ctx) = (self.sh.clone(), ctx.clone());
        let generation = {
            let mut s = sh.borrow_mut();
            s.busy = true;
            s.error = None;
            s.generation
        };
        wasm_bindgen_futures::spawn_local(async move {
            let body = body.map(|b| b.to_string());
            let r = request(method, &path, body.as_deref(), token.as_deref()).await;
            let mut s = sh.borrow_mut();
            if s.generation != generation {
                return;
            }
            s.busy = false;
            match r {
                Ok(text) => then(&mut s, text),
                Err(e) => s.error = Some(e),
            }
            drop(s);
            ctx.request_repaint();
        });
    }

    /// Saves the draft; then goes to `next` (None: back to Settings, or
    /// done).
    fn save(&self, next: Option<Page>, token: Option<String>, ctx: &egui::Context) {
        let draft = self.sh.borrow().draft.clone();
        self.send(
            "PUT",
            "/api/garage/settings".into(),
            Some(draft),
            token,
            ctx,
            move |s, text| {
                if let Ok(st) = serde_json::from_str::<Settings>(&text) {
                    if let Some(c) = &st.config {
                        s.draft = c.clone();
                    }
                    s.settings = Some(st);
                }
                s.page = next.or(if s.from_settings {
                    Some(Page::Settings)
                } else {
                    None
                });
                s.from_settings = s.page != Some(Page::Settings) && s.from_settings;
            },
        );
    }

    /// The page, in the garage panel. `status`: the door now.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        status: Option<&Status>,
        token: Option<String>,
        video: Option<(egui::TextureId, (u32, u32))>,
        on_status: &StatusSink,
    ) -> Option<Outcome> {
        BUTTONS.with(|b| b.borrow_mut().clear());
        let page = self.sh.borrow().page?;
        let mut out = None;
        let (busy, error, loaded) = {
            let s = self.sh.borrow();
            (s.busy, s.error.clone(), s.settings.is_some())
        };
        // Header.
        ui.horizontal(|ui| {
            let title = if page == Page::Settings {
                "Garage settings"
            } else {
                "Set up garage door"
            };
            ui.label(
                egui::RichText::new(title)
                    .font(theme::semibold(17.0))
                    .color(TEXT),
            );
            if busy {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let configured = status.is_some_and(|s| s.configured);
                let label = if configured { "Back" } else { "Close" };
                let r = draw_pill(ui, label, Kind::Plain, true);
                remember("setup-close", r.rect);
                if r.clicked() {
                    out = Some(Outcome::Done);
                }
            });
        });
        if !loaded {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(egui::RichText::new("Loading").color(TEXT_2));
            });
            return out;
        }
        let from_settings = self.sh.borrow().from_settings;
        if page != Page::Settings && !from_settings {
            stepper(ui, page);
        }
        let ctx = ui.ctx().clone();
        let r = match page {
            Page::Devices => self.devices(ui, &token, &ctx),
            Page::Doorway => self.doorway(ui, &token, &ctx, video),
            Page::Test => self.test(ui, status, &token, &ctx, video, on_status),
            Page::Alerts => self.alerts(ui, &token, &ctx),
            Page::Settings => self.settings_page(ui, status, &token, &ctx),
        };
        if r.is_some() {
            out = r;
        }
        if let Some(e) = error {
            note(ui, &e, ALERT);
        }
        out
    }

    fn back_next(
        &self,
        ui: &mut egui::Ui,
        back: Option<Page>,
        next_label: &str,
        ready: bool,
    ) -> (bool, bool) {
        ui.add_space(6.0);
        let (mut b, mut nx) = (false, false);
        let from_settings = self.sh.borrow().from_settings;
        ui.horizontal(|ui| {
            if from_settings {
                let r = draw_pill(ui, "Cancel", Kind::Plain, true);
                remember("cancel", r.rect);
                b = r.clicked();
            } else if back.is_some() {
                let r = draw_pill(ui, "Back", Kind::Plain, true);
                remember("back", r.rect);
                b = r.clicked();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if from_settings { "Save" } else { next_label };
                let r = draw_pill(ui, label, Kind::Primary, ready);
                remember("next", r.rect);
                nx = r.clicked();
            });
        });
        if b {
            let mut s = self.sh.borrow_mut();
            s.error = None;
            if s.from_settings {
                s.page = Some(Page::Settings);
                s.from_settings = false;
                s.draft = s
                    .settings
                    .as_ref()
                    .and_then(|x| x.config.clone())
                    .unwrap_or_default();
                s.texts = Texts::from(&s.draft);
            } else {
                s.page = back;
            }
        }
        (b, nx)
    }

    // ----- Devices

    fn devices(
        &self,
        ui: &mut egui::Ui,
        token: &Option<String>,
        ctx: &egui::Context,
    ) -> Option<Outcome> {
        let mut out = None;
        let st = self.sh.borrow().settings.clone().unwrap_or_default();
        let draft = self.sh.borrow().draft.clone();
        heading(
            ui,
            "Which devices run the door?",
            "Pick the switch wired to the opener and the sensor on the door. Only devices that can do the job are listed.",
        );
        section(ui, "Switch · pulses the opener");
        let sw = s(&draft, "switch");
        let prop = s(&draft, "switch_property");
        let mut pick: Option<(String, Option<crate::garage::Channel>)> = None;
        if st.switches.is_empty() {
            note(ui, "No switches paired yet.", TEXT_3);
        }
        for d in &st.switches {
            let on = d.ieee == sw;
            let sub = [d.vendor.clone(), d.model.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            let right = if d.channels.len() > 1 {
                format!("{} channels", d.channels.len())
            } else {
                format!(
                    "now {}",
                    value_text(
                        &d.channels
                            .first()
                            .map(|c| c.value.clone())
                            .unwrap_or_default()
                    )
                )
            };
            let r = radio_row(ui, on, &d.name, &sub, &right, None);
            remember(&format!("switch:{}", d.name), r.rect);
            if r.clicked() {
                pick = Some((
                    d.ieee.clone(),
                    (d.channels.len() == 1).then(|| d.channels[0].clone()),
                ));
            }
            if on && d.channels.len() > 1 {
                // The channels, four to a row.
                let count = d.channels.len();
                let cols = 4.min(count);
                let gap = 6.0;
                let indent = 22.0;
                let w = (ui.available_width() - indent - gap * (cols as f32 - 1.0)) / cols as f32;
                for row in d.channels.chunks(cols).enumerate() {
                    let (ri, chans) = row;
                    ui.horizontal(|ui| {
                        ui.add_space(indent);
                        ui.spacing_mut().item_spacing.x = gap;
                        for (ci, c) in chans.iter().enumerate() {
                            let i = ri * cols + ci;
                            let sel = c.property == prop;
                            let (r, resp) = ui.allocate_exact_size(vec2(w, 44.0), Sense::click());
                            remember(&format!("channel:{i}"), r);
                            let p = ui.painter();
                            p.rect_filled(
                                r,
                                CornerRadius::same(6),
                                if sel {
                                    ACCENT.gamma_multiply(0.12)
                                } else {
                                    SURFACE
                                },
                            );
                            p.rect_stroke(
                                r,
                                CornerRadius::same(6),
                                Stroke::new(1.0, if sel || resp.hovered() { ACCENT } else { LINE }),
                                StrokeKind::Inside,
                            );
                            p.text(
                                r.left_top() + vec2(9.0, 8.0),
                                Align2::LEFT_TOP,
                                channel_label(c, i, count),
                                theme::regular(12.0),
                                if sel { TEXT } else { TEXT_2 },
                            );
                            p.text(
                                r.left_bottom() + vec2(9.0, -8.0),
                                Align2::LEFT_BOTTOM,
                                format!("now {}", value_text(&c.value)),
                                theme::mono(10.5),
                                if sel { ACCENT } else { TEXT_3 },
                            );
                            if resp.clicked() {
                                pick = Some((d.ieee.clone(), Some(c.clone())));
                            }
                        }
                    });
                }
                note(
                    ui,
                    "Pick the channel wired to the opener. Argus only ever switches that one; the others keep working as before.",
                    TEXT_3,
                );
            }
        }
        if let Some((ieee, ch)) = pick {
            let mut s = self.sh.borrow_mut();
            s.draft["switch"] = json!(ieee);
            match ch {
                Some(c) => {
                    s.draft["switch_property"] = json!(c.property);
                    s.draft["on"] = c.on;
                    s.draft["off"] = c.off;
                }
                None => s.draft["switch_property"] = json!(""),
            }
        }
        ui.add_space(4.0);
        section(ui, "Door sensor · says shut or not");
        let sensor = s(&draft, "sensor");
        if st.sensors.is_empty() {
            note(ui, "No door sensors paired yet.", TEXT_3);
        }
        let mut pick_sensor = None;
        for d in &st.sensors {
            let on = d.ieee == sensor;
            let mut sub = [d.vendor.clone(), d.model.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(b) = d.battery {
                sub = format!("{sub} · battery {b:.0}%");
            }
            let (right, rc) = match d.closed {
                Some(true) => ("now SHUT", Some(GOOD)),
                Some(false) => ("now OPEN", Some(WARM)),
                None => ("no reading", None),
            };
            let r = radio_row(ui, on, &d.name, &sub, right, rc);
            remember(&format!("sensor:{}", d.name), r.rect);
            if r.clicked() {
                pick_sensor = Some(d.clone());
            }
        }
        if let Some(d) = pick_sensor {
            let mut s = self.sh.borrow_mut();
            s.draft["sensor"] = json!(d.ieee);
            s.draft["sensor_property"] = json!(d.property);
            s.draft["closed_value"] = d.closed_value;
        }
        if !sensor.is_empty() {
            note(
                ui,
                "Check it's the right one: open the door at the wall and watch its row change.",
                TEXT_3,
            );
        }
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Not listed?")
                    .font(theme::regular(12.5))
                    .color(TEXT_2),
            );
            let r = draw_pill(ui, "Pair it in the Zigbee panel", Kind::Plain, true);
            remember("zigbee", r.rect);
            if r.clicked() {
                out = Some(Outcome::Zigbee);
            }
        });
        let draft = self.sh.borrow().draft.clone();
        let ready = !s(&draft, "switch").is_empty()
            && !s(&draft, "switch_property").is_empty()
            && !s(&draft, "sensor").is_empty();
        let (_, next) = self.back_next(ui, None, "Next", ready);
        if next {
            if self.sh.borrow().from_settings {
                self.save(None, token.clone(), ctx);
            } else {
                self.sh.borrow_mut().page = Some(Page::Doorway);
            }
        }
        out
    }

    // ----- Doorway

    fn doorway(
        &self,
        ui: &mut egui::Ui,
        token: &Option<String>,
        ctx: &egui::Context,
        video: Option<(egui::TextureId, (u32, u32))>,
    ) -> Option<Outcome> {
        let st = self.sh.borrow().settings.clone().unwrap_or_default();
        let draft = self.sh.borrow().draft.clone();
        heading(
            ui,
            "Which camera watches the doorway?",
            "Argus checks this camera before every close. No camera, no closing from the app.",
        );
        section(ui, "Camera");
        let cam = s(&draft, "camera");
        let mut pick: Option<Option<String>> = None;
        ui.horizontal_wrapped(|ui| {
            for c in &st.cameras {
                let r = chip(ui, &c.name, c.name == cam, ACCENT, true);
                remember(&format!("camera:{}", c.name), r.rect);
                if r.clicked() {
                    pick = Some(Some(c.name.clone()));
                }
            }
            let r = chip(ui, "none", cam.is_empty(), TEXT_2, true);
            remember("camera:none", r.rect);
            if r.clicked() {
                pick = Some(None);
            }
        });
        if let Some(p) = pick {
            let mut s = self.sh.borrow_mut();
            s.draft["camera"] = p.clone().map_or(Value::Null, |c| json!(c));
            s.detections = None;
            drop(s);
            // Detection on the picked camera now, so the doorway shows live.
            if let Some(c) = p
                && st.detection_model
                && !st.cameras.iter().any(|x| x.name == c && x.detecting)
            {
                self.send(
                    "POST",
                    format!("/api/garage/detections/{c}"),
                    None,
                    token.clone(),
                    ctx,
                    |_, _| {},
                );
            }
        }
        let draft = self.sh.borrow().draft.clone();
        let cam = s(&draft, "camera");
        if cam.is_empty() {
            note(
                ui,
                "Without a camera, Argus can open the door but never closes it. Use the wall button to close.",
                WARM,
            );
        } else {
            if !st.detection_model {
                note(
                    ui,
                    "Detection has no model ([detect] model in argus.toml), so Argus can't check the doorway and won't close the door.",
                    WARM,
                );
            }
            // The picture, with the zone to drag.
            let dets = self
                .sh
                .borrow()
                .detections
                .clone()
                .filter(|_| self.sh.borrow().det_camera.as_deref() == Some(&cam));
            let zone = zone_of(&draft);
            let block = block_of(&draft);
            let min = draft
                .get("min_score")
                .and_then(Value::as_f64)
                .unwrap_or(0.4) as f32;
            if let Some(z) = self.picture(ui, &cam, video, zone, dets.as_ref(), &block, min, true) {
                self.sh.borrow_mut().draft["doorway"] = json!(z);
            }
            note(
                ui,
                "Drag the corners to cover the doorway and the floor under the door. Be generous: anything in the box stops a close.",
                TEXT_2,
            );
            ui.horizontal(|ui| {
                let r = draw_pill(ui, "Whole picture", Kind::Plain, true);
                remember("zone-reset", r.rect);
                if r.clicked() {
                    self.sh.borrow_mut().draft["doorway"] = json!([0.0, 0.0, 1.0, 1.0]);
                }
            });
            section(ui, "These stop a close");
            let mut toggle_label = None;
            ui.horizontal_wrapped(|ui| {
                for (label, color) in [("person", PERSON), ("animal", ANIMAL), ("vehicle", GOOD)] {
                    let on = block.iter().any(|b| b == label);
                    let r = chip(ui, label, on, color, true);
                    remember(&format!("block:{label}"), r.rect);
                    if r.clicked() {
                        toggle_label = Some(label);
                    }
                }
            });
            if let Some(l) = toggle_label {
                let mut b = block.clone();
                if let Some(i) = b.iter().position(|x| x == l) {
                    b.remove(i);
                } else {
                    b.push(l.to_owned());
                }
                self.sh.borrow_mut().draft["block"] = json!(b);
            }
            if !block.iter().any(|b| b == "person") {
                note(ui, "People don't stop a close. Are you sure?", ALERT);
            }
        }
        let ready = !s(&draft, "switch").is_empty();
        let label = if self.sh.borrow().from_settings {
            "Save"
        } else {
            "Save and test"
        };
        let (_, next) = self.back_next(ui, Some(Page::Devices), label, ready);
        if next {
            let next_page = if self.sh.borrow().from_settings {
                None
            } else {
                Some(Page::Test)
            };
            self.save(next_page, token.clone(), ctx);
        }
        None
    }

    /// The camera picture with the doorway zone (draggable when
    /// `editable`) and what detection sees. Returns a changed zone.
    #[allow(clippy::too_many_arguments)]
    fn picture(
        &self,
        ui: &mut egui::Ui,
        cam: &str,
        video: Option<(egui::TextureId, (u32, u32))>,
        zone: [f32; 4],
        dets: Option<&Detections>,
        block: &[String],
        min_score: f32,
        editable: bool,
    ) -> Option<[f32; 4]> {
        let w = ui.available_width();
        let aspect = video.map_or(16.0 / 9.0, |(_, (vw, vh))| vw as f32 / vh.max(1) as f32);
        let h = (w / aspect).min(320.0);
        let (r, resp) = ui.allocate_exact_size(
            vec2(w, h),
            if editable {
                Sense::click_and_drag()
            } else {
                Sense::hover()
            },
        );
        remember("picture", r);
        let radius = CornerRadius::same(theme::TILE_RADIUS);
        ui.painter().rect_filled(r, radius, SURFACE);
        let pr = match video {
            Some((tex, (vw, vh))) => {
                let (x, y, fw, fh) =
                    crate::layout::fit(r.width(), r.height(), vw as f32 / vh.max(1) as f32);
                let pr = Rect::from_min_size(r.min + vec2(x, y), vec2(fw, fh));
                egui::Image::new((tex, pr.size()))
                    .corner_radius(radius)
                    .paint_at(ui, pr);
                pr
            }
            None => {
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    "Connecting to the camera…",
                    theme::regular(12.5),
                    TEXT_3,
                );
                r
            }
        };
        let frac = |b: [f32; 4]| {
            Rect::from_min_max(
                pos2(pr.left() + b[0] * pr.width(), pr.top() + b[1] * pr.height()),
                pos2(pr.left() + b[2] * pr.width(), pr.top() + b[3] * pr.height()),
            )
        };
        let mut new = None;
        if editable {
            if resp.drag_started()
                && let Some(at) = ui
                    .input(|i| i.pointer.press_origin())
                    .or(resp.interact_pointer_pos())
            {
                let zr = frac(zone);
                let near = |a: f32, b: f32| (a - b).abs() < 14.0;
                let (l, rr) = (near(at.x, zr.left()), near(at.x, zr.right()));
                let (t, b) = (near(at.y, zr.top()), near(at.y, zr.bottom()));
                let inside_x = at.x > zr.left() - 14.0 && at.x < zr.right() + 14.0;
                let inside_y = at.y > zr.top() - 14.0 && at.y < zr.bottom() + 14.0;
                let grip = if (l || rr) && inside_y || (t || b) && inside_x {
                    Some(Grip::Edge(
                        l && inside_y,
                        t && inside_x,
                        rr && inside_y && !l,
                        b && inside_x && !t,
                    ))
                } else if zr.contains(at) {
                    Some(Grip::Move)
                } else {
                    None
                };
                self.sh.borrow_mut().drag = grip.map(|g| (g, at, zone));
            }
            let drag = self.sh.borrow().drag;
            if let Some((g, start, z0)) = drag {
                if resp.dragged()
                    && let Some(at) = resp.interact_pointer_pos()
                {
                    let d = at - start;
                    new = Some(drag_zone(
                        z0,
                        g,
                        d.x / pr.width().max(1.0),
                        d.y / pr.height().max(1.0),
                    ));
                }
                if resp.drag_stopped() {
                    self.sh.borrow_mut().drag = None;
                }
            }
        }
        let zone_now = new.unwrap_or(zone);
        let p = ui.painter();
        let zr = frac(zone_now);
        if zone_now != [0.0, 0.0, 1.0, 1.0] || editable {
            p.rect_filled(zr, CornerRadius::ZERO, ACCENT.gamma_multiply(0.06));
            let pts = vec![
                zr.left_top(),
                zr.right_top(),
                zr.right_bottom(),
                zr.left_bottom(),
                zr.left_top(),
            ];
            p.extend(Shape::dashed_line(&pts, Stroke::new(1.5, ACCENT), 6.0, 4.0));
            if editable {
                for c in [
                    zr.left_top(),
                    zr.right_top(),
                    zr.left_bottom(),
                    zr.right_bottom(),
                    zr.center_top(),
                    zr.center_bottom(),
                    zr.left_center(),
                    zr.right_center(),
                ] {
                    let h = Rect::from_center_size(c, vec2(10.0, 10.0));
                    p.rect_filled(h, CornerRadius::same(2), BG);
                    p.rect_stroke(
                        h,
                        CornerRadius::same(2),
                        Stroke::new(1.5, ACCENT),
                        StrokeKind::Inside,
                    );
                }
            }
        }
        // What detection sees.
        if let Some(d) = dets {
            for b in &d.boxes {
                if b.score < min_score {
                    continue;
                }
                let blocks = block.contains(&b.label) && overlaps(b.frac, zone_now);
                let color = match b.label.as_str() {
                    "person" => PERSON,
                    "animal" => ANIMAL,
                    _ => GOOD,
                };
                let br = frac(b.frac);
                p.rect_stroke(
                    br,
                    CornerRadius::same(3),
                    Stroke::new(if blocks { 2.0 } else { 1.0 }, color),
                    StrokeKind::Outside,
                );
                let t = format!("{} {:.0}%", b.label, b.score * 100.0);
                let g = p.layout_no_wrap(t, theme::mono(10.5), BG);
                let tr = Rect::from_min_size(
                    pos2(br.left() - 1.0, (br.top() - g.size().y - 5.0).max(pr.top())),
                    g.size() + vec2(8.0, 4.0),
                );
                p.rect_filled(tr, CornerRadius::same(3), color);
                p.galley(tr.min + vec2(4.0, 2.0), g, BG);
            }
        }
        // The camera's name, like a tile.
        let g = p.layout_no_wrap(cam.to_owned(), theme::mono(11.0), TEXT);
        let lr = Rect::from_min_size(r.min + vec2(10.0, 10.0), g.size() + vec2(22.0, 8.0));
        p.rect_filled(lr, CornerRadius::same(4), BG.gamma_multiply(0.8));
        p.circle_filled(pos2(lr.left() + 9.0, lr.center().y), 3.0, ALERT);
        p.galley(pos2(lr.left() + 17.0, lr.top() + 4.0), g, TEXT);
        // The live check.
        let (text, good) = match dets {
            Some(d) => preview_doorway(d, zone_now, block, min_score),
            None => ("Waiting for detection on this camera".into(), None),
        };
        status_line(ui, &text, good);
        if editable {
            ui.ctx().request_repaint();
        }
        new
    }

    // ----- Test

    fn test(
        &self,
        ui: &mut egui::Ui,
        status: Option<&Status>,
        token: &Option<String>,
        ctx: &egui::Context,
        video: Option<(egui::TextureId, (u32, u32))>,
        on_status: &StatusSink,
    ) -> Option<Outcome> {
        heading(
            ui,
            "Try it once, with you watching",
            "Stand where you can see the door. Argus moves it three times and asks what you saw.",
        );
        let draft = self.sh.borrow().draft.clone();
        let cam = s(&draft, "camera");
        let st = status.cloned().unwrap_or_default();
        if !cam.is_empty() {
            let dets = self
                .sh
                .borrow()
                .detections
                .clone()
                .filter(|_| self.sh.borrow().det_camera.as_deref() == Some(&cam));
            let block = block_of(&draft);
            self.picture(
                ui,
                &cam,
                video,
                zone_of(&draft),
                dets.as_ref(),
                &block,
                0.4,
                false,
            );
        }
        // The door now.
        let phase = match st.phase.as_str() {
            "closed" => "Closed",
            "open" => "Open",
            "opening" => "Opening…",
            "closing" => "Closing…",
            _ => "No reading from the door sensor",
        };
        ui.label(
            egui::RichText::new(format!("Door: {phase}"))
                .font(theme::semibold(14.0))
                .color(TEXT),
        );
        let test = st.test.clone().filter(|_| st.configured);
        let stage = test.as_ref().map_or("", |t| t.stage.as_str());
        let passed = st.tested || stage == "passed";
        let mut send_step: Option<Value> = None;
        // 1. Opens.
        let open_state = match stage {
            "" if !passed => Line::Now,
            "opening" => Line::Now,
            _ => Line::Done,
        };
        let open_sub = match (stage, &test) {
            ("opening", Some(t)) if t.moved_ms.is_none() => {
                "Pulsed. Waiting for the door sensor to see it move…".to_string()
            }
            ("opening", Some(t)) => format!(
                "Moving: the sensor noticed after {:.1} s. Tap when it has stopped, fully open.",
                (t.moved_ms.unwrap_or(t.pulse_ms) - t.pulse_ms) / 1000.0
            ),
            (_, _) if open_state == Line::Done => "Switch and sensor work.".into(),
            _ => "Argus pulses the switch and waits for the sensor to see the door move.".into(),
        };
        line(ui, open_state, "Opens", &open_sub);
        if stage.is_empty() && !passed {
            let ok = st.phase == "closed";
            if wide_button(ui, "Open the door", ok, "test-start").clicked() {
                send_step = Some(json!({"step": "start"}));
            }
            if !ok {
                note(ui, "Start with the door shut.", TEXT_3);
            }
        }
        if stage == "opening" {
            let ok = test.as_ref().is_some_and(|t| t.moved_ms.is_some());
            if wide_button(ui, "It's fully open", ok, "test-opened").clicked() {
                send_step = Some(json!({"step": "opened"}));
            }
        }
        // 2. Travel time.
        let travel = test.as_ref().and_then(|t| t.travel_seconds).or_else(|| {
            passed
                .then(|| draft.get("travel_seconds").and_then(Value::as_u64))
                .flatten()
        });
        line(
            ui,
            if travel.is_some() {
                Line::Done
            } else {
                Line::Todo
            },
            &match travel {
                Some(t) => format!("Travel time: {t} s"),
                None => "Travel time".into(),
            },
            "From the pulse to fully open. Argus uses it to tell a door that's stuck.",
        );
        // 3. Stops when pulsed.
        let stop_state = match stage {
            "opened" | "stop_check" | "answer" => Line::Now,
            "answered" | "reopening" | "closing" | "passed" => Line::Done,
            _ if passed => Line::Done,
            _ => Line::Todo,
        };
        let stop_sub = match stage {
            "stop_check" => "Closing. Argus pulses again halfway, like it does when someone walks in.".to_string(),
            "answer" => "Argus pulsed again halfway. What did the door do?".into(),
            _ => match test.as_ref().and_then(|t| t.stop.clone()) {
                Some(s) => format!("The door {}.", stop_text(&s)),
                None => "Argus closes the door and pulses again halfway, like it does when someone walks in.".into(),
            },
        };
        line(ui, stop_state, "Stops when pulsed", &stop_sub);
        if stage == "opened"
            && wide_button(
                ui,
                "Start the stop check",
                st.phase == "open",
                "test-stop-check",
            )
            .clicked()
        {
            send_step = Some(json!({"step": "stop_check"}));
        }
        if stage == "answer" {
            if wide_button(ui, "It stopped", true, "answer-stopped").clicked() {
                send_step = Some(json!({"step": "answer", "stop": "stopped"}));
            }
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 8.0) / 2.0;
                if sized_button(
                    ui,
                    "It went back up",
                    w,
                    Kind::Plain,
                    true,
                    "answer-reversed",
                )
                .clicked()
                {
                    send_step = Some(json!({"step": "answer", "stop": "reversed"}));
                }
                if sized_button(ui, "It kept closing", w, Kind::Danger, true, "answer-kept")
                    .clicked()
                {
                    send_step = Some(json!({"step": "answer", "stop": "kept_closing"}));
                }
            });
            note(
                ui,
                "\"It kept closing\" turns off stopping for people who walk in, since a pulse can't halt this opener.",
                TEXT_3,
            );
        }
        // After a stop part-way, open it fully first.
        let needs_reopen = stage == "answered"
            && test
                .as_ref()
                .is_some_and(|t| t.stop.as_deref() == Some("stopped") && !t.reopened);
        if needs_reopen {
            note(
                ui,
                "After a stop, most openers go back up on the next pulse. Argus opens it fully before the last close.",
                TEXT_2,
            );
            if wide_button(ui, "Open it fully", st.phase == "open", "test-reopen").clicked() {
                send_step = Some(json!({"step": "reopen"}));
            }
        }
        if stage == "reopening" {
            note(ui, "Opening. Tap when it has stopped, fully open.", TEXT_2);
            if wide_button(ui, "It's fully open", true, "test-reopened").clicked() {
                send_step = Some(json!({"step": "reopened"}));
            }
        }
        // 4. Closes.
        let close_state = match stage {
            "answered" | "reopening" | "closing" => Line::Now,
            "passed" => Line::Done,
            _ if passed => Line::Done,
            _ => Line::Todo,
        };
        line(
            ui,
            close_state,
            "Closes",
            if stage == "closing" {
                "Closing once the doorway is clear…"
            } else {
                "A normal close: Argus waits for an empty doorway, then checks the sensor says shut."
            },
        );
        if stage == "answered"
            && !needs_reopen
            && wide_button(ui, "Close the door", st.phase == "open", "test-close").clicked()
        {
            send_step = Some(json!({"step": "close"}));
        }
        if let Some(m) = test.as_ref().and_then(|t| t.message.clone()) {
            note(ui, &m, ALERT);
        }
        if passed {
            note(ui, "Door test passed. Argus can close the door now.", GOOD);
        } else {
            note(
                ui,
                "Until this passes, Argus only opens the door. Close it at the wall.",
                TEXT_3,
            );
        }
        let running = !stage.is_empty() && stage != "passed";
        if running {
            let r = draw_pill(ui, "Stop the test", Kind::Danger, true);
            remember("test-stop", r.rect);
            if r.clicked() {
                let (sh, c, t) = (self.sh.clone(), ctx.clone(), token.clone());
                let generation = sh.borrow().generation;
                wasm_bindgen_futures::spawn_local(async move {
                    let _ = request("DELETE", "/api/garage/test", None, t.as_deref()).await;
                    if sh.borrow().generation == generation {
                        c.request_repaint();
                    }
                });
            }
        }
        if let Some(body) = send_step {
            // The answer is the door's new status: show it at once.
            let (sh, c, t) = (self.sh.clone(), ctx.clone(), token.clone());
            let generation = {
                let mut s = sh.borrow_mut();
                s.busy = true;
                s.error = None;
                s.generation
            };
            let on_status = on_status.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let r = request(
                    "POST",
                    "/api/garage/test",
                    Some(&body.to_string()),
                    t.as_deref(),
                )
                .await;
                let mut s = sh.borrow_mut();
                if s.generation != generation {
                    return;
                }
                s.busy = false;
                match r {
                    Ok(text) => {
                        drop(s);
                        on_status(text);
                    }
                    Err(e) => s.error = Some(e),
                }
                c.request_repaint();
            });
        }
        let from_settings = self.sh.borrow().from_settings;
        let label = if from_settings { "Done" } else { "Next" };
        ui.add_space(6.0);
        let out = None;
        ui.horizontal(|ui| {
            if !from_settings {
                let r = draw_pill(ui, "Back", Kind::Plain, !running);
                remember("back", r.rect);
                if r.clicked() {
                    self.sh.borrow_mut().page = Some(Page::Doorway);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let r = draw_pill(ui, label, Kind::Primary, passed && !running);
                remember("next", r.rect);
                if r.clicked() {
                    let mut s = self.sh.borrow_mut();
                    s.page = Some(if from_settings {
                        Page::Settings
                    } else {
                        Page::Alerts
                    });
                    s.from_settings = false;
                }
                if !passed && !from_settings {
                    let r = draw_pill(ui, "Skip for now", Kind::Plain, !running);
                    remember("skip", r.rect);
                    if r.clicked() {
                        self.sh.borrow_mut().page = Some(Page::Alerts);
                    }
                }
            });
        });
        out
    }

    // ----- Alerts

    fn alerts(
        &self,
        ui: &mut egui::Ui,
        token: &Option<String>,
        ctx: &egui::Context,
    ) -> Option<Outcome> {
        heading(
            ui,
            "Alerts and auto-close",
            "Alerts go to phones with notifications on. Auto-close is off unless you turn it on, and waits for an empty doorway like any close.",
        );
        let mut t = self.sh.borrow().texts.clone();
        section(ui, "Name");
        text_field(ui, &mut t.name, "Garage door", 200.0, "name");
        section(ui, "Alerts");
        toggle_row(
            ui,
            "Left open",
            "Then every 30 min until it's shut.",
            &mut t.on_left_open,
            Some((&mut t.left_open, "min")),
            "left-open",
        );
        toggle_row(
            ui,
            "Opened at night",
            "By the wall button or a remote, in these hours.",
            &mut t.on_night,
            Some((&mut t.night, "")),
            "night",
        );
        section(ui, "Auto-close");
        toggle_row(
            ui,
            "At a set time",
            "If it's still open. Warns 2 min ahead.",
            &mut t.on_auto_at,
            Some((&mut t.auto_at, "")),
            "auto-at",
        );
        toggle_row(
            ui,
            "When the garage is empty",
            "Open this long with no one seen inside.",
            &mut t.on_auto_empty,
            Some((&mut t.auto_empty, "min")),
            "auto-empty",
        );
        let tested = self.sh.borrow().settings.as_ref().is_some_and(|s| s.tested);
        if (t.on_auto_at || t.on_auto_empty) && !tested {
            note(ui, "Auto-close starts once the door test has passed.", WARM);
        }
        self.sh.borrow_mut().texts = t.clone();
        let label = if self.sh.borrow().from_settings {
            "Save"
        } else {
            "Save and finish"
        };
        let (_, next) = self.back_next(ui, Some(Page::Test), label, true);
        if next {
            let mut draft = self.sh.borrow().draft.clone();
            match t.apply(&mut draft) {
                Ok(()) => {
                    self.sh.borrow_mut().draft = draft;
                    let to = if self.sh.borrow().from_settings {
                        Some(Page::Settings)
                    } else {
                        None
                    };
                    self.save(to, token.clone(), ctx);
                    if to.is_none() {
                        return Some(Outcome::Saved);
                    }
                }
                Err(e) => self.sh.borrow_mut().error = Some(e),
            }
        }
        None
    }

    // ----- Settings

    fn settings_page(
        &self,
        ui: &mut egui::Ui,
        status: Option<&Status>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) -> Option<Outcome> {
        let st = self.sh.borrow().settings.clone().unwrap_or_default();
        let Some(cfg) = st.config.clone() else {
            note(ui, "No garage door is set up.", TEXT_2);
            return None;
        };
        let edit = st.can_edit;
        note(
            ui,
            if edit {
                "Changed from this computer only. Phones see these but can't change them."
            } else {
                "Only the computer can change these settings."
            },
            TEXT_2,
        );
        let switch = st
            .switches
            .iter()
            .find(|d| d.ieee == s(&cfg, "switch"))
            .map(|d| {
                let i = d
                    .channels
                    .iter()
                    .position(|c| c.property == s(&cfg, "switch_property"));
                match i {
                    Some(i) if d.channels.len() > 1 => format!(
                        "{} {}",
                        d.name,
                        channel_label(&d.channels[i], i, d.channels.len()).to_lowercase()
                    ),
                    _ => d.name.clone(),
                }
            })
            .unwrap_or_else(|| s(&cfg, "switch"));
        let sensor = st
            .sensors
            .iter()
            .find(|d| d.ieee == s(&cfg, "sensor"))
            .map_or_else(|| s(&cfg, "sensor"), |d| d.name.clone());
        let block = block_of(&cfg).join(", ");
        let cam = s(&cfg, "camera");
        let doorway = if cam.is_empty() {
            "no camera: opens only".to_string()
        } else {
            format!("{cam} · stops for {block}")
        };
        let test = match &st.test_result {
            Some(r) => format!(
                "passed {} · travel {} s · {}",
                day(r.at_ms),
                r.travel_seconds,
                stop_text(&r.stop)
            ),
            None => "not done: Argus won't close the door".into(),
        };
        let left = n(&cfg, "left_open_minutes").unwrap_or(0);
        let night = s(&cfg, "night");
        let alerts = match (left, night.is_empty()) {
            (0, true) => "off".to_string(),
            (0, false) => format!("night {night}"),
            (m, true) => format!("left open {m} min"),
            (m, false) => format!("left open {m} min · night {night}"),
        };
        let at = s(&cfg, "auto_close_at");
        let empty = n(&cfg, "auto_close_empty_minutes");
        let auto = match (at.is_empty(), empty) {
            (true, None) => "off".to_string(),
            (false, None) => format!("at {at}"),
            (true, Some(m)) => format!("when empty {m} min"),
            (false, Some(m)) => format!("at {at} · when empty {m} min"),
        };
        let rows = [
            (
                "Devices",
                format!("{switch} · {sensor}"),
                Page::Devices,
                "Change",
            ),
            ("Doorway", doorway, Page::Doorway, "Change"),
            (
                "Door test",
                test,
                Page::Test,
                if st.tested { "Run again" } else { "Run it" },
            ),
            ("Alerts", alerts, Page::Alerts, "Change"),
            ("Auto-close", auto, Page::Alerts, "Change"),
        ];
        let mut go = None;
        for (k, v, page, action) in rows {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
            let p = ui.painter();
            p.hline(r.x_range(), r.top() + 0.5, Stroke::new(1.0, LINE));
            p.text(
                pos2(r.left(), r.center().y),
                Align2::LEFT_CENTER,
                k,
                theme::regular(13.0),
                TEXT_2,
            );
            let bad = k == "Door test" && !st.tested;
            let g = p.layout(
                v,
                theme::regular(12.5),
                if bad { WARM } else { TEXT },
                r.width() - 100.0 - if edit { 70.0 } else { 0.0 },
            );
            p.galley(
                pos2(r.left() + 92.0, r.center().y - g.size().y / 2.0),
                g,
                TEXT,
            );
            if edit {
                let br = Rect::from_min_max(pos2(r.right() - 72.0, r.top()), r.max);
                let resp = ui.interact(br, ui.scope_id().with(("row", k)), Sense::click());
                remember(&format!("change:{}", k.to_lowercase()), br);
                ui.painter().text(
                    pos2(r.right(), r.center().y),
                    Align2::RIGHT_CENTER,
                    action,
                    theme::regular(12.5),
                    if resp.hovered() { TEXT } else { ACCENT },
                );
                if resp.clicked() {
                    go = Some(page);
                }
            }
        }
        if let Some(page) = go {
            let mut s = self.sh.borrow_mut();
            s.draft = cfg.clone();
            s.texts = Texts::from(&cfg);
            s.page = Some(page);
            s.from_settings = true;
            s.error = None;
        }
        // History.
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("CHANGES")
                    .font(theme::mono(11.0))
                    .color(TEXT_3),
            );
            if edit && st.can_undo {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let r = draw_pill(ui, "Undo last change", Kind::Plain, true);
                    remember("undo", r.rect);
                    if r.clicked() {
                        self.send(
                            "POST",
                            "/api/garage/settings/undo".into(),
                            None,
                            token.clone(),
                            ctx,
                            |s, text| {
                                if let Ok(st) = serde_json::from_str::<Settings>(&text) {
                                    s.settings = Some(st);
                                }
                            },
                        );
                    }
                });
            }
        });
        for c in st.changes.iter().take(8) {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
            let p = ui.painter();
            p.text(
                pos2(r.left(), r.center().y),
                Align2::LEFT_CENTER,
                day(c.at_ms),
                theme::mono(11.5),
                TEXT_2,
            );
            p.text(
                pos2(r.left() + 92.0, r.top() + 11.0),
                Align2::LEFT_CENTER,
                &c.what,
                theme::regular(13.0),
                TEXT,
            );
            p.text(
                pos2(r.left() + 92.0, r.top() + 27.0),
                Align2::LEFT_CENTER,
                &c.by,
                theme::regular(11.0),
                TEXT_2,
            );
        }
        let mut out = None;
        if edit {
            ui.add_space(10.0);
            let confirm = self.sh.borrow().confirm_remove;
            let moving = status.is_some_and(|s| s.moving.is_some() || s.armed.is_some());
            let label = if confirm {
                "Remove it: tap again"
            } else {
                "Remove garage door"
            };
            let r = draw_pill(ui, label, Kind::Danger, !moving);
            remember("remove", r.rect);
            if r.clicked() {
                if confirm {
                    self.send(
                        "DELETE",
                        "/api/garage/settings".into(),
                        None,
                        token.clone(),
                        ctx,
                        |s, _| {
                            s.page = None;
                        },
                    );
                    out = Some(Outcome::Saved);
                } else {
                    self.sh.borrow_mut().confirm_remove = true;
                }
            }
            note(ui, "Keeps the log and its stills.", TEXT_3);
        }
        out
    }
}

/// "18 Dec 16:24" (the device's time zone).
fn day(ms: f64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms));
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {:02}:{:02}",
        d.get_date(),
        MONTHS[d.get_month() as usize % 12],
        d.get_hours(),
        d.get_minutes()
    )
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

fn heading(ui: &mut egui::Ui, title: &str, sub: &str) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(title)
            .font(theme::semibold(20.0))
            .color(TEXT),
    );
    note(ui, sub, TEXT_2);
    ui.add_space(4.0);
}

fn section(ui: &mut egui::Ui, label: &str) {
    ui.add_space(2.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
    let p = ui.painter();
    p.text(
        r.left_center(),
        Align2::LEFT_CENTER,
        label.to_uppercase(),
        theme::mono(10.5),
        TEXT_3,
    );
    p.hline(r.x_range(), r.bottom(), Stroke::new(1.0, LINE));
}

fn stepper(ui: &mut egui::Ui, page: Page) {
    let steps = [
        (Page::Devices, "Devices"),
        (Page::Doorway, "Doorway"),
        (Page::Test, "Test"),
        (Page::Alerts, "Alerts"),
    ];
    let cur = steps.iter().position(|(p, _)| *p == page).unwrap_or(0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let p = ui.painter();
    let mut x = r.left();
    for (i, (_, name)) in steps.iter().enumerate() {
        let c = pos2(x + 9.0, r.center().y);
        let (fill, stroke, text) = if i == cur {
            (ACCENT, ACCENT, BG)
        } else if i < cur {
            (Color32::TRANSPARENT, TEXT, TEXT)
        } else {
            (Color32::TRANSPARENT, TEXT_3, TEXT_3)
        };
        p.circle(c, 9.0, fill, Stroke::new(1.2, stroke));
        p.text(
            c,
            Align2::CENTER_CENTER,
            if i < cur {
                "✓".to_string()
            } else {
                (i + 1).to_string()
            },
            theme::semibold(10.5),
            text,
        );
        let g = p.text(
            pos2(x + 23.0, c.y),
            Align2::LEFT_CENTER,
            *name,
            theme::regular(12.0),
            if i <= cur { TEXT } else { TEXT_3 },
        );
        x = g.right() + 10.0;
        if i < steps.len() - 1 {
            p.hline(x..=x + 12.0, c.y, Stroke::new(1.0, LINE));
            x += 22.0;
        }
    }
}

/// A row to pick: a radio dot, a title and a line under it, a value on the
/// right.
fn radio_row(
    ui: &mut egui::Ui,
    on: bool,
    title: &str,
    sub: &str,
    right: &str,
    right_color: Option<Color32>,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 50.0), Sense::click());
    let p = ui.painter();
    let radius = CornerRadius::same(8);
    p.rect_filled(
        r,
        radius,
        if on {
            ACCENT.gamma_multiply(0.10)
        } else {
            SURFACE
        },
    );
    p.rect_stroke(
        r,
        radius,
        Stroke::new(1.0, if on || resp.hovered() { ACCENT } else { LINE }),
        StrokeKind::Inside,
    );
    let c = pos2(r.left() + 18.0, r.center().y);
    p.circle_stroke(c, 7.0, Stroke::new(1.5, if on { ACCENT } else { TEXT_3 }));
    if on {
        p.circle_filled(c, 3.5, ACCENT);
    }
    p.text(
        pos2(r.left() + 36.0, r.top() + 17.0),
        Align2::LEFT_CENTER,
        title,
        theme::regular(14.0),
        TEXT,
    );
    p.text(
        pos2(r.left() + 36.0, r.top() + 35.0),
        Align2::LEFT_CENTER,
        sub,
        theme::regular(11.5),
        TEXT_2,
    );
    p.text(
        pos2(r.right() - 12.0, r.center().y),
        Align2::RIGHT_CENTER,
        right,
        theme::mono(11.5),
        right_color.unwrap_or(if on { TEXT } else { TEXT_3 }),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn chip(ui: &mut egui::Ui, label: &str, on: bool, color: Color32, enabled: bool) -> egui::Response {
    let g = ui
        .painter()
        .layout_no_wrap(label.into(), theme::regular(12.5), TEXT);
    let (r, resp) = ui.allocate_exact_size(
        vec2(g.size().x + 40.0, 28.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let p = ui.painter();
    let radius = CornerRadius::same(14);
    p.rect_filled(
        r,
        radius,
        if on {
            color.gamma_multiply(0.12)
        } else {
            SURFACE
        },
    );
    p.rect_stroke(
        r,
        radius,
        Stroke::new(1.0, if on || resp.hovered() { color } else { LINE }),
        StrokeKind::Inside,
    );
    p.text(
        pos2(r.left() + 14.0, r.center().y),
        Align2::CENTER_CENTER,
        if on { "✓" } else { "+" },
        theme::semibold(11.0),
        if on { color } else { TEXT_3 },
    );
    p.text(
        pos2(r.left() + 24.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        theme::regular(12.5),
        if on { TEXT } else { TEXT_2 },
    );
    resp
}

/// The doorway line: a dot and the text.
fn status_line(ui: &mut egui::Ui, text: &str, good: Option<bool>) {
    let (dot, color) = match good {
        Some(true) => (GOOD, TEXT),
        Some(false) => (ALERT, TEXT),
        None => (TEXT_3, TEXT_2),
    };
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
    let p = ui.painter();
    p.circle_filled(pos2(row.left() + 5.0, row.center().y), 4.0, dot);
    p.text(
        pos2(row.left() + 16.0, row.center().y),
        Align2::LEFT_CENTER,
        text,
        theme::regular(13.0),
        color,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Done,
    Now,
    Todo,
}

/// A step of the door test: a mark, the title, what it means.
fn line(ui: &mut egui::Ui, state: Line, title: &str, sub: &str) {
    ui.add_space(2.0);
    let w = ui.available_width();
    let galley = ui
        .painter()
        .layout(sub.to_owned(), theme::regular(12.0), TEXT_2, w - 28.0);
    let h = 20.0 + galley.size().y;
    let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();
    let c = pos2(r.left() + 9.0, r.top() + 9.0);
    match state {
        Line::Done => {
            p.circle_stroke(c, 9.0, Stroke::new(1.4, GOOD));
            p.text(c, Align2::CENTER_CENTER, "✓", theme::semibold(10.5), GOOD);
        }
        Line::Now => {
            p.circle_filled(c, 9.0, ACCENT);
            p.circle_filled(c, 3.0, BG);
        }
        Line::Todo => {
            p.circle_stroke(c, 9.0, Stroke::new(1.4, TEXT_3));
        }
    }
    p.text(
        pos2(r.left() + 28.0, c.y),
        Align2::LEFT_CENTER,
        title,
        theme::semibold(14.0),
        if state == Line::Todo { TEXT_2 } else { TEXT },
    );
    p.galley(pos2(r.left() + 28.0, r.top() + 19.0), galley, TEXT_2);
}

/// A full-width button.
fn wide_button(ui: &mut egui::Ui, label: &str, enabled: bool, key: &str) -> egui::Response {
    let w = ui.available_width();
    sized_button(ui, label, w, Kind::Primary, enabled, key)
}

fn sized_button(
    ui: &mut egui::Ui,
    label: &str,
    w: f32,
    kind: Kind,
    enabled: bool,
    key: &str,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(
        vec2(w, 44.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    remember(key, r);
    let primary = matches!(kind, Kind::Primary);
    let (fill, border, text) = match (kind, enabled) {
        (_, false) => (SURFACE, LINE, TEXT_3),
        (Kind::Primary, true) => (TEXT, TEXT, BG),
        (Kind::Danger, true) => (SURFACE, ALERT, ALERT),
        (Kind::Plain, true) => (SURFACE, LINE, TEXT),
    };
    let p = ui.painter();
    let radius = CornerRadius::same(10);
    p.rect_filled(r, radius, fill);
    let hot = enabled && resp.hovered();
    p.rect_stroke(
        r,
        radius,
        Stroke::new(1.0, if hot && !primary { TEXT_2 } else { border }),
        StrokeKind::Inside,
    );
    p.text(
        r.center(),
        Align2::CENTER_CENTER,
        label,
        theme::semibold(14.0),
        text,
    );
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// A single-line text field.
fn text_field(
    ui: &mut egui::Ui,
    text: &mut String,
    hint: &str,
    width: f32,
    key: &str,
) -> egui::Response {
    let r = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(hint)
            .char_limit(40)
            .font(theme::regular(13.0))
            .margin(vec2(10.0, 6.0))
            .desired_width(width),
    );
    remember(&format!("field:{key}"), r.rect);
    r
}

/// A setting with an on/off switch and, when on, a value to type.
fn toggle_row(
    ui: &mut egui::Ui,
    title: &str,
    sub: &str,
    on: &mut bool,
    value: Option<(&mut String, &str)>,
    key: &str,
) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(ui.available_width() - 160.0);
            ui.label(
                egui::RichText::new(title)
                    .font(theme::regular(14.0))
                    .color(TEXT),
            );
            ui.label(
                egui::RichText::new(sub)
                    .font(theme::regular(11.5))
                    .color(TEXT_2),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let (r, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
            remember(&format!("toggle:{key}"), r);
            let p = ui.painter();
            p.rect_filled(
                r,
                CornerRadius::same(10),
                if *on { ACCENT } else { SURFACE },
            );
            if !*on {
                p.rect_stroke(
                    r,
                    CornerRadius::same(10),
                    Stroke::new(1.0, LINE),
                    StrokeKind::Inside,
                );
            }
            let knob = if *on {
                r.right() - 10.0
            } else {
                r.left() + 10.0
            };
            p.circle_filled(pos2(knob, r.center().y), 7.0, if *on { BG } else { TEXT_3 });
            if resp.clicked() {
                *on = !*on;
            }
            if let Some((text, unit)) = value {
                if !unit.is_empty() {
                    ui.label(
                        egui::RichText::new(unit)
                            .font(theme::regular(12.0))
                            .color(TEXT_2),
                    );
                }
                ui.add_enabled_ui(*on, |ui| {
                    let w = if unit.is_empty() { 96.0 } else { 52.0 };
                    text_field(ui, text, "", w, key);
                });
            }
        });
    });
    ui.add_space(4.0);
}

/// Whether the setup should be offered: a switch and a door sensor are
/// paired, and this is the computer.
pub fn worth_offering(st: &Settings) -> bool {
    st.can_edit && st.config.is_none() && !st.switches.is_empty() && !st.sensors.is_empty()
}
