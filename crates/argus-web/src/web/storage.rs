//! Settings > Storage (main token only): what the recordings take against
//! the limit and how far back they go, per camera, the room left on the
//! disk, and whether anything is copied to object storage.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, pos2, vec2};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill, draw_switch};
use super::theme::{self, ACCENT, ALERT, BG, LINE, TEXT, TEXT_2, TEXT_3};
use super::{UNAUTHORIZED, get_text, request, sleep_ms};
use crate::storage::{MOST_FULL_DAYS, Storage as Data, size, span};

pub const WIDTH: f32 = 480.0;
/// The open panel is refreshed this often (ms).
const EVERY_MS: i32 = 60_000;

#[derive(Default)]
struct Shared {
    data: Option<Data>,
    error: Option<String>,
    open: bool,
    /// Bumped on each open and sign-out, so old loops stop.
    generation: u64,
    /// Days at full resolution picked but not saved yet.
    draft: Option<Option<u32>>,
    saving: bool,
    save_error: Option<String>,
    /// Buttons drawn this frame, (key, [x, y, w, h]), for scripts.
    buttons: Vec<(&'static str, [f32; 4])>,
}

#[derive(Default)]
pub struct Storage {
    shared: Rc<RefCell<Shared>>,
}

impl Storage {
    pub fn is_open(&self) -> bool {
        self.shared.borrow().open
    }

    pub fn close(&mut self) {
        let mut s = self.shared.borrow_mut();
        s.open = false;
        s.draft = None;
        s.save_error = None;
    }

    pub fn forget(&mut self) {
        let generation = self.shared.borrow().generation + 1;
        *self.shared.borrow_mut() = Shared {
            generation,
            ..Shared::default()
        };
    }

    pub fn stats(&self) -> Value {
        let s = self.shared.borrow();
        json!({
            "open": s.open,
            "loaded": s.data.is_some(),
            "error": s.error,
            "full_days": s.data.as_ref().map(|d| d.full_days),
            "draft": s.draft,
            "buttons": s.buttons,
        })
    }

    /// Opens the panel and keeps it fresh while open.
    pub fn show(&mut self, token: Option<String>, ctx: &egui::Context) {
        let generation = {
            let mut s = self.shared.borrow_mut();
            s.open = true;
            s.error = None;
            s.generation += 1;
            s.generation
        };
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            loop {
                let r = get_text("/api/storage", token.as_deref())
                    .await
                    .and_then(|b| serde_json::from_str::<Data>(&b).map_err(|e| e.to_string()));
                {
                    let mut s = sh.borrow_mut();
                    if !s.open || s.generation != generation {
                        return;
                    }
                    match r {
                        Ok(d) => {
                            s.data = Some(d);
                            s.error = None;
                        }
                        Err(e) => {
                            s.error = Some(if e == UNAUTHORIZED {
                                "The server refused this token.".into()
                            } else {
                                format!("Couldn't load storage ({e}).")
                            });
                        }
                    }
                }
                ctx.request_repaint();
                sleep_ms(EVERY_MS).await;
            }
        });
    }

    /// Saves the days picked.
    fn save(&self, full_days: Option<u32>, token: Option<String>, ctx: &egui::Context) {
        let generation = {
            let mut s = self.shared.borrow_mut();
            s.saving = true;
            s.save_error = None;
            s.generation
        };
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let body = json!({"full_days": full_days}).to_string();
            let r = request("PUT", "/api/storage", Some(&body), token.as_deref())
                .await
                .and_then(|b| serde_json::from_str::<Data>(&b).map_err(|e| e.to_string()));
            let mut s = sh.borrow_mut();
            s.saving = false;
            if s.generation != generation {
                return;
            }
            match r {
                Ok(d) => {
                    s.data = Some(d);
                    s.draft = None;
                }
                Err(e) => s.save_error = Some(format!("Couldn't save ({e}).")),
            }
            ctx.request_repaint();
        });
    }

    /// The panel, on the right (the whole screen on phones).
    pub fn ui(&mut self, ui: &mut egui::Ui, panel: Rect, token: Option<String>) {
        self.shared.borrow_mut().buttons.clear();
        let p = ui.painter().clone();
        p.rect_filled(panel, CornerRadius::ZERO, BG);
        p.vline(panel.left() + 0.5, panel.y_range(), Stroke::new(1.0, LINE));
        let _ = ui.interact(panel, ui.scope_id().with("storage-bg"), Sense::click());
        let inner = panel.shrink2(vec2(16.0, 12.0));
        let (data, error) = {
            let s = self.shared.borrow();
            (s.data.clone(), s.error.clone())
        };
        let mut close = ui.input(|i| i.key_pressed(egui::Key::Escape));
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Room for the scroll bar, which floats over the content.
                    ui.set_width(ui.available_width() - 10.0);
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Storage")
                                .font(theme::semibold(17.0))
                                .color(TEXT),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let r = draw_pill(ui, "Close", Kind::Plain, true);
                            self.remember("close", r.rect);
                            close |= r.clicked();
                        });
                    });
                    if let Some(e) = &error {
                        note(ui, e, ALERT);
                    }
                    match &data {
                        Some(d) => self.body(ui, d, token.clone()),
                        None if error.is_none() => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(egui::RichText::new("Loading").color(TEXT_2));
                            });
                        }
                        None => {}
                    }
                });
        });
        if close {
            self.close();
        }
    }
}

