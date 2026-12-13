//! The Spend panel (main token only): what the model cost today, this
//! month against the cap, the last 30 local days, and a day's breakdown by
//! feature and camera with its most expensive calls. Click a day's bar to
//! see that day. The top bar's Spend pill shows today's cost, refreshed
//! every few minutes.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, pos2, vec2,
};
use serde_json::{Value, json};

use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{UNAUTHORIZED, get_text, sleep_ms};
use crate::spend::{
    Share, Spend as Data, call_name, calls, chart_scale, feature_name, is_first, money, money_fine,
    month_name, short_day, tokens, weekday_day,
};

pub const WIDTH: f32 = 480.0;
/// The pill's figure is refreshed this often (ms).
const PILL_EVERY_MS: i32 = 5 * 60_000;
/// The open panel is refreshed this often (ms).
const PANEL_EVERY_MS: i32 = 60_000;

thread_local! {
    /// Buttons and bars drawn this frame, (key, [x, y, w, h]), for scripts.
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
    /// A model is set up and this is the main token (from the status).
    available: bool,
    today_usd: Option<f64>,
    budget_usd: f64,
    data: Option<Data>,
    error: Option<String>,
    loading: bool,
    open: bool,
    /// The day picked in the chart (None: today).
    day: Option<String>,
    /// Bumped on each open and sign-in, so old loops stop.
    generation: u64,
}

#[derive(Default)]
pub struct Spend {
    shared: Rc<RefCell<Shared>>,
}

impl Spend {
    pub fn is_open(&self) -> bool {
        self.shared.borrow().open
    }

    pub fn available(&self) -> bool {
        self.shared.borrow().available
    }

    /// Today's spend and whether it is over the daily budget, for the pill.
    pub fn today(&self) -> Option<(f64, bool)> {
        let s = self.shared.borrow();
        s.today_usd
            .map(|t| (t, s.budget_usd > 0.0 && t > s.budget_usd))
    }

    pub fn close(&mut self) {
        let mut s = self.shared.borrow_mut();
        s.open = false;
        s.day = None;
    }

    pub fn forget(&mut self) {
        let generation = self.shared.borrow().generation + 1;
        *self.shared.borrow_mut() = Shared {
            generation,
            ..Shared::default()
        };
    }

