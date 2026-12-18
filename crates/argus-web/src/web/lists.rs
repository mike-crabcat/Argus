//! The Lists panel, opened from Today: the shopping list (and any other
//! lists), and reminders. Anyone can add, tick off and remove; it's the
//! same on the fridge and every phone, and changes show everywhere within
//! a moment (the panel long-polls `/api/lists`).

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, vec2};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill};
use super::plans::{at, day_label, midnight};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{UNAUTHORIZED, get_text, request, sleep_ms};
use crate::calendar::{clock12, parse_clock};
use crate::home::{HomeInfo, Person, colour_rgb};
use crate::lists::{ListsInfo, REPEATS, Reminder, RemindersInfo, repeat_label};

pub const WIDTH: f32 = 500.0;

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

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// A person's colour, or a quiet grey for the family.
pub fn person_colour(person: Option<&str>, people: &[Person]) -> Color32 {
    let c = person
        .and_then(|id| people.iter().find(|p| p.id == id))
        .map_or("slate", |p| p.colour.as_str());
    rgb(colour_rgb(c))
}

/// "Today, 7 pm", "Mon 21 Dec, 9:30 am".
pub fn due_label(due_ms: i64, now: f64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(due_ms as f64));
    let time = clock12(d.get_hours(), d.get_minutes());
    format!(
        "{}, {time}",
        day_label(midnight(due_ms as f64, 0), midnight(now, 0))
    )
}

/// A round tick box; returns whether it was tapped.
pub fn tick_box(ui: &mut egui::Ui, p: &egui::Painter, rect: Rect, on: bool, key: &str) -> bool {
    let resp = ui.interact(rect, ui.scope_id().with(("tick", key)), Sense::click());
    let c = rect.center();
    let r = rect.height().min(rect.width()) * 0.34;
    if on {
        p.circle_filled(c, r, ACCENT);
        p.line_segment(
            [c + vec2(-r * 0.45, 0.0), c + vec2(-r * 0.1, r * 0.38)],
            Stroke::new(2.0, BG),
        );
        p.line_segment(
            [c + vec2(-r * 0.1, r * 0.38), c + vec2(r * 0.5, -r * 0.35)],
            Stroke::new(2.0, BG),
        );
    } else {
        p.circle_stroke(
            c,
            r,
            Stroke::new(1.6, if resp.hovered() { ACCENT } else { TEXT_3 }),
        );
    }
    resp.clicked()
}

#[derive(Default)]
struct Shared {
    lists: Option<ListsInfo>,
    reminders: Option<RemindersInfo>,
    home: Option<HomeInfo>,
    error: Option<String>,
    busy: bool,
    /// Bumped after every change, so Today catches up.
    changes: u64,
    generation: u64,
}

/// Which page of the panel shows.
#[derive(Clone, PartialEq)]
enum Page {
    List(String),
    Reminders,
}

struct Draft {
    text: String,
    day: f64,
    time: String,
    repeat: &'static str,
    person: Option<String>,
}

#[derive(Default)]
pub struct ListsPanel {
    shared: Rc<RefCell<Shared>>,
    open: bool,
    page: Option<Page>,
    adding: String,
    new_list: Option<String>,
    draft: Option<Draft>,
}

