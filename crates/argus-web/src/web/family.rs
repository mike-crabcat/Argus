//! Household settings (admin only), one part at a time from Settings:
//! Family (the people Argus knows, which device is the fridge and whose
//! phone is whose), Calendar (Google Calendar), Voice (the speech model)
//! and House (where it is, for the weather; the night hours; the doorbell
//! camera).
//! Every change is saved as it's made.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, pos2, vec2};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{get_text, request};
use crate::calendar::CalStatus;
use crate::home::{HomeInfo, Night, PALETTE, Place, PlaceList, ROLES, colour_rgb, parse_hm};
use crate::{Device, DeviceList};

pub const WIDTH: f32 = 460.0;

/// The green of "has a face".
const FACE_GREEN: Color32 = Color32::from_rgb(0x7F, 0xC8, 0xA9);

thread_local! {
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

pub fn buttons() -> Vec<(String, [f32; 4])> {
    BUTTONS.with(|b| b.borrow().clone())
}

fn pill(ui: &mut egui::Ui, label: &str, key: &str, kind: Kind, enabled: bool) -> egui::Response {
    let r = draw_pill(ui, label, kind, enabled);
    let rect = r.rect;
    BUTTONS.with(|b| {
        b.borrow_mut().push((
            key.to_owned(),
            [rect.min.x, rect.min.y, rect.width(), rect.height()],
        ))
    });
    r
}

/// An on/off switch, with "On" or "Off" beside it so the state reads at a
/// glance: lit with the knob to the right when on, dim with the knob to the
/// left when off. Clicking it (or its word) flips it.
fn switch(ui: &mut egui::Ui, on: bool, key: &str) -> egui::Response {
    let word = if on { "On" } else { "Off" };
    let galley = ui.painter().layout_no_wrap(
        word.to_owned(),
        theme::semibold(13.0),
        if on { TEXT } else { TEXT_2 },
    );
    let track = vec2(44.0, 24.0);
    let size = vec2(track.x + 8.0 + 26.0, track.y);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let r = Rect::from_min_size(rect.min, track);
    let t = ui.ctx().animate_bool_with_time(ui.id().with(key), on, 0.12);
    let p = ui.painter();
    let radius = CornerRadius::same(12);
    p.rect_filled(r, radius, if on { ACCENT } else { SURFACE });
    p.rect_stroke(
        r,
        radius,
        Stroke::new(1.0, if on { ACCENT } else { TEXT_3 }),
        StrokeKind::Inside,
    );
    let x = egui::lerp((r.left() + 12.0)..=(r.right() - 12.0), t);
    p.circle_filled(pos2(x, r.center().y), 8.0, if on { BG } else { TEXT_2 });
    p.galley(
        pos2(r.right() + 8.0, rect.center().y - galley.size().y / 2.0),
        galley,
        TEXT,
    );
    BUTTONS.with(|b| {
        b.borrow_mut().push((
            key.to_owned(),
            [rect.min.x, rect.min.y, rect.width(), rect.height()],
        ))
    });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[derive(Default)]
struct Shared {
    home: Option<HomeInfo>,
    devices: Vec<Device>,
    places: Vec<Place>,
    cal: Option<CalStatus>,
    /// `/api/voice`: configured, model, voice, models, voices.
    voice: Option<Value>,
    /// `/api/wake`: enabled, model, phrase, threshold, ready, models.
    wake: Option<Value>,
    /// `/api/doorbell`: camera, supported, last_ring_ms, error.
    doorbell: Option<Value>,
    /// `/api/greeter`: settings, status, voices, models.
    greeter: Option<Value>,
    /// `/api/faces`: on/off, cameras, models, who has a face.
    faces: Option<Value>,
    /// `/api/voices`: on/off, model, who has a voice.
    voices: Option<Value>,
    error: Option<String>,
    busy: bool,
}

/// Which of the household settings the panel shows.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Part {
    /// People and which device is whose.
    #[default]
    Family,
    /// Google Calendar.
    Calendar,
    /// The speech model key, model and voice.
    Voice,
    /// Where the house is (weather), night, doorbell.
    House,
}

impl Part {
    fn title(self) -> &'static str {
        match self {
            Part::Family => "Family",
            Part::Calendar => "Calendar",
            Part::Voice => "Voice",
            Part::House => "House",
        }
    }
}

#[derive(Default)]
pub struct Family {
    shared: Rc<RefCell<Shared>>,
    open: bool,
    part: Part,
    new_name: String,
    /// The person being edited: (id, name typed so far).
    editing: Option<(String, String)>,
    place_query: String,
    night: Option<Night>,
    /// The service account key, pasted.
    key_text: String,
    /// A calendar to add: its id or Gmail address.
    cal_id: String,
    /// The OpenAI API key, pasted.
    voice_key: String,
    /// Someone's face to teach, for the app to start: (id, name, colour).
    enrol: Option<(String, String, Color32)>,
    /// Someone's voice to teach, the same way.
    voice_enrol: Option<(String, String, Color32)>,
    /// The greeter's words and quiet hours, as typed: (greeting, from, to).
    greeter_text: Option<(String, String, String)>,
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

impl Family {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
        self.editing = None;
    }

    pub fn part(&self) -> Part {
        self.part
    }

    /// A face enrolment asked for here, once.
    pub fn take_enrol(&mut self) -> Option<(String, String, Color32)> {
        self.enrol.take()
    }

    /// A voice enrolment asked for here, once.
    pub fn take_voice_enrol(&mut self) -> Option<(String, String, Color32)> {
        self.voice_enrol.take()
    }

    /// Reads everything again (after a face was taught).
    pub fn refresh(&self, token: Option<String>, ctx: &egui::Context) {
        self.reload(token, ctx);
    }

    pub fn show(&mut self, token: Option<String>, ctx: &egui::Context, part: Part) {
        self.open = true;
        self.part = part;
        self.night = None;
        self.reload(token, ctx);
    }