impl Storage {
    fn remember(&self, key: &'static str, r: Rect) {
        self.shared
            .borrow_mut()
            .buttons
            .push((key, [r.min.x, r.min.y, r.width(), r.height()]));
    }

    fn body(&self, ui: &mut egui::Ui, d: &Data, token: Option<String>) {
        hero(ui, d);
        card(ui, |ui| recordings(ui, d));
        if let Some(w) = d.warning() {
            note(ui, &w, ALERT);
        }
        section(ui, "What is kept", "");
        card(ui, |ui| self.kept(ui, d, token));
        details(ui, d);
    }

    /// For how long everything stays at full resolution.
    fn kept(&self, ui: &mut egui::Ui, d: &Data, token: Option<String>) {
        let (draft, saving, error) = {
            let s = self.shared.borrow();
            (s.draft, s.saving, s.save_error.clone())
        };
        let days = draft.unwrap_or(d.full_days);
        let mut pick = days;
        ui.horizontal(|ui| {
            ui.set_min_height(32.0);
            label(ui, "Thin out older footage");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let r = draw_switch(ui, days.is_some(), "storage-thin");
                self.remember("thin", r.rect);
                if r.clicked() {
                    pick = match days {
                        Some(_) => None,
                        None => Some(d.full_days.unwrap_or(2)),
                    };
                }
            });
        });
        if let Some(n) = days {
            ui.horizontal(|ui| {
                ui.set_min_height(32.0);
                label(ui, "Keep everything for");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let r = draw_pill(ui, "+", Kind::Plain, n < MOST_FULL_DAYS);
                    self.remember("more", r.rect);
                    if r.clicked() {
                        pick = Some(n + 1);
                    }
                    ui.label(
                        egui::RichText::new(span(f64::from(n)))
                            .font(theme::semibold(14.0))
                            .color(TEXT),
                    );
                    let r = draw_pill(ui, "−", Kind::Plain, n > 1);
                    self.remember("fewer", r.rect);
                    if r.clicked() {
                        pick = Some(n - 1);
                    }
                });
            });
        }
        note(
            ui,
            if days.is_some() {
                "After that, full resolution stays only around events, such as a person or a \
                 vehicle. Low resolution stays around the clock."
            } else {
                "Everything stays at full resolution until the limit is reached."
            },
            TEXT_2,
        );
        if let Some(t) = d.fit_line(days) {
            note(ui, &t, TEXT);
        }
        if pick != days {
            let mut s = self.shared.borrow_mut();
            s.draft = (pick != d.full_days).then_some(pick);
            s.save_error = None;
        }
        if let Some(e) = &error {
            note(ui, e, ALERT);
        }
        if draft.is_some() {
            let warning = d.save_warning(days);
            if let Some(w) = &warning {
                note(ui, w, ALERT);
            }
            ui.horizontal(|ui| {
                let kind = if warning.is_some() {
                    Kind::Danger
                } else {
                    Kind::Primary
                };
                let r = draw_pill(ui, "Save", kind, !saving);
                self.remember("save", r.rect);
                if r.clicked() {
                    self.save(days, token, ui.ctx());
                }
                let r = draw_pill(ui, "Cancel", Kind::Plain, !saving);
                self.remember("cancel", r.rect);
                if r.clicked() {
                    self.shared.borrow_mut().draft = None;
                }
            });
        }
    }
}

fn label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .font(theme::regular(13.5))
            .color(TEXT),
    );
}

fn details(ui: &mut egui::Ui, d: &Data) {
    section(ui, "By camera", "full + low resolution");
    cameras(ui, d);
    section(ui, "This disk", "");
    disk(ui, d);
    section(
        ui,
        "Cloud copy (S3)",
        if d.cloud.connected {
            "connected"
        } else {
            "not connected"
        },
    );
    note(ui, &d.cloud_line(), TEXT_2);
}

