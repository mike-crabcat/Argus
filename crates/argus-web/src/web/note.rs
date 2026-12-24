//! A notification in full: its whole text, and for an event its picture,
//! what was seen or said, and a button to watch it. Opened by tapping the
//! notification, or from Activity > Alerts.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{self, CornerRadius, Rect, Sense, TextureHandle, pos2, vec2};
use serde_json::{Value, json};
use wasm_bindgen::JsCast;

use super::phones::{Kind, draw_pill};
use super::search::Greeting;
use super::theme::{self, ALERT, BG, TEXT, TEXT_2, TEXT_3};
use super::{fetch_image, send, sleep_ms};
use crate::note::{About, about};

/// The page's widest column, on a computer.
const WIDTH: f32 = 640.0;
/// A new event's picture and summary come a little after its
/// notification: look again this often (ms), this many times.
const AGAIN_MS: i32 = 5_000;
const AGAIN: usize = 24;

thread_local! {
    /// Buttons drawn this frame, (key, [x, y, w, h]), for scripts.
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

#[derive(Default)]
struct Shared {
    /// The note being shown (None: closed).
    id: Option<String>,
    note: Option<Value>,
    picture: Option<TextureHandle>,
    error: Option<String>,
    /// Bumped on each open and close, so old loads stop.
    generation: u64,
}

#[derive(Default)]
pub struct NotePage {
    shared: Rc<RefCell<Shared>>,
}

fn js_push(method: &str, arg: Option<&str>) -> Option<String> {
    let w = web_sys::window()?;
    let p = js_sys::Reflect::get(&w, &"argusPush".into()).ok()?;
    let f: js_sys::Function = js_sys::Reflect::get(&p, &method.into())
        .ok()?
        .dyn_into()
        .ok()?;
    let r = match arg {
        Some(a) => f.call1(&p, &a.into()),
        None => f.call0(&p),
    };
    r.ok()?.as_string().filter(|s| !s.is_empty())
}

/// The notification tapped since last asked, while the app was running.
pub fn tapped() -> Option<String> {
    js_push("takeOpened", None)
}

/// "Today 07:51", "Tue 07:51" or "3 Dec 07:51", in local time.
fn when(ms: f64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms));
    let now = js_sys::Date::new_0();
    let time = format!("{:02}:{:02}", d.get_hours(), d.get_minutes());
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if d.to_date_string() == now.to_date_string() {
        format!("Today {time}")
    } else {
        let m = MONTHS[d.get_month() as usize % 12];
        format!("{} {m} {time}", d.get_date())
    }
}

impl NotePage {
    pub fn is_open(&self) -> bool {
        self.shared.borrow().id.is_some()
    }

    pub fn close(&mut self) {
        let generation = self.shared.borrow().generation + 1;
        *self.shared.borrow_mut() = Shared {
            generation,
            ..Default::default()
        };
    }

    pub fn show(&mut self, id: &str, token: Option<String>, ctx: &egui::Context) {
        js_push("seen", Some(id));
        if self.shared.borrow().id.as_deref() == Some(id) {
            return;
        }
        self.close();
        self.shared.borrow_mut().id = Some(id.to_owned());
        let generation = self.shared.borrow().generation;
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        let path = format!("/api/notes/{}", super::urlencode(id));
        wasm_bindgen_futures::spawn_local(async move {
            for _ in 0..AGAIN {
                let r = send("GET", &path, None, None, token.as_deref()).await;
                if sh.borrow().generation != generation {
                    return;
                }
                let note = match r {
                    Ok((200, b)) => serde_json::from_str::<Value>(&b).unwrap_or_default(),
                    Ok((404, _)) => {
                        sh.borrow_mut().error =
                            Some("Argus no longer has this notification.".into());
                        ctx.request_repaint();
                        return;
                    }
                    // Often the phone is just waking up: try again.
                    Ok((code, _)) => {
                        fail(&sh, format!("HTTP {code}"));
                        ctx.request_repaint();
                        sleep_ms(1_000).await;
                        continue;
                    }
                    Err(e) => {
                        fail(&sh, e);
                        ctx.request_repaint();
                        sleep_ms(1_000).await;
                        continue;
                    }
                };
                let still = note["event"]["stills"][0].as_str().map(String::from);
                let settled = note["event"].is_null()
                    || (still.is_some() && note["event"]["summary"].is_string());
                {
                    let mut s = sh.borrow_mut();
                    s.note = Some(note);
                    s.error = None;
                }
                ctx.request_repaint();
                let need = sh.borrow().picture.is_none();
                if let Some(key) = still.filter(|_| need)
                    && let Ok((size, _, rgba)) =
                        fetch_image(&format!("/api/media/{key}"), token.as_deref(), 1280).await
                {
                    if sh.borrow().generation != generation {
                        return;
                    }
                    let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
                    let t = ctx.load_texture("note-still", img, Default::default());
                    sh.borrow_mut().picture = Some(t);
                    ctx.request_repaint();
                }
                if settled {
                    return;
                }
                sleep_ms(AGAIN_MS).await;
                if sh.borrow().generation != generation {
                    return;
                }
            }
        });
    }

    pub fn stats(&self) -> Value {
        let s = self.shared.borrow();
        json!({
            "id": s.id,
            "title": s.note.as_ref().map(|n| n["title"].clone()),
            "text": s.note.as_ref().map(|n| n["text"].clone()),
            "picture": s.picture.is_some(),
            "error": s.error,
            "buttons": BUTTONS.with(|b| b.borrow().clone()),
        })
    }