    fn reload(&self, token: Option<String>, ctx: &egui::Context) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let home = get_text("/api/home", token.as_deref()).await;
            let devices = get_text("/api/devices", token.as_deref()).await;
            let cal = get_text("/api/calendar", token.as_deref()).await;
            let voice = get_text("/api/voice", token.as_deref()).await;
            let wake = get_text("/api/wake", token.as_deref()).await;
            let bell = get_text("/api/doorbell", token.as_deref()).await;
            let greeter = get_text("/api/greeter", token.as_deref()).await;
            let faces = get_text("/api/faces", token.as_deref()).await;
            let voices = get_text("/api/voices", token.as_deref()).await;
            let mut s = sh.borrow_mut();
            match home.and_then(|b| serde_json::from_str::<HomeInfo>(&b).map_err(|e| e.to_string()))
            {
                Ok(h) => s.home = Some(h),
                Err(e) => s.error = Some(e),
            }
            if let Ok(d) = devices
                .and_then(|b| serde_json::from_str::<DeviceList>(&b).map_err(|e| e.to_string()))
            {
                s.devices = d.devices;
            }
            s.cal = cal
                .ok()
                .and_then(|b| serde_json::from_str::<CalStatus>(&b).ok());
            s.voice = voice.ok().and_then(|b| serde_json::from_str(&b).ok());
            s.wake = wake.ok().and_then(|b| serde_json::from_str(&b).ok());
            s.doorbell = bell.ok().and_then(|b| serde_json::from_str(&b).ok());
            s.greeter = greeter.ok().and_then(|b| serde_json::from_str(&b).ok());
            s.faces = faces.ok().and_then(|b| serde_json::from_str(&b).ok());
            s.voices = voices.ok().and_then(|b| serde_json::from_str(&b).ok());
            drop(s);
            ctx.request_repaint();
        });
    }

    /// Sends a change, then reloads everything.
    fn save(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
        token: Option<String>,
        ctx: &egui::Context,
    ) {
        let (sh, ctx2) = (self.shared.clone(), ctx.clone());
        let me = Family {
            shared: self.shared.clone(),
            ..Family::default()
        };
        {
            let mut s = sh.borrow_mut();
            s.busy = true;
            s.error = None;
        }
        wasm_bindgen_futures::spawn_local(async move {
            let body = body.map(|b| b.to_string());
            let r = request(method, &path, body.as_deref(), token.as_deref()).await;
            {
                let mut s = sh.borrow_mut();
                s.busy = false;
                if let Err(e) = r {
                    s.error = Some(e);
                }
            }
            me.reload(token, &ctx2);
        });
    }

    fn find_places(&self, q: String, token: Option<String>, ctx: &egui::Context) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        sh.borrow_mut().busy = true;
        wasm_bindgen_futures::spawn_local(async move {
            let path = format!("/api/home/places?q={}", js_sys::encode_uri_component(&q));
            let r = get_text(&path, token.as_deref()).await;
            let mut s = sh.borrow_mut();
            s.busy = false;
            match r.and_then(|b| serde_json::from_str::<PlaceList>(&b).map_err(|e| e.to_string())) {
                Ok(l) if l.places.is_empty() => {
                    s.places.clear();
                    s.error = Some(format!("No place called {q} found."));
                }
                Ok(l) => {
                    s.places = l.places;
                    s.error = None;
                }
                Err(e) => s.error = Some(e),
            }
            drop(s);
            ctx.request_repaint();
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, panel: Rect, token: Option<String>) {
        BUTTONS.with(|b| b.borrow_mut().clear());
        if !self.open {
            return;
        }
        let ctx = ui.ctx().clone();
        let p = ui.painter().clone();
        p.rect_filled(panel, CornerRadius::ZERO, BG);
        p.vline(panel.left() + 0.5, panel.y_range(), Stroke::new(1.0, LINE));
        let _ = ui.interact(panel, ui.scope_id().with("family-bg"), Sense::click());
        let inner = panel.shrink2(vec2(16.0, 12.0));
        let faces = self.shared.borrow().faces.clone();
        let voices = self.shared.borrow().voices.clone();
        let (home, devices, places, cal, voice, wake, bell, error, busy) = {
            let s = self.shared.borrow();
            (
                s.home.clone(),
                s.devices.clone(),
                s.places.clone(),
                s.cal.clone(),
                s.voice.clone(),
                s.wake.clone(),
                s.doorbell.clone(),
                s.error.clone(),
                s.busy,
            )
        };
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(self.part.title())
                                .font(theme::semibold(17.0))
                                .color(TEXT),
                        );
                        if busy {
                            ui.spinner();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill(ui, "Close", "close", Kind::Plain, true).clicked() {
                                self.close();
                            }
                        });
                    });
                    if let Some(e) = &error {
                        note(ui, e, ALERT);
                    }
                    let Some(home) = home else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new("Loading").color(TEXT_2));
                        });
                        return;
                    };
                    match self.part {
                        Part::Family => {
                            self.people_ui(
                                ui,
                                &home,
                                faces.as_ref(),
                                voices.as_ref(),
                                &token,
                                &ctx,
                            );
                            self.faces_ui(ui, &home, faces.as_ref(), &token, &ctx);
                            self.voices_ui(ui, voices.as_ref(), &token, &ctx);
                            self.devices_ui(ui, &home, &devices, &token, &ctx);
                        }
                        Part::Calendar => self.calendar_ui(ui, &home, cal.as_ref(), &token, &ctx),
                        Part::Voice => {
                            self.voice_ui(ui, voice.as_ref(), &token, &ctx);
                            if voice.as_ref().is_some_and(|v| v["configured"] == true) {
                                self.wake_ui(ui, wake.as_ref(), &token, &ctx);
                            }
                        }
                        Part::House => {
                            self.place_ui(ui, &home, &places, &token, &ctx);
                            self.night_ui(ui, &home, &token, &ctx);
                            self.doorbell_ui(ui, &home, bell.as_ref(), &token, &ctx);
                            let greeter = self.shared.borrow().greeter.clone();
                            if home.settings.doorbell.is_some() {
                                self.greeter_ui(ui, greeter.as_ref(), &token, &ctx);
                            }
                        }
                    }
                });
        });
    }

    fn voice_ui(
        &mut self,
        ui: &mut egui::Ui,
        voice: Option<&Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        // The panel's title already says Voice.
        let Some(v) = voice else {
            note(ui, "Not available.", TEXT_3);
            return;
        };
        let names = |key: &str| -> Vec<String> {
            v[key]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        if v["configured"] != true {
            note(
                ui,
                "Talk to Argus from the Today screen: \"add milk to the shopping list\", \
                 \"remind Jack about swimming at 4\", \"what's on tomorrow?\". Argus uses \
                 OpenAI's realtime speech model, so it needs an OpenAI API key (a rough \
                 guess: US$0.50 to US$1.50 for ten minutes of talking).",
                TEXT_2,
            );
            note(
                ui,
                "At platform.openai.com: API keys, Create new secret key. Copy it and paste \
                 it here. Argus keeps it on the server; it never goes to phones or the \
                 fridge.",
                TEXT_2,
            );
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.voice_key)
                    .hint_text("sk-…")
                    .password(true)
                    .font(theme::regular(13.0))
                    .desired_width(f32::INFINITY),
            );
            BUTTONS.with(|b| {
                let r = edit.rect;
                b.borrow_mut().push((
                    "voice-key".into(),
                    [r.min.x, r.min.y, r.width(), r.height()],
                ))
            });
            let ok = !self.voice_key.trim().is_empty();
            if pill(ui, "Turn on voice", "voice-on", Kind::Primary, ok).clicked() && ok {
                let key = std::mem::take(&mut self.voice_key);
                self.save(
                    "PUT",
                    "/api/voice/settings".into(),
                    Some(json!({ "api_key": key.trim() })),
                    token.clone(),
                    ctx,
                );
            }
            return;
        }
        note(
            ui,
            "Voice is on. Tap the microphone on Home (Talk on the fridge) and talk; it hangs up \
             after 30 seconds of quiet. Voice can read and change lists, reminders and the \
             calendar, and say how the house is, but it can't open the garage.",
            TEXT_2,
        );
        let model = v["model"].as_str().unwrap_or_default().to_owned();
        let speaker = v["voice"].as_str().unwrap_or_default().to_owned();
        let mut change = None;
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Model")
                    .font(theme::regular(13.0))
                    .color(TEXT_2),
            );
            egui::ComboBox::from_id_salt("voice-model")
                .selected_text(model_label(&model))
                .width(170.0)
                .show_ui(ui, |ui| {
                    for m in names("models") {
                        if ui.selectable_label(m == model, model_label(&m)).clicked() {
                            change = Some(json!({ "model": m }));
                        }
                    }
                });
            ui.label(
                egui::RichText::new("Voice")
                    .font(theme::regular(13.0))
                    .color(TEXT_2),
            );
            egui::ComboBox::from_id_salt("voice-voice")
                .selected_text(title_case(&speaker))
                .width(100.0)
                .show_ui(ui, |ui| {
                    for name in names("voices") {
                        if ui
                            .selectable_label(name == speaker, title_case(&name))
                            .clicked()
                        {
                            change = Some(json!({ "voice": name }));
                        }
                    }
                });
        });
        note(
            ui,
            "Best is the most capable; Mini costs about a third as much. GPT-Live talks \
             more naturally and hands lists, reminders and the calendar to a helper model; \
             it costs about US 5 cents a minute plus the helper, and the fridge connects \
             when you talk instead of staying ready.",
            TEXT_3,
        );
        let relay = v["relay"] == true;
        let mut on = relay;
        if ui
            .checkbox(
                &mut on,
                egui::RichText::new("Let people talk over Argus on loudspeaker (trial)")
                    .font(theme::regular(13.0))
                    .color(TEXT),
            )
            .changed()
        {
            change = Some(json!({ "relay": on }));
        }
        note(
            ui,
            "Calls go through Argus, whose echo filter takes its own voice out of the phone's \
             mic, instead of the phone muting its mic while Argus talks. It may answer a little \
             slower. Turn it off if Argus starts cutting itself off.",
            TEXT_3,
        );
        if pill(ui, "Turn off voice", "voice-off", Kind::Danger, true).clicked() {
            change = Some(json!({ "api_key": "" }));
        }
        if let Some(c) = change {
            self.save(
                "PUT",
                "/api/voice/settings".into(),
                Some(c),
                token.clone(),
                ctx,
            );
        }
    }

    fn wake_ui(
        &mut self,
        ui: &mut egui::Ui,
        wake: Option<&Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Wake word");
        let Some(w) = wake else {
            note(ui, "Not available.", TEXT_3);
            return;
        };
        note(
            ui,
            "Say the wake word instead of tapping Talk, on the fridge and on computers \
             (phones keep the button). The microphone is heard only by Argus, on your \
             network; nothing goes to OpenAI until the wake word starts a call. Say it \
             while Argus is talking to cut in.",
            TEXT_2,
        );
        let models: Vec<(String, String)> = w["models"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|m| {
                        (
                            m["name"].as_str().unwrap_or_default().to_owned(),
                            m["phrase"].as_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let chosen = w["model"].as_str().map(str::to_owned);
        let mut change: Option<Value> = None;
        if models.is_empty() {
            note(
                ui,
                "A \"Hi Argus\" model is trained once on a computer with a graphics card \
                 (docs/fridge.md shows how, about 15 minutes) and uploaded here. Until then, \
                 try a ready-made one.",
                TEXT_2,
            );
        } else {
            let on = w["enabled"] == true;
            ui.horizontal(|ui| {
                if switch(ui, on, "wake-toggle").clicked() {
                    change = Some(json!({ "enabled": !on }));
                }
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new("Say")
                        .font(theme::regular(13.0))
                        .color(TEXT_2),
                );
                let shown = chosen
                    .as_deref()
                    .and_then(|c| models.iter().find(|m| m.0 == c))
                    .map_or("Choose".to_string(), |m| m.1.clone());
                egui::ComboBox::from_id_salt("wake-model")
                    .selected_text(shown)
                    .width(130.0)
                    .show_ui(ui, |ui| {
                        for (name, phrase) in &models {
                            if ui
                                .selectable_label(chosen.as_deref() == Some(name), phrase)
                                .clicked()
                            {
                                change = Some(json!({ "model": name }));
                            }
                        }
                    });
            });
            let t = w["threshold"].as_f64().unwrap_or(0.5);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Wakes")
                        .font(theme::regular(13.0))
                        .color(TEXT_2),
                );
                for (label, key, v) in [
                    ("Easily", "wake-easy", 0.35),
                    ("Normally", "wake-normal", 0.5),
                    ("Only when sure", "wake-sure", 0.7),
                ] {
                    let here = (t - v).abs() < 0.01;
                    if pill(
                        ui,
                        label,
                        key,
                        if here { Kind::Primary } else { Kind::Plain },
                        true,
                    )
                    .clicked()
                    {
                        change = Some(json!({ "threshold": v }));
                    }
                }
            });
            note(
                ui,
                "If it wakes by itself (the TV, talking), choose Only when sure; if it \
                 misses you, Easily.",
                TEXT_3,
            );
        }
        ui.horizontal(|ui| {
            if pill(ui, "Upload a model…", "wake-upload", Kind::Plain, true).clicked() {
                let (sh, token, ctx) = (self.shared.clone(), token.clone(), ctx.clone());
                let me = Family {
                    shared: self.shared.clone(),
                    ..Family::default()
                };
                super::pick_file(".onnx", move |file| {
                    let stem = file
                        .name()
                        .trim_end_matches(".onnx")
                        .to_lowercase()
                        .replace([' ', '-'], "_");
                    let (sh, token, ctx) = (sh.clone(), token.clone(), ctx.clone());
                    let me = Family {
                        shared: me.shared.clone(),
                        ..Family::default()
                    };
                    sh.borrow_mut().busy = true;
                    wasm_bindgen_futures::spawn_local(async move {
                        let path =
                            format!("/api/wake/models/{}", js_sys::encode_uri_component(&stem));
                        let r = super::send_file("PUT", &path, &file, token.as_deref()).await;
                        {
                            let mut s = sh.borrow_mut();
                            s.busy = false;
                            s.error = r.err();
                        }
                        me.reload(token, &ctx);
                    });
                });
            }
            for (name, label) in [
                ("hey_jarvis", "Get “Hey Jarvis”"),
                ("hey_livekit", "Get “Hey LiveKit”"),
            ] {
                if !models.iter().any(|m| m.0 == name)
                    && pill(ui, label, &format!("wake-fetch-{name}"), Kind::Plain, true).clicked()
                {
                    self.save(
                        "POST",
                        format!("/api/wake/models/{name}/fetch"),
                        None,
                        token.clone(),
                        ctx,
                    );
                }
            }
        });
        if let Some(c) = &chosen
            && pill(ui, "Remove this model", "wake-remove", Kind::Danger, true).clicked()
        {
            self.save(
                "DELETE",
                format!("/api/wake/models/{c}"),
                None,
                token.clone(),
                ctx,
            );
        }
        if let Some(c) = change {
            self.save(
                "PUT",
                "/api/wake/settings".into(),
                Some(c),
                token.clone(),
                ctx,
            );
        }
    }

    fn people_ui(
        &mut self,
        ui: &mut egui::Ui,
        home: &HomeInfo,
        faces: Option<&Value>,
        voices: Option<&Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        let face_ready = faces.is_some_and(|f| f["ready"] == true);
        // Teaching a voice fetches the voice model if need be, so the
        // buttons don't wait for it.
        let voice_ready = voices.is_some_and(|v| v["enabled"] == true || v["ready"] == true);
        section(ui, "People");
        note(
            ui,
            "Everyone Argus should know. Children and guests will be able to do less once \
             Argus can be spoken to.",
            TEXT_2,
        );
        for person in &home.people {
            let editing = self
                .editing
                .as_ref()
                .is_some_and(|(id, _)| *id == person.id);
            let c = rgb(colour_rgb(&person.colour));
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                ui.painter()
                    .circle_filled(r.center(), 13.0, c.linear_multiply(0.22));
                ui.painter()
                    .circle_stroke(r.center(), 13.0, Stroke::new(1.5, c));
                ui.painter().text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    person.initial(),
                    theme::semibold(13.0),
                    c,
                );
                if editing {
                    if let Some((_, name)) = &mut self.editing {
                        ui.add(egui::TextEdit::singleline(name).desired_width(150.0));
                    }
                } else {
                    ui.label(
                        egui::RichText::new(&person.name)
                            .font(theme::regular(14.0))
                            .color(TEXT),
                    );
                    ui.label(
                        egui::RichText::new(crate::home::role_label(&person.role))
                            .font(theme::regular(12.5))
                            .color(TEXT_3),
                    );
                    if let Some(f) = faces {
                        let n = f["people"][&person.id]["samples"].as_u64().unwrap_or(0);
                        let (text, c) = if n > 0 {
                            ("● Face", FACE_GREEN)
                        } else {
                            ("No face", TEXT_3)
                        };
                        ui.label(
                            egui::RichText::new(text)
                                .font(theme::regular(12.5))
                                .color(c),
                        );
                    }
                    if let Some(v) = voices.filter(|_| voice_ready) {
                        let n = v["people"][&person.id]["samples"].as_u64().unwrap_or(0);
                        let (text, c) = if n > 0 {
                            ("● Voice", FACE_GREEN)
                        } else {
                            ("No voice", TEXT_3)
                        };
                        ui.label(
                            egui::RichText::new(text)
                                .font(theme::regular(12.5))
                                .color(c),
                        );
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if editing {
                        let name = self
                            .editing
                            .as_ref()
                            .map(|e| e.1.clone())
                            .unwrap_or_default();
                        if pill(
                            ui,
                            "Save",
                            &format!("save-{}", person.name),
                            Kind::Primary,
                            true,
                        )
                        .clicked()
                        {
                            self.save(
                                "PUT",
                                format!("/api/home/people/{}", person.id),
                                Some(json!({ "name": name })),
                                token.clone(),
                                ctx,
                            );
                            self.editing = None;
                        }
                    } else if pill(
                        ui,
                        "Edit",
                        &format!("edit-{}", person.name),
                        Kind::Plain,
                        true,
                    )
                    .clicked()
                    {
                        self.editing = Some((person.id.clone(), person.name.clone()));
                    }
                });
            });
            if editing {
                ui.horizontal_wrapped(|ui| {
                    for (key, label) in ROLES {
                        let kind = if person.role == *key {
                            Kind::Primary
                        } else {
                            Kind::Plain
                        };
                        if pill(
                            ui,
                            label,
                            &format!("role-{}-{key}", person.name),
                            kind,
                            true,
                        )
                        .clicked()
                        {
                            self.save(
                                "PUT",
                                format!("/api/home/people/{}", person.id),
                                Some(json!({ "role": key })),
                                token.clone(),
                                ctx,
                            );
                        }
                    }
                });
                ui.horizontal(|ui| {
                    for (name, c) in PALETTE {
                        let (r, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
                        let col = rgb(*c);
                        ui.painter().circle_filled(r.center(), 10.0, col);
                        if person.colour == *name {
                            ui.painter()
                                .circle_stroke(r.center(), 12.5, Stroke::new(1.5, TEXT));
                        }
                        if resp.clicked() {
                            self.save(
                                "PUT",
                                format!("/api/home/people/{}", person.id),
                                Some(json!({ "colour": name })),
                                token.clone(),
                                ctx,
                            );
                        }
                    }
                });
                if face_ready {
                    let has = faces
                        .and_then(|f| f["people"][&person.id]["samples"].as_u64())
                        .unwrap_or(0)
                        > 0;
                    ui.horizontal(|ui| {
                        let label = if has { "Redo face" } else { "Teach face" };
                        if pill(
                            ui,
                            label,
                            &format!("face-{}", person.name),
                            Kind::Primary,
                            true,
                        )
                        .clicked()
                        {
                            self.enrol = Some((person.id.clone(), person.name.clone(), c));
                        }
                        if has
                            && pill(
                                ui,
                                "Forget face",
                                &format!("forget-face-{}", person.name),
                                Kind::Danger,
                                true,
                            )
                            .clicked()
                        {
                            self.save(
                                "DELETE",
                                format!("/api/faces/people/{}", person.id),
                                None,
                                token.clone(),
                                ctx,
                            );
                        }
                    });
                }
                if voice_ready {
                    let has = voices
                        .and_then(|v| v["people"][&person.id]["samples"].as_u64())
                        .unwrap_or(0)
                        > 0;
                    ui.horizontal(|ui| {
                        let label = if has { "Redo voice" } else { "Teach voice" };
                        if pill(
                            ui,
                            label,
                            &format!("voice-{}", person.name),
                            Kind::Primary,
                            true,
                        )
                        .clicked()
                        {
                            self.voice_enrol = Some((person.id.clone(), person.name.clone(), c));
                        }
                        if has
                            && pill(
                                ui,
                                "Forget voice",
                                &format!("forget-voice-{}", person.name),
                                Kind::Danger,
                                true,
                            )
                            .clicked()
                        {
                            self.save(
                                "DELETE",
                                format!("/api/voices/people/{}", person.id),
                                None,
                                token.clone(),
                                ctx,
                            );
                        }
                    });
                }
                ui.horizontal(|ui| {
                    if pill(
                        ui,
                        "Remove",
                        &format!("remove-{}", person.name),
                        Kind::Danger,
                        true,
                    )
                    .clicked()
                    {
                        self.save(
                            "DELETE",
                            format!("/api/home/people/{}", person.id),
                            None,
                            token.clone(),
                            ctx,
                        );
                        self.editing = None;
                    }
                    if pill(
                        ui,
                        "Done",
                        &format!("done-{}", person.name),
                        Kind::Plain,
                        true,
                    )
                    .clicked()
                    {
                        self.editing = None;
                    }
                });
            }
        }
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.new_name)
                    .hint_text("Name")
                    .desired_width(220.0),
            );
            BUTTONS.with(|b| {
                let r = edit.rect;
                b.borrow_mut()
                    .push(("new-name".into(), [r.min.x, r.min.y, r.width(), r.height()]))
            });
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ok = !self.new_name.trim().is_empty();
            if (pill(ui, "Add person", "add-person", Kind::Primary, ok).clicked() || enter) && ok {
                let name = std::mem::take(&mut self.new_name);
                self.save(
                    "POST",
                    "/api/home/people".into(),
                    Some(json!({ "name": name.trim() })),
                    token.clone(),
                    ctx,
                );
            }
        });
    }

    /// Reads `/api/faces` every few seconds while the models download.
    fn follow_download(&self, token: Option<String>, ctx: &egui::Context) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            for _ in 0..400 {
                super::sleep_ms(3_000).await;
                let Ok(b) = get_text("/api/faces", token.as_deref()).await else {
                    continue;
                };
                let v: Option<Value> = serde_json::from_str(&b).ok();
                let busy = v
                    .as_ref()
                    .is_some_and(|v| v["fetching"].as_str() == Some("downloading"));
                sh.borrow_mut().faces = v;
                ctx.request_repaint();
                if !busy {
                    break;
                }
            }
        });
    }

    /// Reads `/api/voices` every few seconds while the model downloads.
    fn follow_voices(&self, token: Option<String>, ctx: &egui::Context) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            for _ in 0..200 {
                super::sleep_ms(2_000).await;
                let Ok(b) = get_text("/api/voices", token.as_deref()).await else {
                    continue;
                };
                let v: Option<Value> = serde_json::from_str(&b).ok();
                let busy = v
                    .as_ref()
                    .is_some_and(|v| v["fetching"].as_str() == Some("downloading"));
                sh.borrow_mut().voices = v;
                ctx.request_repaint();
                if !busy {
                    break;
                }
            }
        });
    }

    /// Voice recognition: on or off, and the model.
    fn voices_ui(
        &mut self,
        ui: &mut egui::Ui,
        voices: Option<&Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Voices");
        let Some(v) = voices else {
            note(ui, "This Argus can't recognise voices.", TEXT_3);
            return;
        };
        if v["model"] != true {
            note(
                ui,
                "Argus can learn the family's voices, so on the fridge it knows who's asking \
                 (\u{201c}remind me…\u{201d} goes on the right person's reminders). It needs a \
                 small model first (30 MB, from GitHub); it runs on this computer and nothing \
                 leaves the house.",
                TEXT_2,
            );
            match v["fetching"].as_str() {
                Some("downloading") => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new("Downloading").color(TEXT_2));
                    });
                }
                other => {
                    if let Some(e) = other {
                        note(ui, e, ALERT);
                    }
                    if pill(ui, "Download model", "voices-fetch", Kind::Primary, true).clicked() {
                        self.save(
                            "POST",
                            "/api/voices/model/fetch".into(),
                            None,
                            token.clone(),
                            ctx,
                        );
                        self.follow_voices(token.clone(), ctx);
                    }
                }
            }
            return;
        }
        if let Some(e) = v["error"].as_str() {
            note(ui, &format!("The voice model didn't load: {e}"), ALERT);
        }
        let on = v["enabled"] == true;
        let taught = v["people"].as_object().map_or(0, |p| p.len());
        let line = if !on {
            "Off. Argus doesn't listen for who's talking.".to_string()
        } else if taught == 0 {
            "On. Teach each person their voice with Edit above: they read three short \
             sentences."
                .to_string()
        } else {
            "On. While someone talks to Argus on the fridge, it works out who from their \
             voice. A voice is never a password: it only helps Argus know who \u{201c}me\u{201d} is."
                .to_string()
        };
        note(ui, &line, TEXT_2);
        ui.horizontal(|ui| {
            let label = if on { "Turn off" } else { "Turn on" };
            if pill(ui, label, "voices-toggle", Kind::Plain, true).clicked() {
                self.save(
                    "PUT",
                    "/api/voices/settings".into(),
                    Some(json!({ "enabled": !on })),
                    token.clone(),
                    ctx,
                );
            }
        });
    }

    /// Face recognition: on or off, which cameras, and the models.
    fn faces_ui(
        &mut self,
        ui: &mut egui::Ui,
        home: &HomeInfo,
        faces: Option<&Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Faces");
        let Some(f) = faces else {
            note(ui, "This Argus can't recognise faces.", TEXT_3);
            return;
        };
        let have_models = f["models"]["detector"] == true && f["models"]["fingerprint"] == true;
        let fetching = f["fetching"].as_str();
        if !have_models {
            note(
                ui,
                "Argus can learn the family's faces and say who's at the door. It needs two \
                 models first (about 275 MB, from GitHub); they run on this computer's GPU and \
                 nothing leaves the house.",
                TEXT_2,
            );
            match fetching {
                Some("downloading") => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new("Downloading").color(TEXT_2));
                    });
                }
                other => {
                    if let Some(e) = other {
                        note(ui, e, ALERT);
                    }
                    if pill(ui, "Download models", "faces-fetch", Kind::Primary, true).clicked() {
                        self.save(
                            "POST",
                            "/api/faces/models/fetch".into(),
                            None,
                            token.clone(),
                            ctx,
                        );
                        self.follow_download(token.clone(), ctx);
                    }
                }
            }
            return;
        }
        if let Some(e) = f["error"].as_str() {
            note(ui, &format!("The face models didn't load: {e}"), ALERT);
        }
        let on = f["enabled"] == true;
        let watching: Vec<String> = f["watching"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let line = if !on {
            "Off. Argus doesn't look for faces.".to_string()
        } else if watching.is_empty() {
            "On, but no camera is chosen. Pick one below, or set the doorbell in House.".into()
        } else {
            format!(
                "On. When someone shows up on the {} camera{}, Argus says who it is. \
                 Teach each person their face with Edit above.",
                watching.join(" or "),
                if watching.len() > 1 { "s" } else { "" }
            )
        };
        note(ui, &line, TEXT_2);
        ui.horizontal(|ui| {
            let label = if on { "Turn off" } else { "Turn on" };
            if pill(ui, label, "faces-toggle", Kind::Plain, true).clicked() {
                self.save(
                    "PUT",
                    "/api/faces/settings".into(),
                    Some(json!({ "enabled": !on })),
                    token.clone(),
                    ctx,
                );
            }
        });
        if on {
            let chosen: Vec<String> = f["cameras"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            note(ui, "Cameras that look for faces:", TEXT_3);
            ui.horizontal_wrapped(|ui| {
                for cam in &home.cameras {
                    let is_on = watching.contains(cam);
                    let kind = if is_on { Kind::Primary } else { Kind::Plain };
                    if pill(ui, cam, &format!("faces-cam-{cam}"), kind, true).clicked() {
                        // The first change turns "the doorbell" into a list.
                        let mut next = if chosen.is_empty() {
                            watching.clone()
                        } else {
                            chosen.clone()
                        };
                        if is_on {
                            next.retain(|c| c != cam);
                        } else {
                            next.push(cam.clone());
                        }
                        self.save(
                            "PUT",
                            "/api/faces/settings".into(),
                            Some(json!({ "cameras": next })),
                            token.clone(),
                            ctx,
                        );
                    }
                }
            });
        }
    }

    fn calendar_ui(
        &mut self,
        ui: &mut egui::Ui,
        home: &HomeInfo,
        cal: Option<&CalStatus>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Google Calendar");
        let Some(cal) = cal else {
            note(ui, "Not available.", TEXT_3);
            return;
        };
        let Some(email) = cal.email.clone().filter(|_| cal.connected) else {
            note(
                ui,
                "Argus keeps the family calendar in Google, signed in as its own Google robot \
                 account (a service account), so it never needs signing in again.",
                TEXT_2,
            );
            note(
                ui,
                "1. At console.cloud.google.com, make a project and turn on the Google \
                 Calendar API.\n2. In IAM & Admin, Service accounts: create one, then Keys, \
                 Add key, JSON.\n3. Open the file it downloads, copy all of it and paste it \
                 here.",
                TEXT_2,
            );
            let edit = ui.add(
                egui::TextEdit::multiline(&mut self.key_text)
                    .hint_text("Paste the key file here")
                    .font(theme::regular(11.5))
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            );
            BUTTONS.with(|b| {
                let r = edit.rect;
                b.borrow_mut()
                    .push(("key".into(), [r.min.x, r.min.y, r.width(), r.height()]))
            });
            let ok = !self.key_text.trim().is_empty();
            if pill(ui, "Connect", "connect-google", Kind::Primary, ok).clicked() && ok {
                match serde_json::from_str::<Value>(self.key_text.trim()) {
                    Ok(v) => {
                        self.key_text.clear();
                        self.save(
                            "PUT",
                            "/api/calendar/key".into(),
                            Some(v),
                            token.clone(),
                            ctx,
                        );
                    }
                    Err(_) => {
                        self.shared.borrow_mut().error =
                            Some("That isn't the whole key file. Copy all of it.".into());
                    }
                }
            }
            return;
        };
        note(
            ui,
            &format!(
                "Connected as {email}. Share each calendar with this address: in Google \
                 Calendar on a computer, the calendar's Settings and sharing, Share with \
                 specific people, \"Make changes to events\"."
            ),
            TEXT_2,
        );
        ui.horizontal(|ui| {
            if pill(ui, "Copy address", "copy-email", Kind::Plain, true).clicked() {
                ui.ctx().copy_text(email.clone());
            }
            if pill(ui, "Disconnect", "disconnect-google", Kind::Danger, true).clicked() {
                self.save(
                    "DELETE",
                    "/api/calendar/key".into(),
                    None,
                    token.clone(),
                    ctx,
                );
            }
        });
        if let Some(e) = &cal.error {
            note(ui, e, ALERT);
        }
        for c in &cal.calendars {
            ui.horizontal(|ui| {
                let who = c
                    .person
                    .as_deref()
                    .and_then(|id| home.people.iter().find(|p| p.id == id));
                let dot = rgb(colour_rgb(who.map_or("slate", |p| p.colour.as_str())));
                let (r, _) = ui.allocate_exact_size(vec2(12.0, 28.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 5.0, dot);
                ui.label(
                    egui::RichText::new(&c.name)
                        .font(theme::regular(14.0))
                        .color(TEXT),
                );
                if !c.can_write {
                    ui.label(
                        egui::RichText::new("read only")
                            .font(theme::regular(12.0))
                            .color(TEXT_3),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let path = format!(
                        "/api/calendar/calendars/{}",
                        js_sys::encode_uri_component(&c.id)
                    );
                    if pill(
                        ui,
                        "Remove",
                        &format!("remove-cal-{}", c.name),
                        Kind::Danger,
                        true,
                    )
                    .clicked()
                    {
                        self.save("DELETE", path.clone(), None, token.clone(), ctx);
                    }
                    egui::ComboBox::from_id_salt(("cal-person", &c.id))
                        .selected_text(who.map_or("Family".to_string(), |p| p.name.clone()))
                        .width(110.0)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(who.is_none(), "Family").clicked() {
                                self.save(
                                    "PUT",
                                    path.clone(),
                                    Some(json!({ "person": null })),
                                    token.clone(),
                                    ctx,
                                );
                            }
                            for p in &home.people {
                                let on = c.person.as_deref() == Some(&p.id);
                                if ui.selectable_label(on, &p.name).clicked() {
                                    self.save(
                                        "PUT",
                                        path.clone(),
                                        Some(json!({ "person": p.id })),
                                        token.clone(),
                                        ctx,
                                    );
                                }
                            }
                        });
                });
            });
        }
        if cal.calendars.is_empty() {
            note(
                ui,
                "No calendars yet. Share one with the address above, then add it here by its \
                 owner's Gmail address (or the calendar ID from its settings).",
                TEXT_2,
            );
        }
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.cal_id)
                    .hint_text("Gmail address or calendar ID")
                    .desired_width(250.0),
            );
            BUTTONS.with(|b| {
                let r = edit.rect;
                b.borrow_mut()
                    .push(("cal-id".into(), [r.min.x, r.min.y, r.width(), r.height()]))
            });
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ok = !self.cal_id.trim().is_empty();
            if (pill(ui, "Add calendar", "add-calendar", Kind::Primary, ok).clicked() || enter)
                && ok
            {
                let id = std::mem::take(&mut self.cal_id);
                self.save(
                    "POST",
                    "/api/calendar/calendars".into(),
                    Some(json!({ "id": id.trim() })),
                    token.clone(),
                    ctx,
                );
            }
        });
    }

    fn devices_ui(
        &mut self,
        ui: &mut egui::Ui,
        home: &HomeInfo,
        devices: &[Device],
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Devices");
        if devices.is_empty() {
            note(
                ui,
                "No phones or tablets yet. Add one with Phones & tablets in Settings, then come back \
                 to mark the kitchen tablet as the fridge.",
                TEXT_2,
            );
            return;
        }
        note(
            ui,
            "The fridge opens on this screen and stays on it. Phones belong to someone.",
            TEXT_2,
        );
        for d in devices {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&d.name)
                        .font(theme::regular(14.0))
                        .color(TEXT),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let fridge = d.kind == "fridge";
                    let key = format!("fridge-{}", d.name);
                    let (label, kind) = if fridge {
                        ("Fridge", Kind::Primary)
                    } else {
                        ("Phone", Kind::Plain)
                    };
                    if pill(ui, label, &key, kind, true).clicked() {
                        self.save(
                            "PUT",
                            format!("/api/devices/{}", d.id),
                            Some(json!({ "kind": if fridge { "phone" } else { "fridge" } })),
                            token.clone(),
                            ctx,
                        );
                    }
                    if !fridge {
                        let current = d
                            .person
                            .as_ref()
                            .and_then(|id| home.people.iter().find(|p| p.id == *id))
                            .map_or("No one".to_string(), |p| p.name.clone());
                        egui::ComboBox::from_id_salt(("device-person", &d.id))
                            .selected_text(current)
                            .width(120.0)
                            .show_ui(ui, |ui| {
                                if ui.selectable_label(d.person.is_none(), "No one").clicked() {
                                    self.save(
                                        "PUT",
                                        format!("/api/devices/{}", d.id),
                                        Some(json!({ "person": null })),
                                        token.clone(),
                                        ctx,
                                    );
                                }
                                for p in &home.people {
                                    let on = d.person.as_deref() == Some(&p.id);
                                    if ui.selectable_label(on, &p.name).clicked() {
                                        self.save(
                                            "PUT",
                                            format!("/api/devices/{}", d.id),
                                            Some(json!({ "person": p.id })),
                                            token.clone(),
                                            ctx,
                                        );
                                    }
                                }
                            });
                    }
                });
            });
        }
    }

    fn place_ui(
        &mut self,
        ui: &mut egui::Ui,
        home: &HomeInfo,
        places: &[Place],
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Where the house is");
        match &home.settings.place {
            Some(pl) => note(ui, &format!("{} (for the weather)", pl.label()), TEXT),
            None => note(
                ui,
                "Not set: type your suburb or town for the weather.",
                TEXT_2,
            ),
        }
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.place_query)
                    .hint_text("Suburb or town")
                    .desired_width(220.0),
            );
            BUTTONS.with(|b| {
                let r = edit.rect;
                b.borrow_mut()
                    .push(("place".into(), [r.min.x, r.min.y, r.width(), r.height()]))
            });
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ok = self.place_query.trim().chars().count() >= 2;
            if (pill(ui, "Find", "find-place", Kind::Plain, ok).clicked() || enter) && ok {
                self.find_places(self.place_query.trim().to_owned(), token.clone(), ctx);
            }
        });
        let mut picked = None;
        for (i, pl) in places.iter().enumerate() {
            let label = pl.label();
            let resp = ui.add(
                egui::Label::new(
                    egui::RichText::new(&label)
                        .font(theme::regular(13.5))
                        .color(ACCENT),
                )
                .sense(Sense::click()),
            );
            BUTTONS.with(|b| {
                let r = resp.rect;
                b.borrow_mut().push((
                    format!("place-{i}"),
                    [r.min.x, r.min.y, r.width(), r.height()],
                ))
            });
            if resp.clicked() {
                picked = Some(pl.clone());
            }
        }
        if let Some(pl) = picked {
            self.shared.borrow_mut().places.clear();
            self.place_query.clear();
            self.save(
                "PUT",
                "/api/home/settings".into(),
                Some(json!({ "place": pl })),
                token.clone(),
                ctx,
            );
        }
    }

    fn night_ui(
        &mut self,
        ui: &mut egui::Ui,
        home: &HomeInfo,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Night");
        let night = self
            .night
            .get_or_insert_with(|| home.settings.night.clone());
        note(
            ui,
            "The fridge goes dark and shows only the clock. A touch wakes it for a minute.",
            TEXT_2,
        );
        let mut changed = false;
        ui.horizontal(|ui| {
            if switch(ui, night.enabled, "night-toggle").clicked() {
                night.enabled = !night.enabled;
                changed = true;
            }
            ui.label(egui::RichText::new("from").color(TEXT_2));
            let a = ui.add(egui::TextEdit::singleline(&mut night.from).desired_width(56.0));
            ui.label(egui::RichText::new("to").color(TEXT_2));
            let b = ui.add(egui::TextEdit::singleline(&mut night.to).desired_width(56.0));
            if a.lost_focus() || b.lost_focus() {
                changed = true;
            }
        });
        let valid = parse_hm(&night.from).is_some() && parse_hm(&night.to).is_some();
        if !valid {
            note(ui, "Times are like 22:00.", ALERT);
        }
        if changed && valid && *night != home.settings.night {
            let body = json!({ "night": night.clone() });
            self.save(
                "PUT",
                "/api/home/settings".into(),
                Some(body),
                token.clone(),
                ctx,
            );
        }
    }

    fn doorbell_ui(
        &mut self,
        ui: &mut egui::Ui,
        home: &HomeInfo,
        bell: Option<&Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Doorbell");
        note(
            ui,
            "When someone presses the doorbell, or this camera sees someone, the fridge \
             chimes (on a press) and shows them full screen, and phones get a push.",
            TEXT_2,
        );
        if home.settings.doorbell.is_some()
            && let Some(b) = bell
        {
            let (line, colour) = bell_line(b, js_sys::Date::now() as i64);
            note(ui, &line, colour);
        }
        ui.horizontal_wrapped(|ui| {
            let none = home.settings.doorbell.is_none();
            if pill(
                ui,
                "None",
                "doorbell-none",
                if none { Kind::Primary } else { Kind::Plain },
                true,
            )
            .clicked()
                && !none
            {
                self.save(
                    "PUT",
                    "/api/home/settings".into(),
                    Some(json!({ "doorbell": null })),
                    token.clone(),
                    ctx,
                );
            }
            for cam in &home.cameras {
                let on = home.settings.doorbell.as_deref() == Some(cam);
                if pill(
                    ui,
                    cam,
                    &format!("doorbell-{cam}"),
                    if on { Kind::Primary } else { Kind::Plain },
                    true,
                )
                .clicked()
                    && !on
                {
                    self.save(
                        "PUT",
                        "/api/home/settings".into(),
                        Some(json!({ "doorbell": cam })),
                        token.clone(),
                        ctx,
                    );
                }
            }
        });
        ui.add_space(16.0);
    }
}

