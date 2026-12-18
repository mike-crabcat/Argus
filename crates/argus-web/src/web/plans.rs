//! The Calendar panel: the family's week from Google Calendar, opened from
//! the Today screen. Anyone can add an event (to a calendar Argus may
//! change) or remove one; it goes straight to Google, so it's on
//! everyone's phone too. Setting the calendars up is in
//! [`super::family`].
//!
//! Also the local-day helpers the Today card uses.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, vec2};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, TEXT, TEXT_2, TEXT_3};
use super::{get_text, request};
use crate::calendar::{
    CalInfo, CalStatus, Event, EventList, LENGTHS, clock12, day_key, parse_clock, span,
};
use crate::home::{HomeInfo, MONTHS, Person, WEEKDAYS, colour_rgb};

pub const WIDTH: f32 = 500.0;
const DAY_MS: f64 = 86_400_000.0;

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

fn date(ms: f64) -> js_sys::Date {
    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms))
}

/// Local midnight of the day `ms` falls in, moved `add` days.
pub fn midnight(ms: f64, add: i32) -> f64 {
    let d = date(ms);
    js_sys::Date::new_with_year_month_day(
        d.get_full_year(),
        d.get_month() as i32,
        d.get_date() as i32 + add,
    )
    .get_time()
}

/// A local time on the day of `mid`.
pub(super) fn at(mid: f64, h: u32, m: u32) -> f64 {
    let d = date(mid);
    js_sys::Date::new_with_year_month_day_hr_min(
        d.get_full_year(),
        d.get_month() as i32,
        d.get_date() as i32,
        h as i32,
        m as i32,
    )
    .get_time()
}

/// "2026-12-18" for the local day `ms` falls in.
pub fn key_of(ms: f64) -> String {
    let d = date(ms);
    day_key(d.get_full_year() as i32, d.get_month(), d.get_date())
}

fn hm(ms: f64) -> (u32, u32) {
    let d = date(ms);
    (d.get_hours(), d.get_minutes())
}

/// "Today", "Tomorrow", or "Fri 19 Dec".
pub fn day_label(mid: f64, today: f64) -> String {
    let n = ((mid - today) / DAY_MS).round() as i64;
    match n {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        -1 => "Yesterday".into(),
        _ => {
            let d = date(mid + 12.0 * 3.6e6);
            format!(
                "{} {} {}",
                &WEEKDAYS[d.get_day() as usize % 7][..3],
                d.get_date(),
                &MONTHS[d.get_month() as usize % 12][..3]
            )
        }
    }
}

/// The events on the local day starting at `mid`: all-day ones first,
/// then by time.
pub fn events_on(events: &[Event], mid: f64) -> Vec<&Event> {
    let key = key_of(mid + 12.0 * 3.6e6);
    let end = midnight(mid + 12.0 * 3.6e6, 1);
    let mut out: Vec<&Event> = events
        .iter()
        .filter(|e| {
            if e.all_day {
                e.covers_day(&key)
            } else {
                (e.start_ms as f64) < end && (e.end_ms as f64) > mid
            }
        })
        .collect();
    out.sort_by_key(|e| (!e.all_day, e.start_ms));
    out
}

/// "All day", "4:30 – 5:15 pm", or for one that runs past midnight
/// "from 10 pm" / "until 2 am".
pub fn when_label(e: &Event, mid: f64) -> String {
    if e.all_day {
        return "All day".into();
    }
    let end = midnight(mid + 12.0 * 3.6e6, 1);
    let (s, f) = (e.start_ms as f64, e.end_ms as f64);
    match (s < mid, f > end) {
        (true, true) => "All day".into(),
        (true, false) => format!("until {}", clock12(hm(f).0, hm(f).1)),
        (false, true) => format!("from {}", clock12(hm(s).0, hm(s).1)),
        (false, false) if f == s => clock12(hm(s).0, hm(s).1),
        _ => span(hm(s), hm(f)),
    }
}