/// How far back the footage goes, the figure that matters most.
fn hero(ui: &mut egui::Ui, d: &Data) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::hover());
    let p = ui.painter();
    let big = p.text(
        r.left_center(),
        Align2::LEFT_CENTER,
        d.days().map_or("No footage".into(), span),
        theme::semibold(34.0),
        TEXT,
    );
    if let Some(ms) = d.recordings.oldest_ms {
        p.text(
            pos2(big.right() + 12.0, r.center().y + 9.0),
            Align2::LEFT_BOTTOM,
            format!("of footage, since {}", when(ms)),
            theme::regular(12.5),
            TEXT_2,
        );
    }
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::NONE
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(theme::TILE_RADIUS))
        .inner_margin(14.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

fn recordings(ui: &mut egui::Ui, d: &Data) {
    let used = size(d.recordings.bytes);
    match d.recordings.budget_bytes {
        Some(b) => {
            figures(
                ui,
                "Recordings",
                TEXT,
                &used,
                &format!("of {} limit", size(b)),
            );
            bar(ui, &[(d.recordings.bytes, ACCENT)], b);
        }
        None => figures(ui, "Recordings", TEXT, &used, ""),
    }
    note(ui, &d.retention(), TEXT_2);
}

fn cameras(ui: &mut egui::Ui, d: &Data) {
    let list = d.cameras();
    if list.is_empty() {
        note(ui, "No recordings yet.", TEXT_3);
        return;
    }
    let max = list[0].total();
    for c in &list {
        separator(ui);
        figures(
            ui,
            &c.name,
            TEXT,
            &size(c.total()),
            &format!("{} + {}", size(c.full), size(c.low)),
        );
        bar(
            ui,
            &[(c.full, ACCENT), (c.low, ACCENT.gamma_multiply(0.45))],
            max,
        );
    }
    separator(ui);
}

fn disk(ui: &mut egui::Ui, d: &Data) {
    if let Some(k) = &d.disk {
        let used = k.total_bytes.saturating_sub(k.free_bytes);
        let others = used.saturating_sub(d.total());
        bar(ui, &[(d.total(), ACCENT), (others, TEXT_3)], k.total_bytes);
        figures(
            ui,
            "Free",
            TEXT,
            &size(k.free_bytes),
            &format!("of {}", size(k.total_bytes)),
        );
        separator(ui);
        figures(ui, "Everything but Argus", TEXT, &size(others), "");
        separator(ui);
    }
    figures(ui, "Argus", ACCENT, &size(d.total()), "");
    for (name, bytes) in [
        ("Recordings", d.recordings.bytes),
        ("Event pictures", d.event_stills_bytes),
        ("Index, faces and settings", d.other_bytes),
    ] {
        figures(ui, &format!("   {name}"), TEXT_2, &size(bytes), "");
    }
}

/// A row: a label, and on the right a figure with a grey remark after it.
fn figures(ui: &mut egui::Ui, label: &str, colour: Color32, value: &str, remark: &str) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
    let p = ui.painter();
    p.text(
        r.left_center(),
        Align2::LEFT_CENTER,
        label,
        theme::regular(13.0),
        colour,
    );
    let mut x = r.right();
    if !remark.is_empty() {
        let g = p.text(
            r.right_center(),
            Align2::RIGHT_CENTER,
            remark,
            theme::mono(11.0),
            TEXT_3,
        );
        x = g.left() - 8.0;
    }
    p.text(
        pos2(x, r.center().y),
        Align2::RIGHT_CENTER,
        value,
        theme::mono(11.5),
        TEXT,
    );
}

/// A bar of parts out of `of`, side by side on a dark track.
fn bar(ui: &mut egui::Ui, parts: &[(u64, Color32)], of: u64) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
    let track = Rect::from_center_size(r.center(), vec2(r.width(), 6.0));
    let p = ui.painter();
    p.rect_filled(track, CornerRadius::same(3), LINE);
    let mut x = track.left();
    for &(n, colour) in parts {
        let w = (n as f64 / of.max(1) as f64) as f32 * track.width();
        let end = (x + w).min(track.right());
        p.rect_filled(
            Rect::from_min_max(pos2(x, track.top()), pos2(end, track.bottom())),
            CornerRadius::same(3),
            colour,
        );
        x = end;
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

/// A section title with a grey hint on the right.
fn section(ui: &mut egui::Ui, title: &str, hint: &str) {
    ui.add_space(8.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
    let p = ui.painter();
    p.text(
        r.left_center(),
        Align2::LEFT_CENTER,
        title,
        theme::semibold(14.0),
        TEXT,
    );
    p.text(
        r.right_center(),
        Align2::RIGHT_CENTER,
        hint,
        theme::regular(12.0),
        TEXT_3,
    );
}

fn separator(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(r.x_range(), r.center().y, Stroke::new(1.0, LINE));
}

/// "Fri 25 Dec, 14:44" in local time.
fn when(ms: f64) -> String {
    let (time, day) = super::search::when(ms as i64);
    format!("{day}, {time}")
}