impl Family {
    /// Answering the door: Set up > House > Door greeter.
    fn greeter_ui(
        &mut self,
        ui: &mut egui::Ui,
        g: Option<&Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        section(ui, "Door greeter");
        let Some(g) = g else {
            note(ui, "Not available.", TEXT_3);
            return;
        };
        let s = &g["settings"];
        note(
            ui,
            "When someone rings and nobody from the house answers first, Argus talks to \
             them through the doorbell: it asks who they are and to look at the camera, \
             then tells the fridge and phones, and passes on your answer. Visitors are \
             never remembered; what was said stays with the ring and goes when it goes.",
            TEXT_2,
        );
        if g["voice_ready"] != true {
            note(ui, "Needs an OpenAI key: add one in Set up > Voice.", ALERT);
        }
        let mut change: Option<Value> = None;
        let b = |k: &str| s[k] == true;
        let n = |k: &str| s[k].as_u64().unwrap_or(0);

        // A switch with a label after it.
        let row = |ui: &mut egui::Ui, key: &str, label: &str, change: &mut Option<Value>| {
            let on = s[key] == true;
            ui.horizontal(|ui| {
                if switch(ui, on, &format!("greeter-{key}")).clicked() {
                    *change = Some(json!({ key: !on }));
                }
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(label)
                        .font(theme::regular(13.0))
                        .color(TEXT_2),
                );
            });
        };
        // A row of choices for a number (or null).
        let choices = |ui: &mut egui::Ui,
                       title: &str,
                       key: &str,
                       opts: &[(&str, Value)],
                       change: &mut Option<Value>| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(title)
                        .font(theme::regular(13.0))
                        .color(TEXT_2),
                );
                for (label, v) in opts {
                    let here = &s[key] == v;
                    if pill(
                        ui,
                        label,
                        &format!("greeter-{key}-{label}"),
                        if here { Kind::Primary } else { Kind::Plain },
                        true,
                    )
                    .clicked()
                        && !here
                    {
                        *change = Some(json!({ key: v }));
                    }
                }
            });
        };

        row(ui, "enabled", "Answer the door", &mut change);
        if b("enabled") {
            let st = &g["status"];
            let line = match st["state"].as_str().unwrap_or("") {
                "waiting" => "Someone rang: waiting a moment for the house.".to_string(),
                "talking" => "Talking to someone at the door now.".to_string(),
                _ => match st["last"]["visitor"]["name"].as_str() {
                    Some(n) => format!("Last answered: {n}."),
                    None if st["last"].is_object() => {
                        "Last answered someone who didn't say.".into()
                    }
                    None => "Ready.".into(),
                },
            };
            note(ui, &line, TEXT_3);
            if let Some(e) = st["last"]["error"].as_str() {
                note(ui, &format!("Last time: {e}"), ALERT);
            }
        }

        // What it says, and when.
        let text = self.greeter_text.get_or_insert_with(|| {
            let hm = |m: u64| format!("{:02}:{:02}", m / 60, m % 60);
            (
                s["greeting"].as_str().unwrap_or_default().to_owned(),
                hm(n("quiet_from")),
                hm(n("quiet_to")),
            )
        });
        ui.label(
            egui::RichText::new("Greeting")
                .font(theme::regular(13.0))
                .color(TEXT_2),
        );
        let gr = ui.add(
            egui::TextEdit::multiline(&mut text.0)
                .desired_rows(2)
                .desired_width(f32::INFINITY),
        );
        if gr.lost_focus() && !text.0.trim().is_empty() && s["greeting"] != text.0.as_str() {
            change = Some(json!({ "greeting": text.0.trim() }));
        }
        let mut quiet_change = false;
        let quiet = b("quiet");
        ui.horizontal(|ui| {
            if switch(ui, quiet, "greeter-quiet").clicked() {
                change = Some(json!({ "quiet": !quiet }));
            }
            ui.label(egui::RichText::new("Quiet from").color(TEXT_2));
            let a = ui.add(egui::TextEdit::singleline(&mut text.1).desired_width(56.0));
            ui.label(egui::RichText::new("to").color(TEXT_2));
            let c = ui.add(egui::TextEdit::singleline(&mut text.2).desired_width(56.0));
            quiet_change = a.lost_focus() || c.lost_focus();
        });
        match (parse_hm(&text.1), parse_hm(&text.2)) {
            (Some(f), Some(t)) => {
                if quiet_change
                    && (u64::from(f) != n("quiet_from") || u64::from(t) != n("quiet_to"))
                {
                    change = Some(json!({ "quiet_from": f, "quiet_to": t }));
                }
            }
            _ => note(ui, "Times are like 22:00.", ALERT),
        }
        choices(
            ui,
            "Wait for the house",
            "wait_s",
            &[
                ("None", json!(0)),
                ("5 s", json!(5)),
                ("8 s", json!(8)),
                ("15 s", json!(15)),
                ("30 s", json!(30)),
            ],
            &mut change,
        );
        row(
            ui,
            "skip_household",
            "Stay quiet when it's someone from the house",
            &mut change,
        );
        choices(
            ui,
            "Ask for a face",
            "face_asks",
            &[
                ("Never", json!(0)),
                ("Once", json!(1)),
                ("Twice", json!(2)),
                ("3 times", json!(3)),
            ],
            &mut change,
        );
        choices(
            ui,
            "Longest call",
            "max_call_s",
            &[
                ("1 min", json!(60)),
                ("2 min", json!(120)),
                ("3 min", json!(180)),
                ("5 min", json!(300)),
            ],
            &mut change,
        );
        choices(
            ui,
            "Doorbell volume",
            "volume",
            &[
                ("Leave", Value::Null),
                ("50", json!(50)),
                ("70", json!(70)),
                ("85", json!(85)),
                ("100", json!(100)),
            ],
            &mut change,
        );
        // Voice and model.
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Voice")
                    .font(theme::regular(13.0))
                    .color(TEXT_2),
            );
            let cur = s["voice"].as_str().map(str::to_owned);
            egui::ComboBox::from_id_salt("greeter-voice")
                .selected_text(cur.as_deref().map_or("Same as Talk".into(), title_case))
                .width(120.0)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(cur.is_none(), "Same as Talk").clicked() {
                        change = Some(json!({ "voice": null }));
                    }
                    for v in g["voices"].as_array().into_iter().flatten() {
                        let v = v.as_str().unwrap_or_default();
                        if ui
                            .selectable_label(cur.as_deref() == Some(v), title_case(v))
                            .clicked()
                        {
                            change = Some(json!({ "voice": v }));
                        }
                    }
                });
            let cur = s["model"].as_str().map(str::to_owned);
            egui::ComboBox::from_id_salt("greeter-model")
                .selected_text(cur.as_deref().map_or("Same as Talk".into(), model_label))
                .width(150.0)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(cur.is_none(), "Same as Talk").clicked() {
                        change = Some(json!({ "model": null }));
                    }
                    for m in g["models"].as_array().into_iter().flatten() {
                        let m = m.as_str().unwrap_or_default();
                        if ui
                            .selectable_label(cur.as_deref() == Some(m), model_label(m))
                            .clicked()
                        {
                            change = Some(json!({ "model": m }));
                        }
                    }
                });
        });
        if s["model"]
            .as_str()
            .is_some_and(|m| m.starts_with("gpt-live"))
        {
            note(
                ui,
                "With GPT-Live the greeter also sees the doorbell's video while it talks (it goes \
                 to OpenAI for the call), and it handles being talked over itself. About US 7 \
                 cents a minute.",
                TEXT_3,
            );
        }
        row(
            ui,
            "announce_fridge",
            "Show who it is on the fridge",
            &mut change,
        );
        row(ui, "announce_phones", "Tell phones who it is", &mut change);
        row(
            ui,
            "keep_transcript",
            "Keep what was said with the ring",
            &mut change,
        );

        // Talking and listening at once.
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new("Talking and listening")
                .font(theme::semibold(13.0))
                .color(TEXT),
        );
        row(
            ui,
            "talk_over",
            "Visitors can talk over Argus (it stops)",
            &mut change,
        );
        if !b("talk_over") {
            note(
                ui,
                "Off: Argus doesn't listen while it talks, so visitors wait for it to finish.",
                TEXT_3,
            );
        }
        row(
            ui,
            "echo_cancel",
            "Take Argus's own voice out of the doorbell's mic",
            &mut change,
        );
        row(
            ui,
            "noise_suppression",
            "Turn down street noise",
            &mut change,
        );
        if b("talk_over") {
            choices(
                ui,
                "Stops",
                "sensitivity",
                &[
                    ("Only when sure", json!("low")),
                    ("Normally", json!("medium")),
                    ("Easily", json!("high")),
                ],
                &mut change,
            );
            choices(
                ui,
                "after talking over it for",
                "interrupt_ms",
                &[
                    ("0.2 s", json!(200)),
                    ("0.4 s", json!(400)),
                    ("0.7 s", json!(700)),
                    ("1 s", json!(1000)),
                ],
                &mut change,
            );
            row(
                ui,
                "ignore_own_words",
                "Ignore its own voice if it hears it back",
                &mut change,
            );
        }
        choices(
            ui,
            "Echo delay",
            "echo_delay_ms",
            &[
                ("Measure", Value::Null),
                ("300 ms", json!(300)),
                ("600 ms", json!(600)),
                ("900 ms", json!(900)),
                ("1.2 s", json!(1200)),
            ],
            &mut change,
        );
        let last = &g["status"]["last"];
        if let Some(d) = last["echo_delay_ms"].as_i64() {
            note(
                ui,
                &format!(
                    "Last call: echo came back after {d} ms; talked over {} times; {} echoes ignored.",
                    last["interruptions"].as_u64().unwrap_or(0),
                    last["echoes_dropped"].as_u64().unwrap_or(0)
                ),
                TEXT_3,
            );
        }
        note(
            ui,
            "If Argus cuts itself off, choose Only when sure; if visitors can't stop it, Easily.",
            TEXT_3,
        );
        ui.horizontal(|ui| {
            if pill(ui, "Test greeting", "greeter-test", Kind::Plain, true).clicked() {
                self.save("POST", "/api/greeter/test".into(), None, token.clone(), ctx);
            }
            note(ui, "Plays the greeting out of the doorbell.", TEXT_3);
        });
        if let Some(c) = change {
            self.save(
                "PUT",
                "/api/greeter/settings".into(),
                Some(c),
                token.clone(),
                ctx,
            );
        }
        ui.add_space(16.0);
    }
}