/// The person an event belongs to, if any.
pub fn owner<'a>(e: &Event, people: &'a [Person]) -> Option<&'a Person> {
    let id = e.person.as_deref()?;
    people.iter().find(|p| p.id == id)
}

/// An event's colour: its person's, or a quiet grey for the family's.
pub fn colour(e: &Event, people: &[Person]) -> Color32 {
    let c = colour_rgb(owner(e, people).map_or("slate", |p| p.colour.as_str()));
    Color32::from_rgb(c[0], c[1], c[2])
}

/// What to call a calendar when choosing where an event goes.
pub fn cal_label(c: &CalInfo, people: &[Person]) -> String {
    c.person
        .as_deref()
        .and_then(|id| people.iter().find(|p| p.id == id))
        .map_or_else(|| c.name.clone(), |p| p.name.clone())
}

#[derive(Default)]
struct Shared {
    status: Option<CalStatus>,
    events: Vec<Event>,
    home: Option<HomeInfo>,
    error: Option<String>,
    busy: bool,
    /// Bumped after every change, so the Today card catches up.
    changes: u64,
}

/// A new event being filled in.
struct Draft {
    title: String,
    day: f64,
    all_day: bool,
    time: String,
    minutes: i64,
    calendar: Option<String>,
}

#[derive(Default)]
pub struct Plans {
    shared: Rc<RefCell<Shared>>,
    open: bool,
    /// Local midnight of the first day shown.
    start: f64,
    /// The event tapped: (calendar, id).
    selected: Option<(String, String)>,
    draft: Option<Draft>,
}