    /// After signing in: whether spend is shown to us, and keep the pill's
    /// figure fresh while signed in.
    pub fn probe(&mut self, token: Option<String>, ctx: &egui::Context) {
        self.forget();
        let generation = self.shared.borrow().generation;
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            loop {
                if sh.borrow().generation != generation {
                    return;
                }
                if let Ok(body) = get_text("/api/agent/status", token.as_deref()).await
                    && let Ok(v) = serde_json::from_str::<Value>(&body)
                {
                    let mut s = sh.borrow_mut();
                    if s.generation != generation {
                        return;
                    }
                    // Only the main token sees spending.
                    match v["today_spend_usd"].as_f64() {
                        Some(t) => {
                            s.available = true;
                            s.today_usd = Some(t);
                            s.budget_usd = v["daily_budget_usd"].as_f64().unwrap_or(0.0);
                        }
                        None => {
                            s.available = false;
                            return;
                        }
                    }
                    ctx.request_repaint();
                }
                sleep_ms(PILL_EVERY_MS).await;
            }
        });
    }

    pub fn stats(&self) -> Value {
        let s = self.shared.borrow();
        json!({
            "available": s.available,
            "open": s.open,
            "today_usd": s.today_usd,
            "day": s.day,
            "loaded": s.data.is_some(),
            "selected": s.data.as_ref().map(|d| d.selected.day.clone()),
            "error": s.error,
            "buttons": BUTTONS.with(|b| b.borrow().clone()),
        })
    }

    /// Opens the panel (from the pill or a notification) and keeps it
    /// fresh while open.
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
            loop {
                {
                    let s = sh.borrow();
                    if !s.open || s.generation != generation {
                        return;
                    }
                }
                fetch(&sh, generation, token.clone(), &ctx).await;
                sleep_ms(PANEL_EVERY_MS).await;
            }
        });
    }

    /// Shows another day's breakdown.
    fn pick(&mut self, day: Option<String>, token: Option<String>, ctx: &egui::Context) {
        let generation = {
            let mut s = self.shared.borrow_mut();
            s.day = day;
            s.generation
        };
        let (sh, ctx) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            fetch(&sh, generation, token, &ctx).await;
        });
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
        let _ = ui.interact(panel, ui.scope_id().with("spend-bg"), Sense::click());
        let inner = panel.shrink2(vec2(16.0, 12.0));
        let (data, error, loading) = {
            let s = self.shared.borrow();
            (s.data.clone(), s.error.clone(), s.loading)
        };
        let mut picked: Option<Option<String>> = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Room for the scroll bar, which floats over the content.
                    ui.set_width(ui.available_width() - 10.0);
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Spend")
                                .font(theme::semibold(17.0))
                                .color(TEXT),
                        );
                        if loading {
                            ui.spinner();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let r = draw_pill(ui, "Close", Kind::Plain, true);
                            remember("close", r.rect);
                            if r.clicked() {
                                self.close();
                            }
                        });
                    });
                    if let Some(e) = &error {
                        note(ui, e, ALERT);
                    }
                    let Some(d) = data else {
                        if error.is_none() {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(egui::RichText::new("Loading").color(TEXT_2));
                            });
                        }
                        return;
                    };
                    let is_today = d.selected.day == d.today.day;
                    hero(ui, &d, is_today);
                    month_card(ui, &d);
                    section(
                        ui,
                        "Last 30 days",
                        if is_today {
                            "click a day for its breakdown"
                        } else {
                            ""
                        },
                    );
                    if let Some(pick) = chart(ui, &d) {
                        picked = Some(pick);
                    }
                    if !is_today {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Showing {}",
                                    weekday_day(&d.selected.day)
                                ))
                                .font(theme::regular(12.5))
                                .color(TEXT_2),
                            );
                            let r = draw_pill(ui, "Back to today", Kind::Plain, true);
                            remember("today", r.rect);
                            if r.clicked() {
                                picked = Some(None);
                            }
                        });
                    }
                    let when = if is_today {
                        "today".to_string()
                    } else {
                        short_day(&d.selected.day)
                    };
                    section(ui, &format!("By feature · {when}"), "cost · calls");
                    shares(ui, &d.selected.by_feature, true);
                    section(ui, &format!("By camera · {when}"), "cost · calls");
                    shares(ui, &d.selected.by_camera, false);
                    if !d.selected.top_calls.is_empty() {
                        section(ui, "Most expensive calls", "time · cost");
                        top_calls(ui, &d);
                    }
                    ui.add_space(6.0);
                    footnote(ui, &d);
                });
        });
        if let Some(day) = picked {
            self.pick(day, token, ui.ctx());
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close();
        }
    }
}

async fn fetch(
    sh: &Rc<RefCell<Shared>>,
    generation: u64,
    token: Option<String>,
    ctx: &egui::Context,
) {
    let day = {
        let mut s = sh.borrow_mut();
        s.loading = true;
        s.day.clone()
    };
    ctx.request_repaint();
    let path = match &day {
        Some(d) => format!("/api/agent/spend?days=30&day={d}"),
        None => "/api/agent/spend?days=30".into(),
    };
    let r = get_text(&path, token.as_deref())
        .await
        .and_then(|b| serde_json::from_str::<Data>(&b).map_err(|e| e.to_string()));
    let mut s = sh.borrow_mut();
    if s.generation != generation {
        return;
    }
    s.loading = false;
    match r {
        Ok(d) => {
            s.today_usd = Some(d.today.cost_usd);
            s.budget_usd = d.daily_budget_usd;
            s.data = Some(d);
            s.error = None;
        }
        Err(e) => {
            s.error = Some(if e == UNAUTHORIZED {
                "The server refused this token.".into()
            } else {
                format!("Couldn't load spending ({e}).")
            });
        }
    }
    ctx.request_repaint();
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
    if !hint.is_empty() {
        p.text(
            r.right_center(),
            Align2::RIGHT_CENTER,
            hint,
            theme::regular(12.0),
            TEXT_3,
        );
    }
}

