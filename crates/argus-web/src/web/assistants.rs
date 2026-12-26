//! Settings > Assistants (admin only): other agents that may use this
//! house, what each may do, and what each did last. Adding one shows its
//! address and key, once; every switch is saved as it's flipped.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, Stroke, vec2};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill, draw_switch};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{get_text, origin, request};
use crate::assistants::{Assistant, AssistantsInfo, PERMISSIONS};
use crate::{ago, is_local_url};

pub const WIDTH: f32 = 460.0;
/// Log lines shown before "Show more".
const FEW: usize = 4;

thread_local! {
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

fn pill(ui: &mut egui::Ui, label: &str, key: &str, kind: Kind, enabled: bool) -> egui::Response {
    let r = draw_pill(ui, label, kind, enabled);
    remember(key, r.rect);
    r
}

/// A new assistant's key, until Done: the server keeps only its hash.
struct NewKey {
    name: String,
    key: String,
}

#[derive(Default)]
struct State {
    info: Option<AssistantsInfo>,
    new_key: Option<NewKey>,
    error: Option<String>,
    busy: bool,
}

#[derive(Default)]
pub struct Assistants {
    state: Rc<RefCell<State>>,
    open: bool,
    name_input: String,
    /// The one whose Remove was pressed once.
    removing: Option<String>,
    /// Those whose whole log shows.
    all_log: Vec<String>,
}

impl Assistants {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
        self.removing = None;
        self.state.borrow_mut().new_key = None;
    }

    /// Signed out: nothing of this stays.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    pub fn show(&mut self, token: Option<String>, ctx: &egui::Context) {
        self.open = true;
        self.state.borrow_mut().error = None;
        Self::reload(self.state.clone(), token, ctx.clone());
    }

    fn reload(st: Rc<RefCell<State>>, token: Option<String>, ctx: egui::Context) {
        wasm_bindgen_futures::spawn_local(async move {
            let r = get_text("/api/assistants", token.as_deref()).await;
            {
                let mut s = st.borrow_mut();
                match r.and_then(|b| serde_json::from_str(&b).map_err(|e| e.to_string())) {
                    Ok(i) => s.info = Some(i),
                    Err(e) => s.error = Some(e),
                }
            }
            ctx.request_repaint();
        });
    }

    fn send(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        let (st, token, ctx) = (self.state.clone(), token.clone(), ctx.clone());
        {
            let mut s = st.borrow_mut();
            s.busy = true;
            s.error = None;
        }
        wasm_bindgen_futures::spawn_local(async move {
            let body = body.map(|b| b.to_string());
            let r = request(method, &path, body.as_deref(), token.as_deref()).await;
            {
                let mut s = st.borrow_mut();
                s.busy = false;
                match r {
                    Ok(b) => {
                        // Only adding answers with a key.
                        let v: Value = serde_json::from_str(&b).unwrap_or_default();
                        if let (Some(key), Some(name)) =
                            (v["key"].as_str(), v["assistant"]["name"].as_str())
                        {
                            s.new_key = Some(NewKey {
                                name: name.into(),
                                key: key.into(),
                            });
                        }
                    }
                    Err(e) => s.error = Some(e),
                }
            }
            Self::reload(st, token, ctx);
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, panel: Rect, token: Option<String>, now_ms: f64) {
        BUTTONS.with(|b| b.borrow_mut().clear());
        if !self.open {
            return;
        }
        let ctx = ui.ctx().clone();
        let p = ui.painter().clone();
        p.rect_filled(panel, CornerRadius::ZERO, BG);
        p.vline(panel.left() + 0.5, panel.y_range(), Stroke::new(1.0, LINE));
        let _ = ui.interact(panel, ui.scope_id().with("assistants-bg"), Sense::click());
        let (info, error, busy) = {
            let s = self.state.borrow();
            (s.info.clone(), s.error.clone(), s.busy)
        };
        let inner = panel.shrink2(vec2(16.0, 12.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    ui.horizontal(|ui| {
                        words(ui, "Assistants", theme::semibold(17.0), TEXT);
                        if busy {
                            ui.spinner();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill(ui, "Close", "close", Kind::Plain, true).clicked() {
                                self.close();
                            }
                        });
                    });
                    note(
                        ui,
                        "Other agents that can use Argus for you. Each has its own key and does \
                         only what you allow. None can move the garage door, change settings or \
                         see anyone's saved face.",
                        TEXT_2,
                    );
                    if let Some(e) = &error {
                        note(ui, e, ALERT);
                    }
                    let Some(info) = info else {
                        if error.is_none() {
                            ui.spinner();
                        }
                        return;
                    };
                    self.key_ui(ui, &info);
                    for a in &info.assistants {
                        self.one_ui(ui, a, &token, &ctx, now_ms);
                    }
                    self.add_ui(ui, &info, busy, &token, &ctx);
                    ui.add_space(16.0);
                });
        });
    }

    /// The new assistant's address and key.
    fn key_ui(&mut self, ui: &mut egui::Ui, info: &AssistantsInfo) {
        let Some((name, key)) = self
            .state
            .borrow()
            .new_key
            .as_ref()
            .map(|k| (k.name.clone(), k.key.clone()))
        else {
            return;
        };
        let base = info.public_url.clone().unwrap_or_else(origin);
        let url = format!("{base}{}", info.path);
        let mut done = false;
        egui::Frame::NONE
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, ACCENT))
            .corner_radius(CornerRadius::same(theme::TILE_RADIUS))
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                words(ui, &format!("Connect {name}"), theme::semibold(14.0), TEXT);
                note(
                    ui,
                    &format!(
                        "Add Argus to {name} as an MCP server over HTTP, with these. The key is \
                         shown only now; if it's lost, remove {name} and add it again."
                    ),
                    TEXT_2,
                );
                for (label, value, copy, id) in [
                    ("Address", url.as_str(), url.clone(), "copy-address"),
                    (
                        "Authorization header",
                        &format!("Bearer {}…", &key[..8.min(key.len())]),
                        format!("Bearer {key}"),
                        "copy-key",
                    ),
                ] {
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill(ui, "Copy", id, Kind::Plain, true).clicked() {
                                ui.ctx().copy_text(copy);
                            }
                            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                words(ui, label, theme::regular(12.0), TEXT_3);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(value)
                                            .font(theme::mono(12.0))
                                            .color(TEXT),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    });
                }
                if is_local_url(&url) {
                    note(
                        ui,
                        "This address only works on this computer. Open Argus at its network \
                         address to get one that works elsewhere.",
                        ALERT,
                    );
                }
                done = pill(ui, "Done", "done", Kind::Primary, true).clicked();
            });
        if done {
            self.state.borrow_mut().new_key = None;
        }
    }

    fn one_ui(
        &mut self,
        ui: &mut egui::Ui,
        a: &Assistant,
        token: &Option<String>,
        ctx: &egui::Context,
        now_ms: f64,
    ) {
        let path = format!("/api/assistants/{}", a.id);
        line(ui);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                words(ui, &a.name, theme::semibold(15.0), TEXT);
                let used = match a.last_used_ms {
                    Some(t) => format!("last here {}", ago(now_ms, t as f64)),
                    None => "not connected yet".into(),
                };
                words(ui, &used, theme::regular(12.0), TEXT_3);
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let sure = self.removing.as_ref() == Some(&a.id);
                let label = if sure { "Really remove" } else { "Remove" };
                let key = format!("remove-{}", a.name);
                if pill(ui, label, &key, Kind::Danger, true).clicked() {
                    if sure {
                        self.removing = None;
                        self.send("DELETE", path.clone(), None, token, ctx);
                    } else {
                        self.removing = Some(a.id.clone());
                    }
                }
            });
        });
        for perm in PERMISSIONS {
            // Changing something needs seeing it.
            let ready = perm.needs.is_none_or(|n| a.may(n));
            let on = a.may(perm.key);
            ui.horizontal(|ui| {
                if perm.needs.is_some() {
                    ui.add_space(16.0);
                }
                let colour = if ready { TEXT } else { TEXT_3 };
                words(ui, perm.label, theme::regular(13.5), colour);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(ready, |ui| {
                        let id = format!("{}-{}", perm.key, a.name);
                        let r = draw_switch(ui, on, &id);
                        remember(&id, r.rect);
                        if r.clicked() {
                            let mut can = a.can.clone();
                            can.insert(perm.key.into(), !on);
                            let body = json!({ "can": can });
                            self.send("PUT", path.clone(), Some(body), token, ctx);
                        }
                    });
                });
            });
        }
        ui.add_space(2.0);
        if a.log.is_empty() {
            note(ui, "What it changes or looks at shows here.", TEXT_3);
            return;
        }
        let all = self.all_log.contains(&a.id);
        for l in a.log.iter().take(if all { usize::MAX } else { FEW }) {
            ui.horizontal_top(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    let when = ago(now_ms, l.at_ms as f64);
                    words(ui, &when, theme::regular(12.0), TEXT_3);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        note(ui, &l.text, TEXT_2);
                    });
                });
            });
        }
        if a.log.len() > FEW && !all {
            let key = format!("more-{}", a.name);
            if pill(ui, "Show more", &key, Kind::Plain, true).clicked() {
                self.all_log.push(a.id.clone());
            }
        }
    }

    fn add_ui(
        &mut self,
        ui: &mut egui::Ui,
        info: &AssistantsInfo,
        busy: bool,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        line(ui);
        if info.assistants.is_empty() {
            note(ui, "None yet. Name the agent to get its key.", TEXT_2);
        }
        let mut add = false;
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.name_input)
                    .hint_text("Its name, e.g. Bob")
                    .char_limit(40)
                    .font(theme::regular(13.5))
                    .margin(vec2(14.0, 8.0))
                    .desired_width(ui.available_width() - 130.0),
            );
            remember("name", edit.rect);
            let ready = !self.name_input.trim().is_empty() && !busy;
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            add = pill(ui, "Add assistant", "add", Kind::Primary, ready).clicked() || enter;
            add &= ready;
        });
        if add {
            self.removing = None;
            let body = json!({ "name": self.name_input.trim() });
            self.send("POST", "/api/assistants".into(), Some(body), token, ctx);
            self.name_input.clear();
        }
    }
}

fn words(ui: &mut egui::Ui, text: &str, font: egui::FontId, colour: Color32) {
    ui.label(egui::RichText::new(text).font(font).color(colour));
}

fn note(ui: &mut egui::Ui, text: &str, colour: Color32) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .font(theme::regular(12.5))
                .color(colour),
        )
        .wrap(),
    );
}

fn line(ui: &mut egui::Ui) {
    ui.add_space(6.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(r.x_range(), r.center().y, Stroke::new(1.0, LINE));
    ui.add_space(2.0);
}