impl Plans {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
        self.draft = None;
        self.selected = None;
    }

    /// How many changes have been made here; the Today card reloads when
    /// it moves.
    pub fn changes(&self) -> u64 {
        self.shared.borrow().changes
    }

    pub fn show(&mut self, token: Option<String>, ctx: &egui::Context, add: bool) {
        self.open = true;
        self.start = midnight(js_sys::Date::now(), 0);
        self.selected = None;
        self.draft = None;
        self.reload(token, ctx);
        if add {
            self.new_draft(self.start);
        }
    }

    pub fn stats(&self) -> Value {
        let s = self.shared.borrow();
        json!({
            "open": self.open,
            "events": s.events.len(),
            "adding": self.draft.is_some(),
            "error": s.error,
        })
    }

    fn new_draft(&mut self, day: f64) {
        let calendar = self.shared.borrow().status.as_ref().and_then(|s| {
            s.calendars
                .iter()
                .find(|c| c.can_write && c.person.is_none())
                .or_else(|| s.calendars.iter().find(|c| c.can_write))
                .map(|c| c.id.clone())
        });
        self.draft = Some(Draft {
            title: String::new(),
            day,
            all_day: false,
            time: String::new(),
            minutes: 60,
            calendar,
        });
    }

    fn reload(&self, token: Option<String>, ctx: &egui::Context) {
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        let (from, to) = (self.start, midnight(self.start, 7));
        wasm_bindgen_futures::spawn_local(async move {
            let status = get_text("/api/calendar", token.as_deref()).await;
            let home = get_text("/api/home", token.as_deref()).await;
            let path = format!("/api/calendar/events?from={from}&to={to}");
            let events = get_text(&path, token.as_deref()).await;
            let mut s = sh.borrow_mut();
            match status
                .and_then(|b| serde_json::from_str::<CalStatus>(&b).map_err(|e| e.to_string()))
            {
                Ok(st) => s.status = Some(st),
                Err(e) => s.error = Some(e),
            }
            if let Ok(h) =
                home.and_then(|b| serde_json::from_str::<HomeInfo>(&b).map_err(|e| e.to_string()))
            {
                s.home = Some(h);
            }
            if let Ok(l) = events
                .and_then(|b| serde_json::from_str::<EventList>(&b).map_err(|e| e.to_string()))
            {
                s.events = l.events;
            }
            drop(s);
            ctx.request_repaint();
        });
    }

    /// Sends a change to Google (through Argus), then reloads.
    fn send(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
        token: Option<String>,
        ctx: &egui::Context,
    ) {
        let sh = self.shared.clone();
        let ctx2 = ctx.clone();
        let me = Plans {
            shared: self.shared.clone(),
            start: self.start,
            ..Plans::default()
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
                match r {
                    Ok(_) => s.changes += 1,
                    Err(e) => s.error = Some(e),
                }
            }
            me.reload(token, &ctx2);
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
        let _ = ui.interact(panel, ui.scope_id().with("plans-bg"), Sense::click());
        let inner = panel.shrink2(vec2(18.0, 14.0));
        let (status, events, people, error, busy) = {
            let s = self.shared.borrow();
            (
                s.status.clone(),
                s.events.clone(),
                s.home
                    .as_ref()
                    .map(|h| h.people.clone())
                    .unwrap_or_default(),
                s.error.clone(),
                s.busy,
            )
        };
        let today = midnight(js_sys::Date::now(), 0);
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Calendar")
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
            let Some(status) = status else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("Loading").color(TEXT_2));
                });
                return;
            };
            if !status.connected || status.calendars.is_empty() {
                note(
                    ui,
                    "Google Calendar isn't connected yet. Connect it in Set up on the computer.",
                    TEXT_2,
                );
                return;
            }
            if let Some(e) = error.as_ref().or(status.error.as_ref()) {
                note(ui, e, ALERT);
            }
            let writable: Vec<CalInfo> = status
                .calendars
                .iter()
                .filter(|c| c.can_write)
                .cloned()
                .collect();

            // The week, and adding.
            ui.horizontal(|ui| {
                if pill(ui, "‹", "week-back", Kind::Plain, true).clicked() {
                    self.start = midnight(self.start + 12.0 * 3.6e6, -7);
                    self.selected = None;
                    self.reload(token.clone(), &ctx);
                }
                let last = midnight(self.start + 12.0 * 3.6e6, 6);
                let (a, b) = (date(self.start), date(last + 12.0 * 3.6e6));
                let range = if a.get_month() == b.get_month() {
                    format!(
                        "{} – {} {}",
                        a.get_date(),
                        b.get_date(),
                        &MONTHS[b.get_month() as usize % 12][..3]
                    )
                } else {
                    format!(
                        "{} {} – {} {}",
                        a.get_date(),
                        &MONTHS[a.get_month() as usize % 12][..3],
                        b.get_date(),
                        &MONTHS[b.get_month() as usize % 12][..3]
                    )
                };
                ui.label(
                    egui::RichText::new(range)
                        .font(theme::regular(15.0))
                        .color(TEXT),
                );
                if pill(ui, "›", "week-next", Kind::Plain, true).clicked() {
                    self.start = midnight(self.start + 12.0 * 3.6e6, 7);
                    self.selected = None;
                    self.reload(token.clone(), &ctx);
                }
                if (self.start - today).abs() > 3.6e6
                    && pill(ui, "This week", "week-now", Kind::Plain, true).clicked()
                {
                    self.start = today;
                    self.reload(token.clone(), &ctx);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.draft.is_none()
                        && pill(ui, "Add", "add", Kind::Primary, !writable.is_empty()).clicked()
                    {
                        self.selected = None;
                        self.new_draft(self.start.max(today));
                    }
                });
            });
            if writable.is_empty() {
                note(
                    ui,
                    "Argus can only read these calendars. To add plans here, share one with \
                     Argus with \"Make changes to events\".",
                    TEXT_3,
                );
            }
            if self.draft.is_some() {
                self.draft_ui(ui, &writable, &people, today, &token, &ctx);
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for i in 0..7 {
                        let mid = midnight(self.start + 12.0 * 3.6e6, i);
                        self.day_ui(ui, mid, today, &events, &people, &status, &token, &ctx);
                    }
                    ui.add_space(20.0);
                });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn day_ui(
        &mut self,
        ui: &mut egui::Ui,
        mid: f64,
        today: f64,
        events: &[Event],
        people: &[Person],
        status: &CalStatus,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        ui.add_space(6.0);
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
        ui.painter()
            .hline(r.x_range(), r.center().y, Stroke::new(1.0, LINE));
        ui.label(
            egui::RichText::new(day_label(mid, today))
                .font(theme::semibold(15.0))
                .color(if (mid - today).abs() < 3.6e6 {
                    ACCENT
                } else {
                    TEXT
                }),
        );
        let list = events_on(events, mid);
        if list.is_empty() {
            ui.label(
                egui::RichText::new("Nothing planned")
                    .font(theme::regular(13.5))
                    .color(TEXT_3),
            );
            return;
        }
        for e in list {
            let w = ui.available_width();
            let place = e.location.is_some();
            let h = if place { 52.0 } else { 38.0 };
            let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
            remember(&format!("event-{}", e.title), rect);
            let p = ui.painter();
            let c = colour(e, people);
            let on = self
                .selected
                .as_ref()
                .is_some_and(|(cal, id)| *cal == e.calendar && *id == e.id);
            if on || resp.hovered() {
                p.rect_filled(rect, CornerRadius::same(6), theme::SURFACE);
            }
            p.rect_filled(
                Rect::from_min_size(rect.min + vec2(4.0, 6.0), vec2(4.0, h - 12.0)),
                CornerRadius::same(2),
                c,
            );
            let top = rect.top() + 19.0;
            // Narrow (a phone): a shorter time column.
            let col = if w > 440.0 { 150.0 } else { 116.0 };
            let who = owner(e, people);
            let who_w = who.map_or(0.0, |o| {
                p.layout_no_wrap(o.name.clone(), theme::regular(13.0), c)
                    .size()
                    .x
                    + 10.0
            });
            let room = w - col - who_w - 8.0;
            p.text(
                egui::pos2(rect.left() + 18.0, top),
                Align2::LEFT_CENTER,
                when_label(e, mid),
                theme::regular(14.0),
                TEXT_2,
            );
            let title = p.text(
                egui::pos2(rect.left() + col, top),
                Align2::LEFT_CENTER,
                super::fridge::fit_text(p, &e.title, theme::semibold(15.0), room),
                theme::semibold(15.0),
                TEXT,
            );
            if let Some(who) = who {
                p.text(
                    egui::pos2(title.right() + 10.0, top),
                    Align2::LEFT_CENTER,
                    &who.name,
                    theme::regular(13.0),
                    c,
                );
            }
            if let Some(l) = &e.location {
                p.text(
                    egui::pos2(rect.left() + col, top + 20.0),
                    Align2::LEFT_CENTER,
                    super::fridge::fit_text(p, l, theme::regular(12.5), w - col - 8.0),
                    theme::regular(12.5),
                    TEXT_3,
                );
            }
            if resp.clicked() {
                self.selected = if on {
                    None
                } else {
                    Some((e.calendar.clone(), e.id.clone()))
                };
            }
            if on {
                let cal = status.calendars.iter().find(|c| c.id == e.calendar);
                ui.horizontal(|ui| {
                    ui.add_space(18.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "In {}",
                            cal.map_or(e.calendar.as_str(), |c| c.name.as_str())
                        ))
                        .font(theme::regular(12.5))
                        .color(TEXT_3),
                    );
                    if cal.is_some_and(|c| c.can_write)
                        && pill(
                            ui,
                            "Remove",
                            &format!("remove-{}", e.title),
                            Kind::Danger,
                            true,
                        )
                        .clicked()
                    {
                        let path = format!(
                            "/api/calendar/events/{}/{}",
                            js_sys::encode_uri_component(&e.calendar),
                            js_sys::encode_uri_component(&e.id)
                        );
                        self.send("DELETE", path, None, token.clone(), ctx);
                        self.selected = None;
                    }
                });
            }
        }
    }

    fn draft_ui(
        &mut self,
        ui: &mut egui::Ui,
        writable: &[CalInfo],
        people: &[Person],
        today: f64,
        token: &Option<String>,
        ctx: &egui::Context,
    ) {
        let Some(d) = &mut self.draft else { return };
        let mut save = false;
        let mut cancel = false;
        egui::Frame::NONE
            .fill(theme::SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
                let t = ui.add(
                    egui::TextEdit::singleline(&mut d.title)
                        .hint_text("What's happening?")
                        .font(theme::regular(16.0))
                        .desired_width(f32::INFINITY),
                );
                remember("title", t.rect);
                ui.horizontal(|ui| {
                    if pill(ui, "‹", "day-back", Kind::Plain, d.day > today + 3.6e6).clicked() {
                        d.day = midnight(d.day + 12.0 * 3.6e6, -1);
                    }
                    ui.label(
                        egui::RichText::new(day_label(d.day, today))
                            .font(theme::regular(15.0))
                            .color(TEXT),
                    );
                    if pill(ui, "›", "day-next", Kind::Plain, true).clicked() {
                        d.day = midnight(d.day + 12.0 * 3.6e6, 1);
                    }
                    ui.add_space(8.0);
                    let kind = if d.all_day {
                        Kind::Primary
                    } else {
                        Kind::Plain
                    };
                    if pill(ui, "All day", "all-day", kind, true).clicked() {
                        d.all_day = !d.all_day;
                    }
                });
                if !d.all_day {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("At").color(TEXT_2));
                        let t = ui.add(
                            egui::TextEdit::singleline(&mut d.time)
                                .hint_text("4:30 pm")
                                .font(theme::regular(15.0))
                                .desired_width(90.0),
                        );
                        remember("time", t.rect);
                    });
                    ui.horizontal_wrapped(|ui| {
                        for (label, mins) in LENGTHS {
                            let kind = if d.minutes == *mins {
                                Kind::Primary
                            } else {
                                Kind::Plain
                            };
                            if pill(ui, label, &format!("len-{mins}"), kind, true).clicked() {
                                d.minutes = *mins;
                            }
                        }
                    });
                    if !d.time.trim().is_empty() && parse_clock(&d.time).is_none() {
                        note(ui, "Times are like 4:30 pm or 16:30.", ALERT);
                    }
                }
                if writable.len() > 1 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new("For").color(TEXT_2));
                        for c in writable {
                            let on = d.calendar.as_deref() == Some(&c.id);
                            let label = cal_label(c, people);
                            if pill(
                                ui,
                                &label,
                                &format!("cal-{label}"),
                                if on { Kind::Primary } else { Kind::Plain },
                                true,
                            )
                            .clicked()
                            {
                                d.calendar = Some(c.id.clone());
                            }
                        }
                    });
                }
                let ok = !d.title.trim().is_empty()
                    && d.calendar.is_some()
                    && (d.all_day || parse_clock(&d.time).is_some());
                ui.horizontal(|ui| {
                    if pill(ui, "Save", "save", Kind::Primary, ok).clicked() && ok {
                        save = true;
                    }
                    if pill(ui, "Cancel", "cancel", Kind::Plain, true).clicked() {
                        cancel = true;
                    }
                });
            });
        if save {
            let d = self.draft.take().expect("a draft");
            let mut body = json!({
                "calendar": d.calendar,
                "title": d.title.trim(),
                "all_day": d.all_day,
            });
            if d.all_day {
                body["start_day"] = json!(key_of(d.day + 12.0 * 3.6e6));
            } else if let Some((h, m)) = parse_clock(&d.time) {
                let start = at(d.day, h, m);
                body["start_ms"] = json!(start as i64);
                body["end_ms"] = json!((start + d.minutes as f64 * 60_000.0) as i64);
            }
            self.send(
                "POST",
                "/api/calendar/events".into(),
                Some(body),
                token.clone(),
                ctx,
            );
        } else if cancel {
            self.draft = None;
        }
    }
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