/// The selected day's total: a large figure with calls and tokens.
fn hero(ui: &mut egui::Ui, d: &Data, is_today: bool) {
    let s = &d.selected;
    let over = d.daily_budget_usd > 0.0 && s.cost_usd > d.daily_budget_usd;
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::hover());
    let p = ui.painter();
    let big = p.text(
        pos2(r.left(), r.center().y),
        Align2::LEFT_CENTER,
        money(s.cost_usd),
        theme::semibold(34.0),
        if over { ALERT } else { TEXT },
    );
    let mut line = if is_today {
        format!("today so far · {}", calls(s.calls))
    } else {
        format!("{} · {}", weekday_day(&s.day), calls(s.calls))
    };
    if s.calls > 0 {
        line.push_str(&format!(
            " · {} in, {} out",
            tokens(s.input_tokens),
            tokens(s.output_tokens)
        ));
    }
    let g = p.layout(
        line,
        theme::regular(12.5),
        TEXT_2,
        (r.right() - big.right() - 12.0).max(80.0),
    );
    let h = g.size().y;
    p.galley(pos2(big.right() + 12.0, r.center().y + 9.0 - h), g, TEXT_2);
    if over {
        let t = format!(
            "{} over the {} daily budget",
            money(s.cost_usd - d.daily_budget_usd),
            money(d.daily_budget_usd)
        );
        p.text(
            pos2(big.right() + 12.0, r.center().y + 12.0),
            Align2::LEFT_TOP,
            t,
            theme::regular(12.0),
            ALERT,
        );
    }
    if over {
        ui.add_space(6.0);
    }
}

/// The month against the cap, with the projection as a dashed tick.
fn month_card(ui: &mut egui::Ui, d: &Data) {
    let m = &d.month;
    egui::Frame::NONE
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(theme::TILE_RADIUS))
        .inner_margin(14.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
            let p = ui.painter();
            p.text(
                r.left_center(),
                Align2::LEFT_CENTER,
                month_name(&m.start_day),
                theme::regular(13.5),
                TEXT,
            );
            let cap = p.text(
                r.right_center(),
                Align2::RIGHT_CENTER,
                format!("of {} cap", money(m.cap_usd)),
                theme::mono(11.5),
                TEXT_3,
            );
            p.text(
                pos2(cap.left() - 6.0, r.center().y),
                Align2::RIGHT_CENTER,
                money(m.spent_usd),
                theme::mono(11.5),
                TEXT,
            );
            let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::hover());
            let track = Rect::from_center_size(bar.center(), vec2(bar.width(), 6.0));
            let p = ui.painter();
            p.rect_filled(track, CornerRadius::same(3), LINE);
            let frac = |v: f64| {
                if m.cap_usd > 0.0 {
                    (v / m.cap_usd).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                }
            };
            let at_cap = m.cap_usd > 0.0 && m.spent_usd >= m.cap_usd;
            let fill = Rect::from_min_max(
                track.min,
                pos2(
                    track.left() + (track.width() * frac(m.spent_usd)).max(3.0),
                    track.bottom(),
                ),
            );
            p.rect_filled(
                fill,
                CornerRadius::same(3),
                if at_cap { ALERT } else { ACCENT },
            );
            let x = track.left() + track.width() * frac(m.projected_usd);
            dashed_v(p, x, bar.top() - 1.0, bar.bottom() + 1.0, TEXT_2);
            let text = if at_cap {
                "The cap is reached: event summaries and alert checks are paused until the 1st."
                    .to_string()
            } else {
                format!(
                    "On track for about {} by month's end (dashed mark). Resets on the 1st, \
                     midnight local time.",
                    money(m.projected_usd)
                )
            };
            note(ui, &text, if at_cap { ALERT } else { TEXT_2 });
        });
}

fn dashed_v(p: &egui::Painter, x: f32, y0: f32, y1: f32, color: Color32) {
    let mut y = y0;
    while y < y1 {
        p.vline(x, y..=(y + 2.0).min(y1), Stroke::new(1.5, color));
        y += 4.0;
    }
}

fn dashed_h(p: &egui::Painter, x0: f32, x1: f32, y: f32, color: Color32) {
    let mut x = x0;
    while x < x1 {
        p.hline(x..=(x + 4.0).min(x1), y, Stroke::new(1.0, color));
        x += 7.0;
    }
}

