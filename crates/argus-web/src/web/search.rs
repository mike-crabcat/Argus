//! Event search: a query box and a results panel with each event's still,
//! summary, camera and time. A camera's events close together are one row,
//! a visit, which opens to show each of them; clicking an event replays it. With a model set
//! up, "Ask" lets it read the question (times, places) first.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use eframe::egui::{
    self, Align2, CornerRadius, Rect, Sense, Stroke, StrokeKind, TextureHandle, pos2, vec2,
};

use super::theme::{self, ALERT, BG, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{fetch_image, send};

thread_local! {
    /// Result rows drawn this frame, (event id, [x, y, w, h]), for scripts.
    static ROWS: RefCell<Vec<(i64, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Hit {
    pub id: i64,
    pub camera: String,
    pub start_ms: i64,
    pub label: String,
    pub summary: Option<String>,
    #[serde(default)]
    pub notable: Option<bool>,
    #[serde(default)]
    pub stills: Vec<String>,
    /// Who the person is, when Argus recognised a face.
    #[serde(default)]
    pub who: Option<crate::home::EventWho>,
    /// When it ended (a visit: when its last event did).
    #[serde(default)]
    pub end_ms: i64,
    /// A visit's kinds, and its events, oldest first. Empty for a plain
    /// event.
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub events: Vec<Hit>,
    /// The door greeter's call, when it answered this ring.
    #[serde(default)]
    pub greeter: Option<Greeting>,
}

/// What the door greeter heard and said (`events/{id}/greeter.json`).
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct Greeting {
    #[serde(default)]
    pub visitor: Option<GreetVisitor>,
    #[serde(default)]
    pub lines: Vec<GreetLine>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct GreetVisitor {
    pub name: Option<String>,
    pub from: Option<String>,
    pub reason: Option<String>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct GreetLine {
    pub who: String,
    pub text: String,
}

impl Greeting {
    /// "Answered: Mike (Acme), saying hello", for the visit's row.
    pub fn headline(&self) -> String {
        let v = self.visitor.clone().unwrap_or_default();
        let who = match (&v.name, &v.from) {
            (Some(n), Some(f)) => format!("{n} ({f})"),
            (Some(n), None) => n.clone(),
            (None, Some(f)) => format!("someone from {f}"),
            (None, None) => "didn't say who they were".into(),
        };
        let mut out = format!("Answered: {who}");
        if let Some(r) = &v.reason {
            out.push_str(&format!(", {r}"));
        }
        if let Some(m) = &v.message {
            out.push_str(&format!(". Message: {m}"));
        }
        out
    }

    /// The conversation, a line each: "Argus: ...", "Visitor: ...".
    pub fn transcript(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|l| {
                let who = match l.who.as_str() {
                    "argus" => "Argus",
                    "visitor" => "Visitor",
                    "house" => "House",
                    w => w,
                };
                format!("{who}: {}", l.text)
            })
            .collect()
    }
}

/// How far apart a camera's events can be and still share a row, seconds
/// (0: a row each), with what the list calls it.
const GAPS: [(u32, &str); 6] = [
    (0, "Off"),
    (30, "30 s"),
    (60, "1 min"),
    (120, "2 min"),
    (300, "5 min"),
    (600, "10 min"),
];
const DEFAULT_GAP: u32 = 60;
/// Where this device keeps its choice.
const GAP_KEY: &str = "argus-visit-gap";

fn stored_gap() -> u32 {
    super::local_storage()
        .and_then(|s| s.get_item(GAP_KEY).ok().flatten())
        .and_then(|v| v.parse().ok())
        .filter(|g| GAPS.iter().any(|(s, _)| s == g))
        .unwrap_or(DEFAULT_GAP)
}

impl Hit {
    fn replay(&self) -> SearchAction {
        SearchAction::Replay {
            camera: self.camera.clone(),
            t_ms: self.start_ms as f64,
        }
    }

    /// "person", or the name Argus recognised ("Sarah", "Sarah?").
    pub fn label(&self) -> String {
        let named = self.who.as_ref().and_then(|w| {
            let sure = w.named()?.1;
            let n = w.name.as_deref()?;
            Some(if sure { n.to_owned() } else { format!("{n}?") })
        });
        named.unwrap_or_else(|| {
            if self.labels.is_empty() {
                self.label.clone()
            } else {
                self.labels.join(", ")
            }
        })
    }
}

#[derive(Default)]
struct Shared {
    results: Vec<Hit>,
    /// How the server read the query, when the model rewrote it.
    reading: Option<String>,
    busy: bool,
    error: Option<String>,
    thumbs: HashMap<String, TextureHandle>,
    agent: Option<bool>,
}

pub enum SearchAction {
    Replay { camera: String, t_ms: f64 },
}

pub struct Search {
    pub open: bool,
    /// Seconds between events that share a row (see [`GAPS`]).
    gap: u32,
    /// Visits opened to show their events, by their first event's id.
    opened: HashSet<i64>,
    pub query: String,
    pub smart: bool,
    shared: Rc<RefCell<Shared>>,
    loading: HashSet<String>,
    focus: bool,
    asked_agent: bool,
}

impl Default for Search {
    fn default() -> Self {
        Search {
            open: false,
            gap: stored_gap(),
            opened: HashSet::new(),
            query: String::new(),
            smart: false,
            shared: Default::default(),
            loading: HashSet::new(),
            focus: false,
            asked_agent: false,
        }
    }
}

/// ("13:05", "Tue 18 Nov") in local time.
pub(super) fn when(ms: i64) -> (String, String) {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms as f64));
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    (
        format!("{:02}:{:02}", d.get_hours(), d.get_minutes()),
        format!(
            "{} {} {}",
            DAYS[d.get_day() as usize % 7],
            d.get_date(),
            MONTHS[d.get_month() as usize % 12]
        ),
    )
}

impl Search {
    /// Whether a search has run (or is running) yet.
    pub fn ran(&self) -> bool {
        let s = self.shared.borrow();
        s.busy || !s.results.is_empty() || s.error.is_some()
    }

    pub fn rows() -> Vec<(i64, [f32; 4])> {
        ROWS.with(|r| r.borrow().clone())
    }

    pub fn stats(&self) -> serde_json::Value {
        let s = self.shared.borrow();
        serde_json::json!({
            "open": self.open,
            "query": self.query,
            "busy": s.busy,
            "error": s.error,
            "reading": s.reading,
            "results": s.results.len(),
            "gap": self.gap,
            "events": s.results.iter().map(|h| h.events.len().max(1)).sum::<usize>(),
            "thumbs": s.thumbs.len(),
            "first": s.results.first().map(|h| serde_json::json!({
                "id": h.id, "camera": h.camera, "summary": h.summary, "stills": h.stills.len(),
            })),
            "rows": Self::rows(),
        })
    }

    pub fn run(&mut self, token: Option<String>, ctx: &egui::Context) {
        let q = self.query.trim().to_owned();
        self.open = true;
        {
            let mut s = self.shared.borrow_mut();
            s.busy = true;
            s.error = None;
        }
        let smart = self.smart && self.shared.borrow().agent == Some(true);
        let path = format!(
            "/api/events/search?limit=60&group={}&q={}{}",
            self.gap,
            js_sys::encode_uri_component(&q),
            if smart { "&smart=1" } else { "" }
        );
        let (shared, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let r = send("GET", &path, None, None, token.as_deref()).await;
            let mut s = shared.borrow_mut();
            s.busy = false;
            match r {
                Ok((200, body)) => {
                    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    s.results = serde_json::from_value(v["results"].clone()).unwrap_or_default();
                    s.reading = (v["query"]["rewritten"] == true).then(|| {
                        let mut parts =
                            vec![format!("\"{}\"", v["query"]["text"].as_str().unwrap_or(""))];
                        if let Some(c) = v["query"]["cameras"].as_array().filter(|c| !c.is_empty())
                        {
                            parts.push(
                                c.iter()
                                    .filter_map(|x| x.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            );
                        }
                        if let Some(f) = v["query"]["from_ms"].as_i64() {
                            let (t, d) = when(f);
                            parts.push(format!("from {d} {t}"));
                        }
                        format!("Searched {}", parts.join(" · "))
                    });
                }
                Ok((code, _)) => s.error = Some(format!("Search failed (HTTP {code}).")),
                Err(e) => s.error = Some(e),
            }
            ctx.request_repaint();
        });
    }

    fn check_agent(&mut self, token: Option<String>, ctx: &egui::Context) {
        if self.asked_agent {
            return;
        }
        self.asked_agent = true;
        let (shared, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok((200, body)) =
                send("GET", "/api/agent/status", None, None, token.as_deref()).await
            {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                shared.borrow_mut().agent = Some(v["configured"] == true);
                ctx.request_repaint();
            }
        });
    }

    fn thumb(
        &mut self,
        key: &str,
        token: Option<String>,
        ctx: &egui::Context,
    ) -> Option<TextureHandle> {
        if let Some(t) = self.shared.borrow().thumbs.get(key) {
            return Some(t.clone());
        }
        if self.loading.insert(key.to_owned()) {
            let (shared, ctx, key) = (self.shared.clone(), ctx.clone(), key.to_owned());
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok((size, _, rgba)) =
                    fetch_image(&format!("/api/media/{key}"), token.as_deref(), 360).await
                {
                    let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
                    let tex = ctx.load_texture(format!("still-{key}"), img, Default::default());
                    shared.borrow_mut().thumbs.insert(key, tex);
                    ctx.request_repaint();
                }
            });
        }
        None
    }

    /// The results panel, over the right of `area`.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        token: Option<String>,
    ) -> Option<SearchAction> {
        ROWS.with(|r| r.borrow_mut().clear());
        if !self.open {
            return None;
        }
        let ctx = ui.ctx().clone();
        self.check_agent(token.clone(), &ctx);
        // Activity's Events half fills `area`.
        let panel = area;
        let p = ui.painter().clone();
        p.rect_filled(panel, CornerRadius::ZERO, BG);
        // Clicks inside the panel stay in it.
        let _ = ui.interact(panel, ui.scope_id().with("search-bg"), Sense::click());
        let mut action = None;
        let inner = panel.shrink2(vec2(14.0, 12.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            ui.horizontal(|ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text("Search events: parcel, van, back gate…")
                        .desired_width(ui.available_width())
                        .margin(vec2(12.0, 7.0)),
                );
                if std::mem::take(&mut self.focus) {
                    edit.request_focus();
                }
                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.run(token.clone(), &ctx);
                }
            });
            if self.shared.borrow().agent == Some(true) {
                ui.checkbox(
                    &mut self.smart,
                    "Let the agent read the question (times, places)",
                );
            }
            let (busy, error, reading, n, events) = {
                let s = self.shared.borrow();
                (
                    s.busy,
                    s.error.clone(),
                    s.reading.clone(),
                    s.results.len(),
                    s.results
                        .iter()
                        .map(|h| h.events.len().max(1))
                        .sum::<usize>(),
                )
            };
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("Searching…").color(TEXT_2));
                });
            } else if let Some(e) = error {
                ui.label(egui::RichText::new(e).color(ALERT));
            } else {
                let plural = |n: usize| if n == 1 { "" } else { "s" };
                let mut line = if events > n {
                    format!("{n} visit{} · {events} events", plural(n))
                } else {
                    format!("{n} event{}", plural(n))
                };
                if let Some(r) = reading {
                    line = format!("{line} · {r}");
                }
                ui.label(
                    egui::RichText::new(line)
                        .font(theme::regular(12.0))
                        .color(TEXT_3),
                );
            }
            let mut gap = self.gap;
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Join events within")
                        .font(theme::regular(12.0))
                        .color(TEXT_2),
                );
                let name = |g: u32| GAPS.iter().find(|(s, _)| *s == g).map_or("", |(_, n)| n);
                egui::ComboBox::from_id_salt("visit-gap")
                    .selected_text(name(gap))
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        for (g, label) in GAPS {
                            ui.selectable_value(&mut gap, g, label);
                        }
                    });
            });
            if gap != self.gap {
                self.gap = gap;
                if let Some(s) = super::local_storage() {
                    let _ = s.set_item(GAP_KEY, &gap.to_string());
                }
                self.run(token.clone(), &ctx);
            }
            let results = self.shared.borrow().results.clone();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for h in &results {
                        let mut text = h
                            .summary
                            .clone()
                            .unwrap_or_else(|| format!("{} detected (no summary)", h.label()));
                        if let Some(g) = &h.greeter {
                            text = match &h.summary {
                                Some(s) => format!("{}\n{s}", g.headline()),
                                None => g.headline(),
                            };
                        }
                        let talk = h
                            .greeter
                            .as_ref()
                            .map(Greeting::transcript)
                            .unwrap_or_default();
                        // A visit opens to its events; a greeting to what was said.
                        let visit = h.events.len() > 1 || !talk.is_empty();
                        // A visit is known by its first event: later ones
                        // may still join it.
                        let key = h.events.first().map_or(h.id, |e| e.id);
                        let open = visit && self.opened.contains(&key);
                        let more = visit.then(|| {
                            let n = h.events.len().max(1);
                            let what = match (talk.is_empty(), n) {
                                (true, n) => format!("{n} events"),
                                (false, 1) => "Conversation".to_owned(),
                                (false, n) => format!("Conversation, {n} events"),
                            };
                            format!("{what} · tap to {}", if open { "close" } else { "open" })
                        });
                        let resp = self.row(ui, h, text, more, 0.0, &token);
                        if resp.clicked() {
                            if !visit {
                                action = Some(h.replay());
                            } else if !self.opened.remove(&key) {
                                self.opened.insert(key);
                            }
                        }
                        if !open {
                            continue;
                        }
                        if !talk.is_empty() {
                            self.conversation(ui, &talk);
                        }
                        // Summaries cover several events: say each once.
                        let mut said = h.summary.clone();
                        let single = [h.clone()];
                        let events: &[Hit] = if h.events.is_empty() {
                            &single
                        } else {
                            &h.events
                        };
                        for e in events {
                            let text = match &e.summary {
                                Some(s) if said.as_ref() != Some(s) => {
                                    said = Some(s.clone());
                                    s.clone()
                                }
                                _ => String::new(),
                            };
                            if self.row(ui, e, text, None, 20.0, &token).clicked() {
                                action = Some(e.replay());
                            }
                        }
                    }
                });
        });
        action
    }

    /// What the door greeter and the visitor said, under an opened visit.
    fn conversation(&self, ui: &mut egui::Ui, lines: &[String]) {
        let indent = 32.0;
        let w = (ui.available_width() - indent - 12.0).max(40.0);
        for l in lines {
            let col = if l.starts_with("Visitor:") {
                TEXT
            } else {
                TEXT_2
            };
            let g = ui
                .painter()
                .layout_job(wrapped(l.clone(), theme::regular(13.0), col, w, 6));
            let (r, _) = ui
                .allocate_exact_size(vec2(ui.available_width(), g.size().y + 6.0), Sense::hover());
            ui.painter()
                .galley(pos2(r.left() + indent, r.top() + 3.0), g, col);
        }
        ui.add_space(6.0);
    }

    /// One row: a still, "camera · time · kind" and `text`, then `more` in
    /// a quieter line, all `indent` points in.
    fn row(
        &mut self,
        ui: &mut egui::Ui,
        h: &Hit,
        text: String,
        more: Option<String>,
        indent: f32,
        token: &Option<String>,
    ) -> egui::Response {
        // Phones get a smaller still; each row is as tall as its summary
        // (up to a few lines), so rows never draw over each other on a
        // narrow screen.
        let width = ui.available_width();
        let (tw, th) = crate::layout::search_thumb(width);
        let shrink = if indent > 0.0 { 0.75 } else { 1.0 };
        let thumb_size = vec2(tw, th) * shrink;
        let text_w = (width - indent - thumb_size.x - 26.0).max(40.0);
        let col = if h.summary.is_some() || h.greeter.is_some() {
            TEXT
        } else {
            TEXT_3
        };
        let g = ui.painter().layout_job(wrapped(
            text,
            theme::regular(13.0),
            col,
            text_w,
            SUMMARY_ROWS,
        ));
        let more = more.map(|m| {
            ui.painter()
                .layout_job(wrapped(m, theme::regular(12.0), TEXT_2, text_w, 1))
        });
        let more_h = more.as_ref().map_or(0.0, |m| m.size().y + 4.0);
        let row_h = crate::layout::search_row_height(thumb_size.y, g.size().y + more_h);
        let (row, resp) = ui.allocate_exact_size(vec2(width, row_h), Sense::click());
        ROWS.with(|r| {
            r.borrow_mut()
                .push((h.id, [row.min.x, row.min.y, row.width(), row.height()]))
        });
        let row = Rect::from_min_max(row.min + vec2(indent, 0.0), row.max);
        let p = ui.painter();
        if resp.hovered() {
            p.rect_filled(row, CornerRadius::same(8), SURFACE);
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let thumb = Rect::from_min_size(row.min + vec2(6.0, 6.0), thumb_size);
        p.rect_filled(thumb, CornerRadius::same(6), SURFACE);
        if let Some(key) = h.stills.first() {
            if let Some(t) = self.thumb(key, token.clone(), ui.ctx()) {
                let [tw, th] = t.size();
                let (fx, fy, fw, fh) =
                    crate::layout::fit(thumb.width(), thumb.height(), tw as f32 / th as f32);
                let r = Rect::from_min_size(thumb.min + vec2(fx, fy), vec2(fw, fh));
                egui::Image::new((t.id(), r.size()))
                    .corner_radius(CornerRadius::same(6))
                    .paint_at(ui, r);
            }
        } else {
            p.text(
                thumb.center(),
                Align2::CENTER_CENTER,
                "no still",
                theme::regular(11.0),
                TEXT_3,
            );
        }
        let x = thumb.right() + 12.0;
        let (mut t, d) = when(h.start_ms);
        let ended = when(h.end_ms).0;
        if h.events.len() > 1 && ended != t {
            t = format!("{t}–{ended}");
        }
        // Today's events don't need the date.
        let head = if d == when(js_sys::Date::now() as i64).1 {
            format!("{} · {t} · {}", h.camera, h.label())
        } else {
            format!("{} · {d} {t} · {}", h.camera, h.label())
        };
        let head = p.layout_job(wrapped(head, theme::mono(11.0), TEXT_2, text_w, 1));
        p.galley(
            pos2(x, row.top() + 14.0 - head.size().y / 2.0),
            head,
            TEXT_2,
        );
        if h.notable == Some(true) && indent == 0.0 {
            // On the thumbnail's corner, clear of the text.
            let tag = Rect::from_min_size(thumb.min + vec2(4.0, 4.0), vec2(56.0, 17.0));
            p.rect_filled(tag, CornerRadius::same(8), BG.gamma_multiply(0.85));
            p.rect_stroke(
                tag,
                CornerRadius::same(8),
                Stroke::new(1.0, ALERT),
                StrokeKind::Inside,
            );
            p.text(
                tag.center(),
                Align2::CENTER_CENTER,
                "notable",
                theme::regular(10.5),
                ALERT,
            );
        }
        let below = row.top() + 26.0 + g.size().y + 4.0;
        p.galley(pos2(x, row.top() + 26.0), g, col);
        if let Some(m) = more {
            p.galley(pos2(x, below), m, TEXT_2);
        }
        resp
    }
}

/// Summary lines shown in a result row; longer summaries end in "…".
const SUMMARY_ROWS: usize = 5;

/// Text wrapped to `width`, at most `rows` lines, cut short with "…".
fn wrapped(
    text: String,
    font: egui::FontId,
    color: egui::Color32,
    width: f32,
    rows: usize,
) -> egui::text::LayoutJob {
    let mut job =
        egui::text::LayoutJob::single_section(text, egui::TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping {
        max_width: width,
        max_rows: rows,
        break_anywhere: rows == 1,
        overflow_character: Some('…'),
    };
    job
}