impl ListsPanel {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
        self.draft = None;
        self.new_list = None;
        self.shared.borrow_mut().generation += 1;
    }

    pub fn changes(&self) -> u64 {
        self.shared.borrow().changes
    }

    pub fn stats(&self) -> Value {
        let s = self.shared.borrow();
        json!({
            "open": self.open,
            "page": match &self.page {
                Some(Page::Reminders) => "reminders".to_string(),
                Some(Page::List(id)) => id.clone(),
                None => String::new(),
            },
            "lists": s.lists.as_ref().map_or(0, |l| l.lists.len()),
            "reminders": s.reminders.as_ref().map_or(0, |r| r.reminders.len()),
            "error": s.error,
        })
    }

    /// Opens on the first list, or on reminders.
    pub fn show(&mut self, token: Option<String>, ctx: &egui::Context, reminders: bool) {
        self.open = true;
        self.draft = None;
        self.page = reminders.then_some(Page::Reminders);
        let generation = {
            let mut s = self.shared.borrow_mut();
            s.generation += 1;
            s.error = None;
            s.generation
        };
        // Lists: long poll, so a phone's additions show at once.
        {
            let (sh, ctx, token) = (self.shared.clone(), ctx.clone(), token.clone());
            wasm_bindgen_futures::spawn_local(async move {
                let mut version: Option<u64> = None;
                while sh.borrow().generation == generation {
                    let path = match version {
                        Some(v) => format!("/api/lists?after={v}"),
                        None => "/api/lists".into(),
                    };
                    match get_text(&path, token.as_deref()).await {
                        Ok(b) => {
                            if let Ok(l) = serde_json::from_str::<ListsInfo>(&b) {
                                version = Some(l.version);
                                sh.borrow_mut().lists = Some(l);
                                ctx.request_repaint();
                            }
                        }
                        Err(e) if e == UNAUTHORIZED => return,
                        Err(_) => sleep_ms(3_000).await,
                    }
                }
            });
        }
        // Reminders and the household: every 20 s while open.
        {
            let (sh, ctx) = (self.shared.clone(), ctx.clone());
            wasm_bindgen_futures::spawn_local(async move {
                while sh.borrow().generation == generation {
                    load_reminders(&sh, token.as_deref()).await;
                    if let Ok(b) = get_text("/api/home", token.as_deref()).await {
                        sh.borrow_mut().home = serde_json::from_str(&b).ok();
                    }
                    ctx.request_repaint();
                    for _ in 0..20 {
                        if sh.borrow().generation != generation {
                            return;
                        }
                        sleep_ms(1_000).await;
                    }
                }
            });
        }
    }

    /// Sends a change; reminders reload after it (lists come by the poll).
    fn send(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
        token: Option<String>,
        ctx: &egui::Context,
    ) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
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
                match r {
                    Ok(_) => s.changes += 1,
                    Err(e) => s.error = Some(e),
                }
            }
            if path.starts_with("/api/reminders") {
                load_reminders(&sh, token.as_deref()).await;
            }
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
        let _ = ui.interact(panel, ui.scope_id().with("lists-bg"), Sense::click());
        let inner = panel.shrink2(vec2(18.0, 14.0));
        let (lists, reminders, people, error, busy) = {
            let s = self.shared.borrow();
            (
                s.lists.clone(),
                s.reminders.clone(),
                s.home
                    .as_ref()
                    .map(|h| h.people.clone())
                    .unwrap_or_default(),
                s.error.clone(),
                s.busy,
            )
        };
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Lists")
                        .font(theme::semibold(19.0))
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
            if !self.open {
                return;
            }
            let Some(lists) = lists else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("Loading").color(TEXT_2));
                });
                return;
            };
            if self.page.is_none()
                || matches!(&self.page, Some(Page::List(id)) if !lists.lists.iter().any(|l| l.id == *id))
            {
                self.page = lists.lists.first().map(|l| Page::List(l.id.clone()));
            }
            // The tabs: each list, then reminders.
            ui.horizontal_wrapped(|ui| {
                for l in &lists.lists {
                    let on = self.page == Some(Page::List(l.id.clone()));
                    let n = l.open().count();
                    let label = if n > 0 {
                        format!("{} · {n}", l.name)
                    } else {
                        l.name.clone()
                    };
                    if pill(
                        ui,
                        &label,
                        &format!("list-{}", l.name),
                        if on { Kind::Primary } else { Kind::Plain },
                        true,
                    )
                    .clicked()
                    {
                        self.page = Some(Page::List(l.id.clone()));
                        self.draft = None;
                    }
                }
                let due = reminders.as_ref().map_or(0, |r| r.reminders.len());
                let on = self.page == Some(Page::Reminders);
                let label = if due > 0 {
                    format!("Reminders · {due}")
                } else {
                    "Reminders".into()
                };
                if pill(
                    ui,
                    &label,
                    "reminders",
                    if on { Kind::Primary } else { Kind::Plain },
                    true,
                )
                .clicked()
                {
                    self.page = Some(Page::Reminders);
                }
                if self.new_list.is_none()
                    && pill(ui, "+ List", "new-list", Kind::Plain, true).clicked()
                {
                    self.new_list = Some(String::new());
                }
            });
            if let Some(name) = &mut self.new_list {
                let mut done = false;
                let mut cancel = false;
                ui.horizontal(|ui| {
                    let e = ui.add(
                        egui::TextEdit::singleline(name)
                            .hint_text("New list, e.g. Hardware")
                            .desired_width(220.0),
                    );
                    remember("new-list-name", e.rect);
                    let enter = e.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let ok = !name.trim().is_empty();
                    if (pill(ui, "Make", "make-list", Kind::Primary, ok).clicked() || enter) && ok {
                        done = true;
                    }
                    if pill(ui, "Cancel", "cancel-list", Kind::Plain, true).clicked() {
                        cancel = true;
                    }
                });
                if done {
                    let name = std::mem::take(name);
                    self.new_list = None;
                    self.send(
                        "POST",
                        "/api/lists".into(),
                        Some(json!({ "name": name.trim() })),
                        token.clone(),
                        &ctx,
                    );
                } else if cancel {
                    self.new_list = None;
                }
            }
            if let Some(e) = &error {
                note(ui, e, ALERT);
            }
            match self.page.clone() {
                Some(Page::List(id)) => {
                    if let Some(l) = lists.lists.iter().find(|l| l.id == id) {
                        let many = lists.lists.len() > 1;
                        self.list_ui(ui, l, many, &people, &token, &ctx);
                    }
                }
                Some(Page::Reminders) => {
                    let r = reminders.unwrap_or_default();
                    self.reminders_ui(ui, &r, &people, &token, &ctx);
                }
                None => {}
            }
        });
    }

    fn list_ui(
        &mut self,
        ui: &mut egui::Ui,
        l: &crate::lists::List,
        many: bool,
        people: &[Person],
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        ui.horizontal(|ui| {
            let e = ui.add(
                egui::TextEdit::singleline(&mut self.adding)
                    .hint_text("Add things: milk, eggs…")
                    .font(theme::regular(16.0))
                    .desired_width(ui.available_width() - 80.0),
            );
            remember("item", e.rect);
            let enter = e.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ok = !self.adding.trim().is_empty();
            if (pill(ui, "Add", "add-item", Kind::Primary, ok).clicked() || enter) && ok {
                let text = std::mem::take(&mut self.adding);
                self.send(
                    "POST",
                    format!("/api/lists/{}/items", l.id),
                    Some(json!({ "text": text })),
                    token.clone(),
                    ctx,
                );
                if enter {
                    e.request_focus();
                }
            }
        });
        let path = |i: &str| format!("/api/lists/{}/items/{i}", l.id);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let open: Vec<_> = l.open().collect();
                if open.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("Nothing to get.")
                            .font(theme::regular(14.0))
                            .color(TEXT_3),
                    );
                }
                for i in open {
                    if let Some(a) = self.item_row(ui, i, people) {
                        let (m, b) = match a {
                            true => ("PUT", Some(json!({ "done": true }))),
                            false => ("DELETE", None),
                        };
                        self.send(m, path(&i.id), b, token.clone(), ctx);
                    }
                }
                let ticked = l.ticked();
                if !ticked.is_empty() {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("Ticked off ({})", ticked.len()))
                                .font(theme::semibold(14.0))
                                .color(TEXT_2),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill(ui, "Clear", "clear", Kind::Plain, true).clicked() {
                                self.send(
                                    "POST",
                                    format!("/api/lists/{}/clear", l.id),
                                    None,
                                    token.clone(),
                                    ctx,
                                );
                            }
                        });
                    });
                    for i in ticked {
                        if let Some(a) = self.item_row(ui, i, people) {
                            let (m, b) = match a {
                                true => ("PUT", Some(json!({ "done": false }))),
                                false => ("DELETE", None),
                            };
                            self.send(m, path(&i.id), b, token.clone(), ctx);
                        }
                    }
                }
                if many {
                    ui.add_space(14.0);
                    if pill(
                        ui,
                        &format!("Remove the {} list", l.name),
                        "remove-list",
                        Kind::Danger,
                        true,
                    )
                    .clicked()
                    {
                        self.send(
                            "DELETE",
                            format!("/api/lists/{}", l.id),
                            None,
                            token.clone(),
                            ctx,
                        );
                    }
                }
                ui.add_space(20.0);
            });
    }

    /// One thing on a list. Some(true): ticked (or unticked); Some(false):
    /// removed.
    fn item_row(
        &self,
        ui: &mut egui::Ui,
        i: &crate::lists::Item,
        people: &[Person],
    ) -> Option<bool> {
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(w, 44.0), Sense::hover());
        let p = ui.painter().clone();
        let mut out = None;
        let tick = Rect::from_min_size(rect.min, vec2(44.0, 44.0));
        remember(&format!("tick-{}", i.text), tick);
        if tick_box(ui, &p, tick, i.done, &i.text) {
            out = Some(true);
        }
        // The whole row ticks too, but the cross removes.
        let x = Rect::from_min_size(rect.right_top() - vec2(40.0, 0.0), vec2(40.0, 44.0));
        let row = Rect::from_min_max(tick.right_top(), x.left_bottom());
        if ui
            .interact(row, ui.scope_id().with(("row", &i.id)), Sense::click())
            .clicked()
        {
            out = Some(true);
        }
        let g = p.text(
            row.left_center() + vec2(4.0, 0.0),
            Align2::LEFT_CENTER,
            &i.text,
            theme::regular(16.0),
            if i.done { TEXT_3 } else { TEXT },
        );
        if i.done {
            p.hline(g.x_range(), g.center().y, Stroke::new(1.0, TEXT_3));
        } else if let Some(who) =
            i.by.as_deref()
                .and_then(|id| people.iter().find(|p| p.id == id))
        {
            p.text(
                pos(g.right() + 10.0, g.center().y),
                Align2::LEFT_CENTER,
                &who.name,
                theme::regular(12.5),
                person_colour(Some(&who.id), people),
            );
        }
        let xr = ui.interact(x, ui.scope_id().with(("x", &i.id)), Sense::click());
        remember(&format!("remove-{}", i.text), x);
        p.text(
            x.center(),
            Align2::CENTER_CENTER,
            "×",
            theme::regular(20.0),
            if xr.hovered() { ALERT } else { TEXT_3 },
        );
        if xr.clicked() {
            out = Some(false);
        }
        p.hline(
            rect.x_range(),
            rect.bottom(),
            Stroke::new(1.0, LINE.linear_multiply(0.6)),
        );
        out
    }

    fn reminders_ui(
        &mut self,
        ui: &mut egui::Ui,
        r: &RemindersInfo,
        people: &[Person],
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        let now = js_sys::Date::now();
        let today = midnight(now, 0);
        if self.draft.is_none() {
            if pill(ui, "New reminder", "new-reminder", Kind::Primary, true).clicked() {
                self.draft = Some(Draft {
                    text: String::new(),
                    day: today,
                    time: String::new(),
                    repeat: "never",
                    person: None,
                });
            }
        } else {
            self.draft_ui(ui, people, today, now, token, ctx);
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if r.reminders.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("No reminders.")
                            .font(theme::regular(14.0))
                            .color(TEXT_3),
                    );
                }
                for x in &r.reminders {
                    match self.reminder_row(ui, x, people, now) {
                        Some(true) => self.send(
                            "PUT",
                            format!("/api/reminders/{}", x.id),
                            Some(json!({ "done": true })),
                            token.clone(),
                            ctx,
                        ),
                        Some(false) => self.send(
                            "DELETE",
                            format!("/api/reminders/{}", x.id),
                            None,
                            token.clone(),
                            ctx,
                        ),
                        None => {}
                    }
                }
                if !r.done.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Done today")
                            .font(theme::semibold(14.0))
                            .color(TEXT_2),
                    );
                    for x in &r.done {
                        if self.reminder_row(ui, x, people, now) == Some(false) {
                            self.send(
                                "DELETE",
                                format!("/api/reminders/{}", x.id),
                                None,
                                token.clone(),
                                ctx,
                            );
                        }
                    }
                }
                ui.add_space(20.0);
            });
    }

    fn reminder_row(
        &self,
        ui: &mut egui::Ui,
        x: &Reminder,
        people: &[Person],
        now: f64,
    ) -> Option<bool> {
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(w, 54.0), Sense::hover());
        let p = ui.painter().clone();
        let done = x.done_ms.is_some();
        let due = !done && (x.due_ms as f64) <= now;
        if due {
            p.rect_filled(rect, CornerRadius::same(8), SURFACE);
        }
        let mut out = None;
        let tick = Rect::from_min_size(rect.min + vec2(0.0, 5.0), vec2(44.0, 44.0));
        remember(&format!("tick-{}", x.text), tick);
        if !done && tick_box(ui, &p, tick, false, &x.text) {
            out = Some(true);
        }
        let c = person_colour(x.person.as_deref(), people);
        let left = tick.right() + 4.0;
        let g = p.text(
            pos(left, rect.top() + 17.0),
            Align2::LEFT_CENTER,
            &x.text,
            theme::semibold(16.0),
            if done { TEXT_3 } else { TEXT },
        );
        if let Some(who) = x
            .person
            .as_deref()
            .and_then(|id| people.iter().find(|p| p.id == id))
        {
            p.text(
                pos(g.right() + 10.0, g.center().y),
                Align2::LEFT_CENTER,
                &who.name,
                theme::regular(13.0),
                c,
            );
        }
        let mut when = if due {
            format!("Due {}", due_label(x.due_ms, now).to_lowercase())
        } else {
            due_label(x.due_ms, now)
        };
        if let Some(rep) = repeat_label(&x.repeat) {
            when = format!("{when} · {}", rep.to_lowercase());
        }
        p.text(
            pos(left, rect.top() + 38.0),
            Align2::LEFT_CENTER,
            when,
            theme::regular(13.0),
            if due { ALERT } else { TEXT_2 },
        );
        let xr_rect = Rect::from_min_size(rect.right_top() - vec2(40.0, 0.0), vec2(40.0, 54.0));
        let xr = ui.interact(xr_rect, ui.scope_id().with(("rx", &x.id)), Sense::click());
        remember(&format!("remove-{}", x.text), xr_rect);
        p.text(
            xr_rect.center(),
            Align2::CENTER_CENTER,
            "×",
            theme::regular(20.0),
            if xr.hovered() { ALERT } else { TEXT_3 },
        );
        if xr.clicked() {
            out = Some(false);
        }
        out
    }

    fn draft_ui(
        &mut self,
        ui: &mut egui::Ui,
        people: &[Person],
        today: f64,
        now: f64,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        let Some(d) = &mut self.draft else { return };
        let (mut save, mut cancel) = (false, false);
        egui::Frame::NONE
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
                let t = ui.add(
                    egui::TextEdit::singleline(&mut d.text)
                        .hint_text("Remind about…")
                        .font(theme::regular(16.0))
                        .desired_width(f32::INFINITY),
                );
                remember("reminder-text", t.rect);
                ui.horizontal(|ui| {
                    if pill(ui, "‹", "rday-back", Kind::Plain, d.day > today + 3.6e6).clicked() {
                        d.day = midnight(d.day + 12.0 * 3.6e6, -1);
                    }
                    ui.label(
                        egui::RichText::new(day_label(d.day, today))
                            .font(theme::regular(15.0))
                            .color(TEXT),
                    );
                    if pill(ui, "›", "rday-next", Kind::Plain, true).clicked() {
                        d.day = midnight(d.day + 12.0 * 3.6e6, 1);
                    }
                    ui.label(egui::RichText::new("at").color(TEXT_2));
                    let e = ui.add(
                        egui::TextEdit::singleline(&mut d.time)
                            .hint_text("7 pm")
                            .font(theme::regular(15.0))
                            .desired_width(80.0),
                    );
                    remember("reminder-time", e.rect);
                });
                ui.horizontal_wrapped(|ui| {
                    for (k, label) in REPEATS {
                        let on = d.repeat == *k;
                        if pill(
                            ui,
                            label,
                            &format!("repeat-{k}"),
                            if on { Kind::Primary } else { Kind::Plain },
                            true,
                        )
                        .clicked()
                        {
                            d.repeat = k;
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("For").color(TEXT_2));
                    if pill(
                        ui,
                        "Everyone",
                        "for-everyone",
                        if d.person.is_none() {
                            Kind::Primary
                        } else {
                            Kind::Plain
                        },
                        true,
                    )
                    .clicked()
                    {
                        d.person = None;
                    }
                    for p in people {
                        let on = d.person.as_deref() == Some(&p.id);
                        if pill(
                            ui,
                            &p.name,
                            &format!("for-{}", p.name),
                            if on { Kind::Primary } else { Kind::Plain },
                            true,
                        )
                        .clicked()
                        {
                            d.person = Some(p.id.clone());
                        }
                    }
                });
                let when = parse_clock(&d.time).map(|(h, m)| at(d.day, h, m));
                if !d.time.trim().is_empty() && when.is_none() {
                    note(ui, "Times are like 7 pm or 19:00.", ALERT);
                } else if when.is_some_and(|w| w < now) {
                    note(ui, "That time has passed.", ALERT);
                }
                let ok = !d.text.trim().is_empty() && when.is_some_and(|w| w >= now);
                ui.horizontal(|ui| {
                    if pill(ui, "Save", "save-reminder", Kind::Primary, ok).clicked() && ok {
                        save = true;
                    }
                    if pill(ui, "Cancel", "cancel-reminder", Kind::Plain, true).clicked() {
                        cancel = true;
                    }
                });
            });
        if save {
            let d = self.draft.take().expect("a draft");
            if let Some((h, m)) = parse_clock(&d.time) {
                let body = json!({
                    "text": d.text.trim(),
                    "due_ms": at(d.day, h, m) as i64,
                    "repeat": d.repeat,
                    "person": d.person,
                });
                self.send(
                    "POST",
                    "/api/reminders".into(),
                    Some(body),
                    token.clone(),
                    ctx,
                );
            }
        } else if cancel {
            self.draft = None;
        }
    }
}

async fn load_reminders(sh: &Rc<RefCell<Shared>>, token: Option<&str>) {
    if let Ok(b) = get_text("/api/reminders", token).await
        && let Ok(r) = serde_json::from_str::<RemindersInfo>(&b)
    {
        sh.borrow_mut().reminders = Some(r);
    }
}

fn pos(x: f32, y: f32) -> egui::Pos2 {
    egui::pos2(x, y)
}

fn note(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .font(theme::regular(13.0))
                .color(color),
        )
        .wrap(),
    );
}