/// The last 30 days as bars, with the daily budget as a dashed line.
/// Returns the day clicked (None for today), if one was.
fn chart(ui: &mut egui::Ui, d: &Data) -> Option<Option<String>> {
    let w = ui.available_width();
    let (r, _) = ui.allocate_exact_size(vec2(w, 160.0), Sense::hover());
    let p = ui.painter().clone();
    let (pl, pr, pt, pb) = (44.0, 4.0, 10.0, 22.0);
    let plot = Rect::from_min_max(
        pos2(r.left() + pl, r.top() + pt),
        pos2(r.right() - pr, r.bottom() - pb),
    );
    let max_day = d.days.iter().map(|x| x.cost_usd).fold(0.0, f64::max);
    let (top, step) = chart_scale(max_day, d.daily_budget_usd);
    let y = |v: f64| plot.bottom() - (v / top).clamp(0.0, 1.0) as f32 * plot.height();
    let money_axis = |v: f64| {
        if step < 0.01 {
            format!("${v:.3}")
        } else {
            format!("${v:.2}")
        }
    };
    // Grid and axis labels.
    let mut g = 0.0;
    while g <= top + 1e-9 {
        if g > 0.0 {
            p.hline(
                plot.x_range(),
                y(g),
                Stroke::new(1.0, Color32::from_rgb(0x1B, 0x1B, 0x1F)),
            );
        }
        p.text(
            pos2(plot.left() - 6.0, y(g)),
            Align2::RIGHT_CENTER,
            money_axis(g),
            theme::mono(10.0),
            TEXT_3,
        );
        g += step;
    }
    p.hline(plot.x_range(), plot.bottom(), Stroke::new(1.0, LINE));
    let n = d.days.len().max(1);
    let bw = plot.width() / n as f32;
    let selected = &d.selected.day;
    let is_today = *selected == d.today.day;
    let mut clicked = None;
    let mut hovered: Option<(usize, Rect)> = None;
    for (i, day) in d.days.iter().enumerate() {
        let x0 = plot.left() + i as f32 * bw;
        let slot = Rect::from_min_max(pos2(x0, plot.top()), pos2(x0 + bw, plot.bottom()));
        // Month boundaries: a hairline and the month's name.
        if is_first(&day.day) && i > 0 {
            p.vline(x0, plot.y_range(), Stroke::new(1.0, LINE));
            p.text(
                pos2(x0 + 4.0, plot.top() + 2.0),
                Align2::LEFT_TOP,
                &short_day(&day.day)[2..],
                theme::regular(10.5),
                TEXT_3,
            );
        }
        let resp = ui.interact(slot, ui.scope_id().with(("spend-day", i)), Sense::click());
        remember(&format!("day:{}", day.day), slot);
        if resp.hovered() {
            hovered = Some((i, slot));
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.clicked() {
            clicked = Some(if day.day == d.today.day {
                None
            } else {
                Some(day.day.clone())
            });
        }
        if day.cost_usd <= 0.0 {
            continue;
        }
        let over = d.daily_budget_usd > 0.0 && day.cost_usd > d.daily_budget_usd;
        let mut color = if over { ALERT } else { ACCENT };
        let picked = day.day == *selected;
        if !is_today && !picked {
            color = color.gamma_multiply(0.45);
        } else if is_today && day.day != d.today.day && !over {
            color = color.gamma_multiply(0.8);
        }
        let bar = Rect::from_min_max(
            pos2(x0 + 1.0, y(day.cost_usd).min(plot.bottom() - 2.0)),
            pos2(x0 + bw - 1.0, plot.bottom()),
        );
        p.rect_filled(
            bar,
            CornerRadius {
                nw: 3,
                ne: 3,
                sw: 0,
                se: 0,
            },
            color,
        );
        if picked && !is_today {
            p.rect_stroke(
                slot.expand2(vec2(1.0, 0.0)),
                CornerRadius::same(3),
                Stroke::new(1.0, TEXT_2),
                StrokeKind::Outside,
            );
        }
    }
    // The budget line.
    if d.daily_budget_usd > 0.0 {
        let by = y(d.daily_budget_usd);
        dashed_h(&p, plot.left(), plot.right(), by, TEXT_2);
        p.text(
            pos2(plot.right(), by - 3.0),
            Align2::RIGHT_BOTTOM,
            "daily budget",
            theme::regular(10.5),
            TEXT_2,
        );
    }
    // Dates along the bottom: every week, and today.
    for (i, day) in d.days.iter().enumerate() {
        let last = i + 1 == n;
        if !(last || (n - 1 - i) % 7 == 0) || (!last && n - 1 - i < 4) {
            continue;
        }
        let x = plot.left() + i as f32 * bw + bw / 2.0;
        let (pos, align) = if last {
            (pos2(plot.right(), r.bottom() - 4.0), Align2::RIGHT_BOTTOM)
        } else {
            (pos2(x, r.bottom() - 4.0), Align2::CENTER_BOTTOM)
        };
        p.text(
            pos,
            align,
            if last {
                "Today".into()
            } else {
                short_day(&day.day)
            },
            theme::regular(10.5),
            TEXT_3,
        );
    }
    // The hovered day's figures.
    if let Some((i, slot)) = hovered {
        let day = &d.days[i];
        let over = d.daily_budget_usd > 0.0 && day.cost_usd > d.daily_budget_usd;
        let lines = [
            (weekday_day(&day.day), theme::regular(11.5), TEXT_2),
            (
                format!("{} · {}", money(day.cost_usd), calls(day.calls)),
                theme::regular(12.5),
                TEXT,
            ),
        ];
        let tp = ui.ctx().layer_painter(egui::LayerId::new(
            egui::Order::Tooltip,
            ui.scope_id().with("spend-tip"),
        ));
        let galleys: Vec<_> = lines
            .iter()
            .map(|(t, f, c)| tp.layout_no_wrap(t.clone(), f.clone(), *c))
            .chain(over.then(|| {
                tp.layout_no_wrap("over daily budget".into(), theme::regular(11.5), ALERT)
            }))
            .collect();
        let tw = galleys.iter().map(|g| g.size().x).fold(0.0, f32::max) + 20.0;
        let th = galleys.iter().map(|g| g.size().y + 2.0).sum::<f32>() + 14.0;
        let mut x = slot.center().x - tw / 2.0;
        x = x.clamp(r.left(), r.right() - tw);
        let tr = Rect::from_min_size(pos2(x, (plot.top() - 8.0).max(r.top())), vec2(tw, th));
        tp.rect_filled(tr, CornerRadius::same(8), SURFACE);
        tp.rect_stroke(
            tr,
            CornerRadius::same(8),
            Stroke::new(1.0, LINE),
            StrokeKind::Inside,
        );
        let mut gy = tr.top() + 7.0;
        for g in galleys {
            let h = g.size().y;
            tp.galley(pos2(tr.left() + 10.0, gy), g, TEXT);
            gy += h + 2.0;
        }
    }
    clicked
}

/// Rows of label, hairline bar, cost and calls.
fn shares(ui: &mut egui::Ui, rows: &[Share], features: bool) {
    if rows.is_empty() {
        note(ui, "No model calls.", TEXT_3);
        return;
    }
    let max = rows.iter().map(|s| s.cost_usd).fold(0.0, f64::max);
    for s in rows {
        separator(ui);
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
        let p = ui.painter();
        let name = match (&s.name, features) {
            (Some(n), true) => feature_name(n),
            (Some(n), false) => n.clone(),
            (None, _) => "No camera".into(),
        };
        let label_w = 150.0;
        let g = p.layout_no_wrap(name, theme::regular(13.0), TEXT);
        let clip = Rect::from_min_size(r.min, vec2(label_w - 8.0, r.height()));
        p.with_clip_rect(clip)
            .galley(pos2(r.left(), r.center().y - g.size().y / 2.0), g, TEXT);
        let calls_w = 64.0;
        let cost_w = 70.0;
        p.text(
            r.right_center(),
            Align2::RIGHT_CENTER,
            calls(s.calls),
            theme::mono(11.0),
            TEXT_3,
        );
        p.text(
            pos2(r.right() - calls_w - 8.0, r.center().y),
            Align2::RIGHT_CENTER,
            money_fine(s.cost_usd),
            theme::mono(11.5),
            TEXT,
        );
        let bx0 = r.left() + label_w;
        let bx1 = r.right() - calls_w - cost_w - 16.0;
        if bx1 > bx0 + 10.0 {
            let frac = if max > 0.0 {
                (s.cost_usd / max) as f32
            } else {
                0.0
            };
            let bar = Rect::from_min_max(
                pos2(bx0, r.center().y - 3.0),
                pos2(bx0 + ((bx1 - bx0) * frac).max(2.0), r.center().y + 3.0),
            );
            p.rect_filled(
                bar,
                CornerRadius {
                    nw: 0,
                    sw: 0,
                    ne: 3,
                    se: 3,
                },
                ACCENT,
            );
        }
    }
    separator(ui);
}

fn top_calls(ui: &mut egui::Ui, d: &Data) {
    for c in &d.selected.top_calls {
        separator(ui);
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
        let p = ui.painter();
        p.text(
            r.left_center(),
            Align2::LEFT_CENTER,
            &c.time,
            theme::mono(11.5),
            TEXT_2,
        );
        let cost = p.text(
            r.right_center(),
            Align2::RIGHT_CENTER,
            money_fine(c.cost_usd),
            theme::mono(11.5),
            TEXT,
        );
        let tok = p.text(
            pos2(cost.left() - 16.0, r.center().y),
            Align2::RIGHT_CENTER,
            format!(
                "{} in · {} out",
                tokens(c.input_tokens),
                tokens(c.output_tokens)
            ),
            theme::mono(11.0),
            TEXT_3,
        );
        let name_x = r.left() + 52.0;
        let clip = Rect::from_min_max(pos2(name_x, r.top()), pos2(tok.left() - 8.0, r.bottom()));
        let g = p.layout_no_wrap(
            call_name(&c.feature, c.camera.as_deref()),
            theme::regular(13.0),
            TEXT,
        );
        p.with_clip_rect(clip)
            .galley(pos2(name_x, r.center().y - g.size().y / 2.0), g, TEXT);
    }
    separator(ui);
}

fn footnote(ui: &mut egui::Ui, d: &Data) {
    let mut t = if d.estimated_share > 0.5 {
        "Costs this month are mostly estimated from the prices in argus.toml.".to_string()
    } else if d.estimated_share > 0.0 {
        format!(
            "Costs as reported by the provider for each call; {:.0}% of this month's are \
             estimated from configured prices.",
            d.estimated_share * 100.0
        )
    } else {
        "Costs as reported by the provider for each call.".to_string()
    };
    if let Some(k) = &d.openrouter {
        t.push_str(&format!(
            " OpenRouter says this key has spent {} this month (its month runs on UTC).",
            money(k.usage_monthly_usd)
        ));
    }
    if !d.model.is_empty() {
        t.push_str(&format!(" Model: {}.", d.model));
    }
    note(ui, &t, TEXT_3);
}

fn separator(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(r.x_range(), r.center().y, Stroke::new(1.0, LINE));
}

/// The top bar's Spend pill: "Spend $0.21". Returns whether it was clicked.
pub fn bar_pill(
    ui: &egui::Ui,
    rect: Rect,
    id: egui::Id,
    active: bool,
    today: Option<(f64, bool)>,
) -> bool {
    let resp = ui.interact(rect, id, Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::PILL_RADIUS),
        Stroke::new(
            1.0,
            if resp.hovered() || active {
                ACCENT
            } else {
                LINE
            },
        ),
        StrokeKind::Inside,
    );
    let label_color = if resp.hovered() || active {
        TEXT
    } else {
        TEXT_2
    };
    let label = p.layout_no_wrap("Spend".into(), theme::regular(12.5), label_color);
    let value = today.map(|(t, over)| {
        p.layout_no_wrap(money(t), theme::mono(11.5), if over { ALERT } else { TEXT })
    });
    let total = label.size().x + value.as_ref().map_or(0.0, |v| v.size().x + 6.0);
    let mut x = rect.center().x - total / 2.0;
    let cy = rect.center().y;
    let lw = label.size().x;
    p.galley(pos2(x, cy - label.size().y / 2.0), label, label_color);
    x += lw + 6.0;
    if let Some(v) = value {
        p.galley(pos2(x, cy - v.size().y / 2.0), v, TEXT);
    }
    resp.clicked()
}

/// How wide the Spend pill is for this figure.
pub fn pill_width(ui: &egui::Ui, today: Option<(f64, bool)>) -> f32 {
    let p = ui.painter();
    let l = p
        .layout_no_wrap("Spend".into(), theme::regular(12.5), TEXT)
        .size()
        .x;
    let v = today.map_or(0.0, |(t, _)| {
        p.layout_no_wrap(money(t), theme::mono(11.5), TEXT).size().x + 6.0
    });
    l + v + 28.0
}
