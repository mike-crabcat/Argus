//! The Zigbee panel (main token only): open the network for pairing with a
//! countdown, watch new devices join and get interviewed, and rename or
//! remove paired devices. It follows `/api/zigbee?after=` (a long poll)
//! while open, so changes show up as Zigbee2MQTT reports them.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{self, Align2, CornerRadius, Rect, Sense, Stroke, StrokeKind, pos2, vec2};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{UNAUTHORIZED, get_text, now_us, request, sleep_ms};
use crate::ago;
use crate::zigbee::{
    Device, Health, Join, PAIR_SECONDS, Status, clock, name_problem, pairing_left,
};

pub const WIDTH: f32 = 480.0;

/// New devices stay in "New devices" this long after their last change.
const RECENT_MS: i64 = 30 * 60_000;
/// A refused request is shown this long.
const FAILURE_MS: i64 = 2 * 60_000;

thread_local! {
    /// Buttons drawn this frame, (label, [x, y, w, h]), for scripts.
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

pub fn buttons() -> Vec<(String, [f32; 4])> {
    BUTTONS.with(|b| b.borrow().clone())
}

fn pill(ui: &mut egui::Ui, label: &str, key: &str, kind: Kind, enabled: bool) -> egui::Response {
    let resp = draw_pill(ui, label, kind, enabled);
    let r = resp.rect;
    BUTTONS.with(|b| {
        b.borrow_mut()
            .push((key.to_owned(), [r.min.x, r.min.y, r.width(), r.height()]))
    });
    resp
}

/// Wall-clock ms.
fn wall_ms() -> f64 {
    now_us() as f64 / 1000.0
}

#[derive(Default)]
struct Shared {
    /// The server has Zigbee set up (known after [`Zigbee::probe`]).
    available: bool,
    status: Option<Status>,
    /// The server's clock minus ours, ms.
    offset_ms: f64,
    error: Option<String>,
    /// A request on its way, e.g. "Opening the network".
    busy: Option<String>,
    open: bool,
    /// Bumped on each open, so an old poll loop stops.
    generation: u64,
}

#[derive(Default)]
pub struct Zigbee {
    shared: Rc<RefCell<Shared>>,
    /// The device being renamed and the name typed so far.
    renaming: Option<(String, String)>,
    focus_rename: bool,
    /// The rename was started from "New devices", so it's edited there.
    rename_in_joins: bool,
    /// The device whose Remove is waiting for confirmation.
    removing: Option<String>,
}

fn describe(e: String) -> String {
    if e == UNAUTHORIZED {
        "The server refused this token.".into()
    } else {
        e
    }
}

impl Zigbee {
    pub fn is_open(&self) -> bool {
        self.shared.borrow().open
    }

    pub fn close(&mut self) {
        let mut s = self.shared.borrow_mut();
        s.open = false;
        s.generation += 1;
        drop(s);
        self.renaming = None;
        self.removing = None;
    }

    pub fn available(&self) -> bool {
        self.shared.borrow().available
    }

    pub fn forget(&mut self) {
        self.close();
        let generation = self.shared.borrow().generation;
        *self.shared.borrow_mut() = Shared {
            generation,
            ..Shared::default()
        };
    }

    /// Whether this server has Zigbee; call after signing in.
    pub fn probe(&mut self, token: Option<String>, ctx: &egui::Context) {
        self.forget();
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok(body) = get_text("/api/zigbee", token.as_deref()).await
                && let Ok(st) = serde_json::from_str::<Status>(&body)
            {
                let mut s = sh.borrow_mut();
                s.available = true;
                s.offset_ms = st.now_ms as f64 - wall_ms();
                s.status = Some(st);
                ctx.request_repaint();
            }
        });
    }

    pub fn stats(&self) -> Value {
        let s = self.shared.borrow();
        let st = s.status.as_ref();
        json!({
            "available": s.available,
            "open": s.open,
            "online": st.map(|t| t.bridge.online),
            "pairing_left": st.and_then(|t| pairing_left(&t.bridge, wall_ms(), s.offset_ms)),
            "devices": st.map(|t| t.devices.iter().map(|d| json!({
                "ieee": d.ieee, "name": d.name, "available": d.available,
            })).collect::<Vec<_>>()),
            "joins": st.map(|t| t.joins.iter().map(|j| json!({
                "ieee": j.ieee, "name": j.name, "status": j.status,
            })).collect::<Vec<_>>()),
            "error": s.error,
            "renaming": self.renaming.as_ref().map(|r| &r.0),
            "removing": self.removing,
            "buttons": buttons(),
        })
    }

    /// Opens the panel and follows the server while it stays open.
    pub fn show(&mut self, token: Option<String>, ctx: &egui::Context) {
        let generation = {
            let mut s = self.shared.borrow_mut();
            if s.open {
                return;
            }
            s.open = true;
            s.error = None;
            s.generation += 1;
            s.generation
        };
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            // The first request answers at once; later ones wait for news.
            let mut after: Option<u64> = None;
            loop {
                {
                    let s = sh.borrow();
                    if !s.open || s.generation != generation {
                        return;
                    }
                }
                let path = match after {
                    Some(v) => format!("/api/zigbee?after={v}"),
                    None => "/api/zigbee".into(),
                };
                let r = get_text(&path, token.as_deref())
                    .await
                    .and_then(|b| serde_json::from_str::<Status>(&b).map_err(|e| e.to_string()));
                let ok = r.is_ok();
                {
                    let mut s = sh.borrow_mut();
                    if s.generation != generation {
                        return;
                    }
                    match r {
                        Ok(st) => {
                            s.available = true;
                            s.offset_ms = st.now_ms as f64 - wall_ms();
                            after = Some(st.version);
                            s.status = Some(st);
                            if s.error.as_deref().is_some_and(|e| e.starts_with("Lost")) {
                                s.error = None;
                            }
                        }
                        Err(e) => {
                            s.error = Some(if e == UNAUTHORIZED {
                                describe(e)
                            } else {
                                format!("Lost the connection to Argus ({e}); retrying.")
                            });
                        }
                    }
                }
                ctx.request_repaint();
                if !ok {
                    sleep_ms(3000).await;
                }
            }
        });
    }

    /// Sends a change; the poll loop picks up what it leads to.
    fn call(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
        busy: &str,
        token: Option<String>,
        ctx: &egui::Context,
    ) {
        {
            let mut s = self.shared.borrow_mut();
            s.busy = Some(busy.to_owned());
            s.error = None;
        }
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let body = body.map(|b| b.to_string());
            let r = request(method, &path, body.as_deref(), token.as_deref()).await;
            let mut s = sh.borrow_mut();
            s.busy = None;
            if let Err(e) = r {
                s.error = Some(describe(e));
            }
            ctx.request_repaint();
        });
    }

    fn permit_join(&self, seconds: u32, token: Option<String>, ctx: &egui::Context) {
        let busy = if seconds > 0 {
            "Opening the network"
        } else {
            "Closing the network"
        };
        self.call(
            "POST",
            "/api/zigbee/permit_join".into(),
            Some(json!({ "seconds": seconds })),
            busy,
            token,
            ctx,
        );
    }

    fn rename(&self, ieee: &str, name: &str, token: Option<String>, ctx: &egui::Context) {
        self.call(
            "PUT",
            format!("/api/zigbee/devices/{ieee}"),
            Some(json!({ "name": name.trim() })),
            "Renaming",
            token,
            ctx,
        );
    }

    fn remove(&self, ieee: &str, force: bool, token: Option<String>, ctx: &egui::Context) {
        let q = if force { "?force=1" } else { "" };
        self.call(
            "DELETE",
            format!("/api/zigbee/devices/{ieee}{q}"),
            None,
            "Removing",
            token,
            ctx,
        );
    }

    /// The panel, on the right below the top bar.
    pub fn ui(&mut self, ui: &mut egui::Ui, panel: Rect, token: Option<String>) {
        BUTTONS.with(|b| b.borrow_mut().clear());
        if !self.is_open() {
            return;
        }
        let p = ui.painter().clone();
        p.rect_filled(panel, CornerRadius::ZERO, BG);
        p.vline(panel.left() + 0.5, panel.y_range(), Stroke::new(1.0, LINE));
        let _ = ui.interact(panel, ui.scope_id().with("zigbee-bg"), Sense::click());
        let inner = panel.shrink2(vec2(16.0, 12.0));
        let now = wall_ms();
        let (status, offset, error, busy) = {
            let s = self.shared.borrow();
            (
                s.status.clone(),
                s.offset_ms,
                s.error.clone(),
                s.busy.clone(),
            )
        };
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Zigbee")
                                .font(theme::semibold(17.0))
                                .color(TEXT),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill(ui, "Close", "close", Kind::Plain, true).clicked() {
                                self.close();
                            }
                        });
                    });
                    let Some(st) = status else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new("Loading").color(TEXT_2));
                        });
                        if let Some(e) = &error {
                            note(ui, e, ALERT);
                        }
                        return;
                    };
                    bridge_line(ui, &st);
                    if let Some(b) = &busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new(b)
                                    .font(theme::regular(12.5))
                                    .color(TEXT_2),
                            );
                        });
                    }
                    if let Some(e) = &error {
                        note(ui, e, ALERT);
                    }
                    let server_now = (now + offset) as i64;
                    if let Some(f) = &st.last_failure
                        && server_now - f.at_ms < FAILURE_MS
                    {
                        note(
                            ui,
                            &format!("Zigbee2MQTT refused {}: {}", f.request, f.error),
                            ALERT,
                        );
                    }
                    ui.add_space(4.0);
                    self.pairing_card(ui, &st, now, offset, busy.is_some(), &token);
                    let recent: Vec<&Join> = st
                        .joins
                        .iter()
                        .filter(|j| server_now - j.updated_ms < RECENT_MS)
                        .collect();
                    if !recent.is_empty() {
                        section(ui, "New devices");
                        for j in recent {
                            separator(ui);
                            self.join_row(ui, j, &st, server_now, &token);
                        }
                        separator(ui);
                    }
                    let mut devices = st.devices.clone();
                    devices.sort_by_key(|d| d.name.to_lowercase());
                    section(
                        ui,
                        &format!(
                            "Paired devices{}",
                            if devices.is_empty() {
                                String::new()
                            } else {
                                format!(" · {}", devices.len())
                            }
                        ),
                    );
                    if devices.is_empty() {
                        note(
                            ui,
                            "Nothing paired yet. Start pairing, then put a device in pairing mode.",
                            TEXT_3,
                        );
                    }
                    for d in &devices {
                        separator(ui);
                        self.device_row(ui, d, &st, server_now, &token);
                    }
                    if !devices.is_empty() {
                        separator(ui);
                    }
                });
        });
        // Escape backs out of an edit, then closes the panel.
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.renaming.is_some() || self.removing.is_some() {
                self.renaming = None;
                self.removing = None;
            } else {
                self.close();
            }
        }
    }

    fn pairing_card(
        &mut self,
        ui: &mut egui::Ui,
        st: &Status,
        now: f64,
        offset: f64,
        busy: bool,
        token: &Option<String>,
    ) {
        let left = pairing_left(&st.bridge, now, offset);
        let online = st.bridge.online;
        let frame = egui::Frame::NONE
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, if left.is_some() { ACCENT } else { LINE }))
            .corner_radius(CornerRadius::same(theme::TILE_RADIUS))
            .inner_margin(16.0);
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            match left {
                None => {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new("Add a device")
                                    .font(theme::semibold(14.0))
                                    .color(TEXT),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "Opens the network for {} minutes.",
                                    (PAIR_SECONDS as f32 / 60.0).round()
                                ))
                                .font(theme::regular(12.5))
                                .color(TEXT_2),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill(ui, "Start pairing", "pair", Kind::Primary, online && !busy)
                                .clicked()
                            {
                                self.permit_join(PAIR_SECONDS, token.clone(), ui.ctx());
                            }
                        });
                    });
                    if !online {
                        note(
                            ui,
                            "Zigbee2MQTT isn't running, so pairing can't start.",
                            TEXT_3,
                        );
                    }
                }
                Some(secs) => {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new("Pairing open")
                                    .font(theme::semibold(14.0))
                                    .color(TEXT),
                            );
                            let t = if secs > 0 {
                                format!("{} left", clock(secs))
                            } else {
                                "open".into()
                            };
                            ui.label(egui::RichText::new(t).font(theme::mono(22.0)).color(ACCENT));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill(ui, "Stop", "stop", Kind::Plain, !busy).clicked() {
                                self.permit_join(0, token.clone(), ui.ctx());
                            }
                        });
                    });
                    // Time left, as a hairline.
                    let (r, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 2.0), Sense::hover());
                    ui.painter().rect_filled(r, CornerRadius::same(1), LINE);
                    if secs > 0 {
                        let f = (secs as f32 / PAIR_SECONDS as f32).clamp(0.0, 1.0);
                        let mut done = r;
                        done.set_width(r.width() * f);
                        ui.painter()
                            .rect_filled(done, CornerRadius::same(1), ACCENT);
                    }
                    ui.label(
                        egui::RichText::new(
                            "Put the device in pairing mode now (often: hold its button until \
                             the light blinks). It shows up below as it joins.",
                        )
                        .font(theme::regular(12.5))
                        .color(TEXT_2),
                    );
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(250));
                }
            }
        });
    }

    fn join_row(
        &mut self,
        ui: &mut egui::Ui,
        j: &Join,
        st: &Status,
        server_now: i64,
        token: &Option<String>,
    ) {
        // Once paired, the device list has its current name.
        let device = st.devices.iter().find(|d| d.ieee == j.ieee);
        let name = device.map_or(j.name.as_str(), |d| d.name.as_str());
        if let Some(d) = device
            && self.rename_in_joins
            && self.renaming.as_ref().is_some_and(|r| r.0 == d.ieee)
        {
            self.rename_row(ui, d, st, token);
            return;
        }
        ui.horizontal(|ui| {
            let (color, spin) = match j.status.as_str() {
                "paired" => (ACCENT, false),
                "failed" => (ALERT, false),
                "left" => (TEXT_3, false),
                _ => (TEXT_2, true),
            };
            let reserve = if device.is_some_and(|d| d.name == d.ieee) && j.status == "paired" {
                104.0
            } else {
                0.0
            };
            let text_w = (ui.available_width() - reserve).max(120.0);
            ui.vertical(|ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    egui::RichText::new(name)
                        .font(theme::regular(14.0))
                        .color(TEXT),
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(j.what())
                            .font(theme::regular(12.0))
                            .color(TEXT_3),
                    )
                    .truncate(),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if spin {
                        ui.add(egui::Spinner::new().size(11.0).color(TEXT_2));
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "{} · joined {}",
                            j.stage(),
                            ago(server_now as f64, j.joined_ms as f64)
                        ))
                        .font(theme::regular(12.0))
                        .color(color),
                    );
                });
            });
            if let Some(d) = device
                && j.status == "paired"
                && d.name == d.ieee
            {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if pill(
                        ui,
                        "Name it",
                        &format!("name:{}", d.ieee),
                        Kind::Primary,
                        true,
                    )
                    .clicked()
                    {
                        self.start_rename(d, true);
                    }
                });
            }
        });
    }

    fn start_rename(&mut self, d: &Device, in_joins: bool) {
        self.rename_in_joins = in_joins;
        let name = if d.name == d.ieee {
            String::new()
        } else {
            d.name.clone()
        };
        self.renaming = Some((d.ieee.clone(), name));
        self.removing = None;
        self.focus_rename = true;
    }

    fn device_row(
        &mut self,
        ui: &mut egui::Ui,
        d: &Device,
        st: &Status,
        server_now: i64,
        token: &Option<String>,
    ) {
        if !self.rename_in_joins && self.renaming.as_ref().is_some_and(|r| r.0 == d.ieee) {
            self.rename_row(ui, d, st, token);
            return;
        }
        if self.removing.as_deref() == Some(d.ieee.as_str()) {
            self.remove_row(ui, d, st, server_now, token);
            return;
        }
        ui.horizontal(|ui| {
            let (dot, said) = match d.health() {
                Health::Online => (ACCENT, "online"),
                Health::Offline => (ALERT, "offline"),
                Health::Interviewing => (TEXT_2, "interviewing"),
                Health::Unknown => (TEXT_3, "no report yet"),
            };
            let (r, _) = ui.allocate_exact_size(vec2(8.0, 18.0), Sense::hover());
            ui.painter()
                .circle_filled(pos2(r.center().x, r.top() + 10.0), 3.5, dot);
            let text_w = (ui.available_width() - 184.0).max(120.0);
            ui.vertical(|ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    egui::RichText::new(&d.name)
                        .font(theme::regular(14.0))
                        .color(TEXT),
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(d.what())
                            .font(theme::regular(12.0))
                            .color(TEXT_3),
                    )
                    .truncate(),
                );
                let mut bits = vec![said.to_owned()];
                bits.extend(d.readings());
                if let Some(t) = d.state_ms {
                    bits.push(format!("seen {}", ago(server_now as f64, t as f64)));
                }
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(bits.join(" · "))
                            .font(theme::mono(11.0))
                            .color(TEXT_2),
                    )
                    .truncate(),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if pill(
                    ui,
                    "Remove",
                    &format!("remove:{}", d.ieee),
                    Kind::Danger,
                    true,
                )
                .clicked()
                {
                    self.removing = Some(d.ieee.clone());
                    self.renaming = None;
                }
                if pill(
                    ui,
                    "Rename",
                    &format!("rename:{}", d.ieee),
                    Kind::Plain,
                    true,
                )
                .clicked()
                {
                    self.start_rename(d, false);
                }
            });
        });
    }

    fn rename_row(&mut self, ui: &mut egui::Ui, d: &Device, st: &Status, token: &Option<String>) {
        let Some((ieee, text)) = self.renaming.as_mut() else {
            return;
        };
        let ieee = ieee.clone();
        ui.label(
            egui::RichText::new(format!("Rename {}", d.what()))
                .font(theme::regular(12.0))
                .color(TEXT_3),
        );
        let mut save = false;
        let mut cancel = false;
        let problem = name_problem(text, &ieee, &st.devices);
        ui.horizontal(|ui| {
            let buttons_w = 160.0;
            let edit = ui.add(
                egui::TextEdit::singleline(text)
                    .hint_text("e.g. Front door")
                    .char_limit(64)
                    .font(theme::regular(13.5))
                    .margin(vec2(14.0, 8.0))
                    .desired_width((ui.available_width() - buttons_w).max(120.0)),
            );
            if std::mem::take(&mut self.focus_rename) {
                edit.request_focus();
            }
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let unchanged = text.trim() == d.name;
            let ready = problem.is_none() && !unchanged;
            if pill(ui, "Save", "save", Kind::Primary, ready).clicked() || (ready && enter) {
                save = true;
            }
            if pill(ui, "Cancel", "cancel", Kind::Plain, true).clicked() {
                cancel = true;
            }
        });
        if let Some(p) = problem
            && !text.trim().is_empty()
        {
            note(ui, p, ALERT);
        }
        if save {
            let name = text.clone();
            self.rename(&ieee, &name, token.clone(), ui.ctx());
            self.renaming = None;
        } else if cancel {
            self.renaming = None;
        }
    }

    fn remove_row(
        &mut self,
        ui: &mut egui::Ui,
        d: &Device,
        st: &Status,
        server_now: i64,
        token: &Option<String>,
    ) {
        // Zigbee2MQTT refused a plain remove just now: the device didn't
        // answer, so offer to drop it from the network's list anyway.
        let refused = st
            .last_failure
            .as_ref()
            .is_some_and(|f| f.request == "device/remove" && server_now - f.at_ms < FAILURE_MS);
        ui.label(
            egui::RichText::new(format!("Remove {}?", d.name))
                .font(theme::regular(14.0))
                .color(TEXT),
        );
        let msg = if refused {
            "It didn't answer. Force remove drops it from Argus's network anyway; \
             reset the device before pairing it again."
        } else if d.on_battery() {
            "It leaves the network and must be paired again to come back. Battery \
             devices sleep: press its button first so it hears the request."
        } else {
            "It leaves the network and must be paired again to come back."
        };
        note(ui, msg, TEXT_2);
        ui.horizontal(|ui| {
            if refused {
                if pill(ui, "Force remove", "force", Kind::Danger, true).clicked() {
                    self.remove(&d.ieee, true, token.clone(), ui.ctx());
                    self.removing = None;
                }
            } else if pill(ui, "Remove", "confirm", Kind::Danger, true).clicked() {
                self.remove(&d.ieee, false, token.clone(), ui.ctx());
                // Stay here so a refusal can offer Force remove.
            }
            if pill(ui, "Cancel", "cancel", Kind::Plain, true).clicked() {
                self.removing = None;
            }
        });
    }
}