/// What Argus knows about the doorbell button, for Set up.
fn bell_line(b: &Value, now_ms: i64) -> (String, Color32) {
    if let Some(e) = b["error"].as_str() {
        return (format!("Can't reach the doorbell: {e}"), ALERT);
    }
    match b["supported"].as_bool() {
        None => ("Checking the doorbell button…".into(), TEXT_3),
        Some(false) => (
            "This camera doesn't report button presses, so only people it sees pop up.".into(),
            TEXT_3,
        ),
        Some(true) => {
            let when = b["last_ring_ms"].as_i64().map(|t| {
                let min = (now_ms - t).max(0) / 60_000;
                match min {
                    0 => "just now".to_string(),
                    1..=59 => format!("{min} min ago"),
                    _ if min < 48 * 60 => format!("{} h ago", min / 60),
                    _ => format!("{} days ago", min / 1440),
                }
            });
            let line = match when {
                Some(w) => format!("Listening for the button. Last rang {w}."),
                None => "Listening for the button. No rings yet.".into(),
            };
            (line, TEXT_3)
        }
    }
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

fn model_label(m: &str) -> String {
    if m.starts_with("gpt-live") {
        format!("GPT-Live ({m})")
    } else if m.ends_with("-mini") {
        format!("Mini ({m})")
    } else {
        format!("Best ({m})")
    }
}

fn title_case(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(r.x_range(), r.center().y, Stroke::new(1.0, LINE));
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(title)
            .font(theme::semibold(14.0))
            .color(TEXT),
    );
}