    /// The page, over everything. Returns what to go to when its button is
    /// pressed. `inset` is the phone's home indicator.
    pub fn ui(&mut self, ctx: &egui::Context, inset: f32) -> Option<About> {
        BUTTONS.with(|b| b.borrow_mut().clear());
        if !self.is_open() {
            return None;
        }
        let (note, picture, error) = {
            let s = self.shared.borrow();
            (s.note.clone(), s.picture.clone(), s.error.clone())
        };
        let full = ctx.content_rect();
        let mut go = None;
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        egui::Area::new(egui::Id::unique("argus-note"))
            .order(egui::Order::Foreground)
            .fixed_pos(full.min)
            .show(ctx, |ui| {
                ui.set_min_size(full.size());
                ui.painter().rect_filled(full, CornerRadius::ZERO, BG);
                let _ = ui.interact(full, ui.scope_id().with("note-bg"), Sense::click());
                let w = (full.width() - 32.0).min(WIDTH);
                let inner = Rect::from_min_max(
                    pos2(full.center().x - w / 2.0, full.top() + 12.0),
                    pos2(full.center().x + w / 2.0, full.bottom() - inset - 12.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
                    // As tall as the button, so both sit on one line.
                    let bar = vec2(ui.available_width(), 32.0);
                    let row = egui::Layout::left_to_right(egui::Align::Center);
                    ui.allocate_ui_with_layout(bar, row, |ui| {
                        ui.label(
                            egui::RichText::new("Notification")
                                .font(theme::regular(13.0))
                                .color(TEXT_2),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            close |= button(ui, "Close", "close", Kind::Plain);
                        });
                    });
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            // Room for the floating scroll bar.
                            ui.set_width(ui.available_width() - 10.0);
                            match &note {
                                Some(n) => go = body(ui, n, picture.as_ref()),
                                None if error.is_none() => {
                                    ui.spinner();
                                }
                                None => {}
                            }
                            if let (None, Some(e)) = (&note, &error) {
                                text(ui, e, 14.0, ALERT);
                            }
                        });
                });
            });
        if close || go.is_some() {
            self.close();
        }
        go
    }
}

fn fail(sh: &Rc<RefCell<Shared>>, e: String) {
    sh.borrow_mut().error = Some(format!("Couldn't load this yet: {e}"));
}

fn button(ui: &mut egui::Ui, label: &str, key: &str, kind: Kind) -> bool {
    let r = draw_pill(ui, label, kind, true);
    BUTTONS.with(|b| {
        b.borrow_mut().push((
            key.to_owned(),
            [r.rect.min.x, r.rect.min.y, r.rect.width(), r.rect.height()],
        ))
    });
    r.clicked()
}

fn text(ui: &mut egui::Ui, t: &str, size: f32, color: egui::Color32) {
    let t = egui::RichText::new(t)
        .font(theme::regular(size))
        .color(color);
    ui.add(egui::Label::new(t).wrap());
}

fn body(ui: &mut egui::Ui, n: &Value, picture: Option<&TextureHandle>) -> Option<About> {
    let s = |v: &Value| v.as_str().unwrap_or("").trim().to_owned();
    ui.add_space(4.0);
    ui.add(
        egui::Label::new(
            egui::RichText::new(s(&n["title"]))
                .font(theme::semibold(21.0))
                .color(TEXT),
        )
        .wrap(),
    );
    let mut line = when(n["at_ms"].as_f64().unwrap_or(0.0));
    if let Some(c) = n["camera"].as_str() {
        line = format!("{line} · {c}");
    }
    ui.label(
        egui::RichText::new(line)
            .font(theme::mono(12.0))
            .color(TEXT_3),
    );
    let ev = &n["event"];
    if let Some(t) = picture {
        let [tw, th] = t.size();
        // At most half the screen, so the text below shows too.
        let aspect = tw.max(1) as f32 / th.max(1) as f32;
        let w = ui
            .available_width()
            .min(ui.ctx().content_rect().height() * 0.5 * aspect);
        let size = vec2(w, w / aspect);
        ui.add(
            egui::Image::new((t.id(), size)).corner_radius(CornerRadius::same(theme::TILE_RADIUS)),
        );
    } else if !ev.is_null() {
        let why = if ev["stills"].as_array().is_some_and(|a| !a.is_empty()) {
            "Loading the picture…"
        } else {
            "No picture yet."
        };
        text(ui, why, 12.5, TEXT_3);
    }
    let said = s(&n["text"]);
    text(ui, &said, 15.0, TEXT);
    // What Argus has worked out since, unless the text says so already.
    if let Some(sum) = ev["summary"].as_str().filter(|x| !said.contains(x.trim())) {
        text(ui, sum, 14.0, TEXT_2);
    }
    if let Ok(g) = serde_json::from_value::<Greeting>(ev["greeter"].clone()) {
        for l in g.transcript() {
            text(ui, &l, 13.0, TEXT_2);
        }
    }
    let to = about(n["url"].as_str().unwrap_or(""));
    let label = match &to {
        About::Replay { .. } => "Watch the recording",
        About::Garage => "Open the garage door panel",
        About::Spend => "See spending",
        About::Nothing => return None,
    };
    ui.add_space(6.0);
    button(ui, label, "go", Kind::Primary).then_some(to)
}