fn bridge_line(ui: &mut egui::Ui, st: &Status) {
    let b = &st.bridge;
    let mut bits = Vec::new();
    if b.online {
        bits.push(match &b.version {
            Some(v) => format!("Zigbee2MQTT {v}"),
            None => "Zigbee2MQTT".to_owned(),
        });
        if let Some(c) = b.channel {
            bits.push(format!("channel {c}"));
        }
    } else {
        bits.push("Zigbee2MQTT offline".to_owned());
    }
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(8.0, 14.0), Sense::hover());
        ui.painter()
            .circle_filled(r.center(), 3.5, if b.online { ACCENT } else { ALERT });
        ui.label(
            egui::RichText::new(bits.join(" · "))
                .font(theme::mono(11.0))
                .color(TEXT_2),
        );
    });
}

fn note(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .font(theme::regular(12.5))
                .color(color),
        )
        .wrap(),
    );
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(
        egui::RichText::new(title)
            .font(theme::semibold(14.0))
            .color(TEXT),
    );
}

fn separator(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(r.x_range(), r.center().y, Stroke::new(1.0, LINE));
}

/// The top bar's Zigbee pill. Returns whether it was clicked.
pub fn bar_pill(ui: &egui::Ui, rect: Rect, id: egui::Id, active: bool, pairing: bool) -> bool {
    let resp = ui.interact(rect, id, Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::PILL_RADIUS),
        Stroke::new(
            1.0,
            if resp.hovered() || active || pairing {
                ACCENT
            } else {
                LINE
            },
        ),
        StrokeKind::Inside,
    );
    let mut x = rect.center().x;
    if pairing {
        // A dot while the network is open, even with the panel closed.
        p.circle_filled(pos2(rect.left() + 13.0, rect.center().y), 3.0, ACCENT);
        x += 5.0;
    }
    p.text(
        pos2(x, rect.center().y),
        Align2::CENTER_CENTER,
        "Zigbee",
        theme::regular(12.5),
        if resp.hovered() || active {
            TEXT
        } else {
            TEXT_2
        },
    );
    resp.clicked()
}

impl Zigbee {
    /// The network is open for pairing (by the last status seen).
    pub fn pairing(&self) -> bool {
        let s = self.shared.borrow();
        s.status
            .as_ref()
            .and_then(|st| pairing_left(&st.bridge, wall_ms(), s.offset_ms))
            .is_some()
    }
}
