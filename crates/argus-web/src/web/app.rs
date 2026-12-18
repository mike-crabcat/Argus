//! The app: top bar, a grid of camera tiles, live or replay; in replay a
//! timeline with play/pause and seek. Double-click a live tile for its main
//! stream full window.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};
use eframe::egui_wgpu::RenderState;

use super::alerts::{AlertAction, Alerts};
use super::family::Family;
use super::fridge::{Fridge, FridgeAction};
use super::garage::Garage;
use super::lists::ListsPanel;
use super::phones::Phones;
use super::plan::{MapAction, PlanView};
use super::plans::Plans;
use super::replay::Replay;
use super::search::{Search, SearchAction};
use super::signin::CodeSignIn;
use super::spend::Spend;
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::tile::{Status, Tile};
use super::zigbee::Zigbee;
use super::{
    UNAUTHORIZED, get_text, now_ms, now_us, page_token, store_token, stored_token,
    strip_token_from_url,
};
use crate::{Camera, CameraList, layout};

const GAP: f32 = 8.0;
const RECONNECT_MS: f64 = 2000.0;
/// The fridge goes back to the Today screen after this long untouched, ms.
const FRIDGE_IDLE_MS: f64 = 3.0 * 60_000.0;
/// How much history the replay timeline shows.
const TIMELINE_MS: f64 = 3_600_000.0;
const TIMELINE_H: f32 = 64.0;

enum Cameras {
    Loading,
    Loaded(Vec<Camera>),
    /// The server wants a token; the message says why we're asking again.
    NeedToken(Option<String>),
    Failed(String),
}

/// Recorded spans for the timeline (union over cameras), ms since epoch.
#[derive(Default)]
struct Spans {
    spans: Vec<(f64, f64)>,
    fetched_ms: f64,
}

/// What one tile shows, whatever the source.
struct TileInfo {
    camera: String,
    texture: Option<(egui::TextureId, (u32, u32))>,
    message: Option<String>,
    dot: Option<Color32>,
    stats: Option<String>,
}

pub struct App {
    token: Option<String>,
    /// What's typed in the token prompt.
    token_input: String,
    cameras: Rc<RefCell<Cameras>>,
    tiles: Vec<Tile>,
    replay: Option<Replay>,
    spans: Rc<RefCell<Spans>>,
    /// Where each tile was drawn last frame, in CSS pixels (for stats).
    tile_rects: Vec<(usize, Rect)>,
    /// Index of the camera shown full window (on its main stream).
    focus: Option<usize>,
    show_stats: bool,
    backend: String,
    last_stats_ms: f64,
    /// Pointer position over the timeline, as a time (ms), for the hint.
    hover_ms: Option<f64>,
    /// The timeline bar's rect and time range, [x, y, w, h, t0, t1], for
    /// scripts that want to click a time.
    timeline_rect_cache: Option<[f64; 6]>,
    /// The floor plan, while the Map is shown.
    map: Option<PlanView>,
    /// Event search: the box and its results panel.
    search: Search,
    /// Notifications, rules and the brief.
    alerts: Alerts,
    /// Opened from a notification: replay this camera from this time.
    open_at: Option<(f64, String)>,
    /// Top bar buttons drawn last frame, for scripts.
    bar_buttons: Vec<(String, [f32; 4])>,
    /// Phones added by QR code (admin only).
    phones: Phones,
    /// Whether `phones` knows our role for the current sign-in.
    phones_loaded: bool,
    /// Argus's Zigbee network: pairing and devices (admin only).
    zigbee: Zigbee,
    /// What the model costs, per day (admin only).
    spend: Spend,
    /// Opened from a spend notification: show the Spend panel once
    /// signed in.
    open_spend: bool,
    /// The garage door (any signed-in device), and its camera while the
    /// panel is open.
    garage: Garage,
    garage_tile: Option<Tile>,
    /// Opened from a garage notification: show the panel once signed in.
    open_garage: bool,
    /// Signed out: the code another device approves to sign this one in.
    code_signin: CodeSignIn,
    /// The Today screen, and whether it's showing instead of the cameras.
    fridge: Fridge,
    today: bool,
    /// This device is the fridge tablet: Today is home, the bar hides.
    fridge_device: bool,
    /// Whether we've looked at what kind of device this is since signing in.
    kind_checked: bool,
    /// The doorbell camera, live, while a visitor shows.
    visitor_tile: Option<Tile>,
    /// When the screen was last touched (page ms), for the fridge's
    /// return to Today.
    last_touch_ms: f64,
    /// People, devices, place, night, doorbell (admin only).
    family: Family,
    /// The family's week from Google Calendar (from Today).
    plans: Plans,
    /// The calendar changes the Today card has caught up with.
    plans_seen: u64,
    /// The shopping list, other lists and reminders (from Today).
    lists: ListsPanel,
    lists_seen: u64,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        super::set_status("");
        // A token in the address is remembered in this browser and taken
        // out of the URL; otherwise use the one remembered earlier.
        let token = match page_token() {
            Some(t) => {
                store_token(Some(&t));
                strip_token_from_url();
                Some(t)
            }
            None => stored_token(),
        };
        // Notification links: ?t=MS&camera=NAME (replay), ?brief=1 or
        // ?spend=1.
        let (open_at, show_brief, open_spend, open_garage) = link_params();
        let today = web_sys::window()
            .and_then(|w| w.location().search().ok())
            .is_some_and(|q| q.contains("today"));
        let cameras = Rc::new(RefCell::new(Cameras::Loading));
        fetch_cameras(&cameras, token.clone(), &cc.egui_ctx);
        let backend = cc
            .wgpu_render_state
            .as_ref()
            .map(|rs| match rs.adapter.get_info().backend {
                eframe::wgpu::Backend::BrowserWebGpu => "WebGPU".to_string(),
                eframe::wgpu::Backend::Gl => "WebGL2".to_string(),
                b => format!("{b:?}"),
            })
            .unwrap_or_else(|| "no GPU".into());
        Self {
            token,
            token_input: String::new(),
            cameras,
            tiles: Vec::new(),
            replay: None,
            spans: Rc::new(RefCell::new(Spans::default())),
            tile_rects: Vec::new(),
            focus: None,
            show_stats: true,
            backend,
            last_stats_ms: 0.0,
            hover_ms: None,
            timeline_rect_cache: None,
            map: None,
            search: Search::default(),
            alerts: Alerts::opened(show_brief),
            open_at,
            bar_buttons: Vec::new(),
            phones: Phones::default(),
            phones_loaded: false,
            zigbee: Zigbee::default(),
            spend: Spend::default(),
            open_spend,
            garage: Garage::default(),
            garage_tile: None,
            open_garage,
            code_signin: CodeSignIn::default(),
            fridge: Fridge::default(),
            today,
            fridge_device: false,
            kind_checked: false,
            visitor_tile: None,
            last_touch_ms: 0.0,
            family: Family::default(),
            plans: Plans::default(),
            plans_seen: 0,
            lists: ListsPanel::default(),
            lists_seen: 0,
        }
    }

    fn camera_names(&self) -> Vec<String> {
        match &*self.cameras.borrow() {
            Cameras::Loaded(c) => c.iter().map(|c| c.name.clone()).collect(),
            _ => Vec::new(),
        }
    }

    /// Opens live tiles once the camera list is in, and reopens failed ones.
    fn connect(&mut self, ctx: &egui::Context, rs: &RenderState) {
        if self.replay.is_some() || self.map.is_some() {
            return;
        }
        // Today shows no camera grid: no streams meanwhile.
        if self.today {
            for t in self.tiles.iter_mut() {
                t.release(rs);
            }
            self.tiles.clear();
            return;
        }
        let cams = match &*self.cameras.borrow() {
            Cameras::Loaded(c) => c.clone(),
            _ => return,
        };
        if self.tiles.is_empty() {
            for cam in &cams {
                let stream = cam.grid_stream().unwrap_or("sub");
                self.tiles
                    .push(Tile::open(ctx, &cam.name, stream, self.token.as_deref()));
            }
        }
        let now = now_ms();
        for (i, cam) in cams.iter().enumerate() {
            let want = if self.focus == Some(i) {
                cam.focus_stream()
            } else {
                cam.grid_stream()
            }
            .unwrap_or("sub");
            let t = &mut self.tiles[i];
            let stale = t.stream != want || (t.failed() && now - t.opened_ms > RECONNECT_MS);
            if stale {
                t.release(rs);
                *t = Tile::open(ctx, &cam.name, want, self.token.as_deref());
            }
        }
    }

    /// Shows camera `f` full window on its main stream (live or replay), or
    /// goes back to the grid.
    fn set_focus(&mut self, f: Option<usize>) {
        if let Some(r) = &mut self.replay {
            if let Some(old) = self.focus.filter(|o| Some(*o) != f) {
                r.set_stream(old, "sub");
            }
            if let Some(new) = f {
                r.set_stream(new, "main");
            }
        }
        self.focus = f;
    }

    /// Forgets the token in this browser and closes every stream.
    fn sign_out(&mut self, rs: &RenderState) {
        store_token(None);
        self.token = None;
        self.token_input.clear();
        self.stop_replay(rs);
        for t in self.tiles.iter_mut() {
            t.release(rs);
        }
        self.tiles.clear();
        self.focus = None;
        self.phones.forget();
        self.zigbee.forget();
        self.spend.forget();
        self.garage.forget();
        if let Some(mut t) = self.garage_tile.take() {
            t.release(rs);
        }
        self.fridge.stop();
        self.family.close();
        self.plans.close();
        self.lists.close();
        if let Some(mut t) = self.visitor_tile.take() {
            t.release(rs);
        }
        self.fridge_device = false;
        self.kind_checked = false;
        self.map = None;
        self.phones_loaded = false;
        *self.cameras.borrow_mut() = Cameras::NeedToken(None);
    }

    /// Signed out: a code to approve from a signed-in device, and below it
    /// a field for the access token. Centred, in the app's own style.
    fn token_prompt(&mut self, ui: &mut egui::Ui, area: Rect, error: Option<String>) {
        self.code_signin.ensure(ui.ctx());
        let w = 360.0f32.min(area.width() - 16.0);
        let card = Rect::from_center_size(area.center(), vec2(w, 300.0));
        let p = ui.painter().clone();
        p.rect_filled(card, CornerRadius::same(theme::TILE_RADIUS), SURFACE);
        p.rect_stroke(
            card,
            CornerRadius::same(theme::TILE_RADIUS),
            Stroke::new(1.0, LINE),
            StrokeKind::Inside,
        );
        let x = card.left() + 24.0;
        let inner = card.width() - 48.0;
        p.text(
            pos2(x, card.top() + 30.0),
            Align2::LEFT_CENTER,
            "Sign in",
            theme::semibold(17.0),
            TEXT,
        );
        let how = p.layout(
            "On a computer signed in to Argus, open Phones and enter this code.".to_owned(),
            theme::regular(12.5),
            TEXT_2,
            inner,
        );
        p.galley(pos2(x, card.top() + 50.0), how, TEXT_2);
        // The code, big enough to read across a desk.
        let code_box = Rect::from_min_size(pos2(x, card.top() + 94.0), vec2(inner, 64.0));
        p.rect_filled(code_box, CornerRadius::same(8), BG);
        p.rect_stroke(
            code_box,
            CornerRadius::same(8),
            Stroke::new(1.0, LINE),
            StrokeKind::Inside,
        );
        let now = now_ms();
        let (code, status, status_color) = match (self.code_signin.code(), self.code_signin.error())
        {
            (_, Some(e)) => ("····-····".to_owned(), e, ALERT),
            (Some((code, expires)), None) => (
                code,
                format!(
                    "Waiting for approval · new code in {}",
                    crate::time_left(now, expires)
                ),
                TEXT_3,
            ),
            (None, None) => ("····-····".to_owned(), "Getting a code…".to_owned(), TEXT_3),
        };
        p.text(
            code_box.center(),
            Align2::CENTER_CENTER,
            &code,
            theme::mono(30.0),
            TEXT,
        );
        p.text(
            pos2(code_box.center().x, code_box.bottom() + 18.0),
            Align2::CENTER_CENTER,
            status,
            theme::regular(12.0),
            status_color,
        );
        let rule_y = card.top() + 200.0;
        p.hline(
            card.left() + 24.0..=card.right() - 24.0,
            rule_y,
            Stroke::new(1.0, LINE),
        );
        let (msg, color) = match &error {
            Some(e) => (e.as_str(), ALERT),
            None => ("Or paste the access token", TEXT_3),
        };
        p.text(
            pos2(x, rule_y + 22.0),
            Align2::LEFT_CENTER,
            msg,
            theme::regular(12.0),
            color,
        );
        let button_w = 80.0;
        let field = Rect::from_min_size(pos2(x, rule_y + 40.0), vec2(inner - button_w - 8.0, 36.0));
        let edit = ui.put(
            field,
            egui::TextEdit::singleline(&mut self.token_input)
                .password(true)
                .hint_text("Access token")
                .font(theme::mono(13.5))
                .margin(vec2(14.0, 9.0))
                .desired_width(field.width()),
        );
        // On a computer, type straight away; on a phone, don't pop up
        // the keyboard over the code.
        if area.width() >= 600.0 && !edit.has_focus() && self.token_input.is_empty() {
            edit.request_focus();
        }
        let button =
            Rect::from_min_size(pos2(field.right() + 8.0, field.top()), vec2(button_w, 36.0));
        let resp = ui.interact(button, ui.scope_id().with("open"), Sense::click());
        let ready = !self.token_input.trim().is_empty();
        p.rect_filled(
            button,
            CornerRadius::same(theme::PILL_RADIUS),
            if ready && resp.hovered() {
                ACCENT
            } else {
                SURFACE
            },
        );
        p.rect_stroke(
            button,
            CornerRadius::same(theme::PILL_RADIUS),
            Stroke::new(1.0, if ready { ACCENT } else { LINE }),
            StrokeKind::Inside,
        );
        p.text(
            button.center(),
            Align2::CENTER_CENTER,
            "Open",
            theme::regular(13.5),
            if ready && resp.hovered() {
                BG
            } else if ready {
                TEXT
            } else {
                TEXT_3
            },
        );
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ready && (resp.clicked() || enter) {
            let token = self.token_input.trim().to_owned();
            self.token_input.clear();
            self.token = Some(token.clone());
            self.phones_loaded = false;
            fetch_cameras(&self.cameras, Some(token), ui.ctx());
        }
    }

    fn start_replay(&mut self, ctx: &egui::Context, rs: &RenderState, t_ms: f64) {
        for t in self.tiles.iter_mut() {
            t.release(rs);
        }
        self.tiles.clear();
        self.focus = None;
        let names = self.camera_names();
        self.replay = Some(Replay::open(
            ctx,
            &names,
            "sub",
            t_ms as i64,
            self.token.as_deref(),
        ));
        self.fetch_spans(ctx);
    }

    /// Shows the floor plan instead of the grid; video stops meanwhile.
    fn start_map(&mut self, ctx: &egui::Context, rs: &RenderState) {
        self.stop_replay(rs);
        for t in self.tiles.iter_mut() {
            t.release(rs);
        }
        self.tiles.clear();
        self.focus = None;
        self.map = Some(PlanView::new(self.token.clone(), ctx));
    }

    fn stop_replay(&mut self, rs: &RenderState) {
        if let Some(mut r) = self.replay.take() {
            r.release(rs);
        }
    }

    fn fetch_spans(&self, ctx: &egui::Context) {
        let now = now_us() as f64 / 1000.0;
        let from = (now - TIMELINE_MS) as i64;
        let path = format!("/api/recordings?stream=sub&from={from}");
        let (spans, token, ctx) = (self.spans.clone(), self.token.clone(), ctx.clone());
        spans.borrow_mut().fetched_ms = now_ms();
        wasm_bindgen_futures::spawn_local(async move {
            let Ok(body) = get_text(&path, token.as_deref()).await else {
                return;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
                return;
            };
            let mut all: Vec<(f64, f64)> = v["cameras"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|c| c["spans"].as_array().cloned().unwrap_or_default())
                .filter_map(|s| Some((s[0].as_f64()?, s[1].as_f64()?)))
                .collect();
            all.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            let mut merged: Vec<(f64, f64)> = Vec::new();
            for (a, b) in all {
                match merged.last_mut() {
                    Some(last) if a <= last.1 + 2000.0 => last.1 = last.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            spans.borrow_mut().spans = merged;
            ctx.request_repaint();
        });
    }

    /// Publishes per-tile numbers on `window.argusStats` (for tests and
    /// curious users) twice a second.
    fn publish_stats(&mut self) {
        let now = now_ms();
        if now - self.last_stats_ms < 500.0 {
            return;
        }
        self.last_stats_ms = now;
        let rects = self.tile_rects.clone();
        let rect_of = |i: usize| {
            rects
                .iter()
                .find(|(j, _)| *j == i)
                .map(|(_, r)| [r.min.x, r.min.y, r.width(), r.height()])
        };
        let tiles: Vec<_> = self
            .tiles
            .iter_mut()
            .enumerate()
            .map(|(i, t)| {
                let (decoded, received) = (t.decoded_fps(), t.received_fps());
                let v = t.view();
                serde_json::json!({
                    "camera": t.camera,
                    "stream": t.stream,
                    "status": format!("{:?}", v.status),
                    "codec": v.codec,
                    "size": v.texture.map(|(_, s)| [s.0, s.1]),
                    "received_fps": received,
                    "decoded_fps": decoded,
                    "shown_fps": v.fps,
                    "latency_ms": v.latency_ms,
                    "age_ms": v.age_ms,
                    "dropped": v.dropped,
                    "rect": rect_of(i),
                })
            })
            .collect();
        let focus = self
            .focus
            .and_then(|i| self.tiles.get(i))
            .map(|t| t.camera.clone());
        let replay = self.replay.as_ref().map(|r| {
            let mut s = r.stats();
            let n = s["cameras"].as_array().map_or(0, |c| c.len());
            s["rects"] = (0..n).map(rect_of).collect::<Vec<_>>().into();
            s
        });
        let json = serde_json::json!({
            "backend": self.backend,
            "mode": if self.today {
                "today"
            } else if self.replay.is_some() {
                "replay"
            } else if self.map.is_some() {
                "map"
            } else {
                "live"
            },
            "plan": self.map.as_ref().map(|m| m.stats()),
            "search": self.search.stats(),
            "alerts": self.alerts.stats(),
            "bar": self.bar_buttons,
            "pair_code": self.code_signin.code().map(|c| c.0),
            "auth": match &*self.cameras.borrow() {
                Cameras::NeedToken(_) => "token needed",
                Cameras::Loaded(_) => "ok",
                Cameras::Loading => "loading",
                Cameras::Failed(_) => "failed",
            },
            "focus": focus,
            "tiles": tiles,
            "replay": replay,
            "timeline": self.timeline_rect_cache,
            "phones": {
                "role": self.phones.role(),
                "open": self.phones.open,
                "count": self.phones.count(),
                "qr": self.phones.showing_qr(),
                "qr_rect": self.phones.qr_rect.map(|r| [r.min.x, r.min.y, r.width(), r.height()]),
                "buttons": super::phones::buttons(),
            },
            "zigbee": self.zigbee.stats(),
            "spend": self.spend.stats(),
            "garage": self.garage.stats(),
            "today": self.today,
            "fridge_device": self.fridge_device,
            "fridge": self.fridge.stats(),
            "fridge_buttons": super::fridge::buttons(),
            "family_open": self.family.is_open(),
            "family_buttons": super::family::buttons(),
            "plans": self.plans.stats(),
            "plans_buttons": super::plans::buttons(),
            "lists": self.lists.stats(),
            "lists_buttons": super::lists::buttons(),
        })
        .to_string();
        if let Some(w) = web_sys::window() {
            let _ = js_sys::Reflect::set(&w, &"argusStats".into(), &json.into());
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, rs: &RenderState) {
        let n = self.camera_names().len();
        let live = self
            .tiles
            .iter_mut()
            .map(|t| t.view().live)
            .filter(|l| *l)
            .count();
        let bar = ui.max_rect();
        let p = ui.painter().clone();
        p.hline(bar.x_range(), bar.bottom() - 0.5, Stroke::new(1.0, LINE));
        let cy = bar.center().y;
        // Phones: the title, the Stats pill and some width give way.
        let narrow = bar.width() < 480.0;
        self.bar_buttons.clear();
        let title = if narrow {
            Rect::from_min_size(pos2(bar.left() + 8.0, cy), vec2(0.0, 0.0))
        } else {
            let name = p.text(
                pos2(bar.left() + 16.0, cy),
                Align2::LEFT_CENTER,
                "Argus",
                theme::semibold(17.0),
                TEXT,
            );
            // The build, so you can tell when an update has landed.
            match self.phones.build_label() {
                Some((label, tip)) => {
                    let tag = p.text(
                        pos2(name.right() + 10.0, cy + 1.0),
                        Align2::LEFT_CENTER,
                        label,
                        theme::mono(11.0),
                        TEXT_3,
                    );
                    let both = name.union(tag);
                    ui.interact(both, ui.scope_id().with("build"), Sense::hover())
                        .on_hover_text(tip);
                    both
                }
                None => name,
            }
        };

        // Right side, right to left: Live | Replay switch, Stats, backend.
        let pill = |x_right: f32, w: f32| {
            Rect::from_center_size(pos2(x_right - w / 2.0, cy), vec2(w, 26.0))
        };
        // TODAY, the fridge screen, comes first.
        let with_today = true;
        let seg = pill(bar.right() - 12.0, if narrow { 240.0 } else { 288.0 });
        let (today_r, seg3) = if with_today {
            let (a, b) = seg.split_left_right_at_fraction(0.25);
            (Some(a), b)
        } else {
            (None, seg)
        };
        let (live_r, rest) = seg3.split_left_right_at_fraction(1.0 / 3.0);
        let (replay_r, map_r) = rest.split_left_right_at_fraction(0.5);
        let in_today = self.today;
        let in_replay = self.replay.is_some() && !in_today;
        let in_map = self.map.is_some() && !in_today;
        p.rect_filled(seg, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
        p.rect_stroke(
            seg,
            CornerRadius::same(theme::PILL_RADIUS),
            Stroke::new(1.0, LINE),
            StrokeKind::Inside,
        );
        let active = match today_r {
            Some(t) if in_today => t,
            _ if in_replay => replay_r,
            _ if in_map => map_r,
            _ => live_r,
        };
        p.rect_stroke(
            active.shrink(2.0),
            CornerRadius::same(theme::PILL_RADIUS),
            Stroke::new(1.0, ACCENT),
            StrokeKind::Inside,
        );
        let elsewhere = in_replay || in_map || in_today;
        let on = live > 0 && !elsewhere;
        p.circle_filled(
            pos2(live_r.left() + 17.0, cy),
            3.5,
            if on { ALERT } else { TEXT_3 },
        );
        p.text(
            pos2(live_r.left() + 27.0, cy),
            Align2::LEFT_CENTER,
            "LIVE",
            theme::mono(11.0),
            if elsewhere { TEXT_2 } else { TEXT },
        );
        if let Some(tr) = today_r {
            p.text(
                tr.center(),
                Align2::CENTER_CENTER,
                "TODAY",
                theme::mono(11.0),
                if in_today { TEXT } else { TEXT_2 },
            );
        }
        p.text(
            replay_r.center(),
            Align2::CENTER_CENTER,
            "REPLAY",
            theme::mono(11.0),
            if in_replay { TEXT } else { TEXT_2 },
        );
        p.text(
            map_r.center(),
            Align2::CENTER_CENTER,
            "MAP",
            theme::mono(11.0),
            if in_map { TEXT } else { TEXT_2 },
        );
        let id = ui.scope_id();
        if let Some(tr) = today_r
            && ui.interact(tr, id.with("today"), Sense::click()).clicked()
            && !in_today
        {
            self.stop_replay(rs);
            self.map = None;
            self.today = true;
        }
        if ui
            .interact(live_r, id.with("live"), Sense::click())
            .clicked()
            && (in_replay || in_map || in_today)
        {
            self.stop_replay(rs);
            self.map = None;
            self.today = false;
        }
        if ui
            .interact(replay_r, id.with("replay"), Sense::click())
            .clicked()
            && !in_replay
        {
            self.map = None;
            self.today = false;
            let t = now_us() as f64 / 1000.0 - 60_000.0;
            self.start_replay(ui.ctx(), rs, t);
        }
        if ui.interact(map_r, id.with("map"), Sense::click()).clicked() && !in_map {
            self.today = false;
            self.start_map(ui.ctx(), rs);
        }

        for (k, r) in [("live", live_r), ("replay", replay_r), ("map", map_r)] {
            self.bar_buttons
                .push((k.into(), [r.min.x, r.min.y, r.width(), r.height()]));
        }
        if let Some(r) = today_r {
            self.bar_buttons
                .push(("today".into(), [r.min.x, r.min.y, r.width(), r.height()]));
        }
        let stats_r = if narrow {
            Rect::from_min_size(pos2(seg.left(), cy), vec2(0.0, 0.0))
        } else {
            let stats_r = pill(seg.left() - 8.0, 64.0);
            {
                let resp = ui.interact(stats_r, id.with("stats"), Sense::click());
                if resp.clicked() {
                    self.show_stats = !self.show_stats;
                }
                p.rect_filled(stats_r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
                let border = if self.show_stats || resp.hovered() {
                    ACCENT
                } else {
                    LINE
                };
                p.rect_stroke(
                    stats_r,
                    CornerRadius::same(theme::PILL_RADIUS),
                    Stroke::new(1.0, border),
                    StrokeKind::Inside,
                );
                p.text(
                    stats_r.center(),
                    Align2::CENTER_CENTER,
                    "Stats",
                    theme::regular(12.5),
                    if self.show_stats { TEXT } else { TEXT_2 },
                );
            }
            stats_r
        };
        let mut left = stats_r.left();
        let loaded = matches!(*self.cameras.borrow(), Cameras::Loaded(_));
        let wide = bar.width() >= 900.0;
        // Narrow screens: a Search pill opens the search panel.
        if loaded && !wide {
            let sr = pill(left - 8.0, 62.0);
            self.bar_buttons.push((
                "search".into(),
                [sr.min.x, sr.min.y, sr.width(), sr.height()],
            ));
            let resp = ui.interact(sr, id.with("search"), Sense::click());
            if resp.clicked() {
                self.garage.close();
                self.search.show();
            }
            p.rect_filled(sr, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
            p.rect_stroke(
                sr,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(
                    1.0,
                    if resp.hovered() || self.search.open {
                        ACCENT
                    } else {
                        LINE
                    },
                ),
                StrokeKind::Inside,
            );
            p.text(
                sr.center(),
                Align2::CENTER_CENTER,
                "Search",
                theme::regular(12.5),
                TEXT_2,
            );
            left = sr.left();
        }
        // Garage (any device, when a door is set up): its state; opens the
        // panel. Compact (just the door) on phones.
        if loaded && let Some(state) = self.garage.pill() {
            let compact = narrow;
            let w = super::garage::pill_width(ui, &state, compact);
            let gr = pill(left - 8.0, w);
            self.bar_buttons.push((
                "garage".into(),
                [gr.min.x, gr.min.y, gr.width(), gr.height()],
            ));
            let open = self.garage.is_open();
            if super::garage::bar_pill(ui, gr, id.with("garage"), open, &state, compact) {
                if open {
                    self.garage.close();
                } else {
                    self.search.open = false;
                    self.alerts.open = false;
                    self.zigbee.close();
                    self.spend.close();
                    self.garage.show();
                }
            }
            left = gr.left();
        }
        // Spend (admin only, with a model): today's cost; opens the panel.
        if self.phones.is_admin() && self.spend.available() && loaded {
            let today = self.spend.today();
            let w = super::spend::pill_width(ui, today);
            if left - w - 8.0 > title.right() + 8.0 {
                let sr = pill(left - 8.0, w);
                self.bar_buttons.push((
                    "spend".into(),
                    [sr.min.x, sr.min.y, sr.width(), sr.height()],
                ));
                let open = self.spend.is_open();
                if super::spend::bar_pill(ui, sr, id.with("spend"), open, today) {
                    if open {
                        self.spend.close();
                    } else {
                        self.search.open = false;
                        self.alerts.open = false;
                        self.zigbee.close();
                        self.garage.close();
                        self.spend.show(self.token.clone(), ui.ctx());
                    }
                }
                left = sr.left();
            }
        }
        // Alerts: notifications, rules and the daily brief.
        if loaded {
            let ar = pill(left - 8.0, 60.0);
            self.bar_buttons.push((
                "alerts".into(),
                [ar.min.x, ar.min.y, ar.width(), ar.height()],
            ));
            let resp = ui.interact(ar, id.with("alerts"), Sense::click());
            if resp.clicked() {
                if self.alerts.open {
                    self.alerts.open = false;
                } else {
                    self.search.open = false;
                    self.zigbee.close();
                    self.spend.close();
                    self.garage.close();
                    self.alerts.show(self.token.clone(), ui.ctx());
                }
            }
            p.rect_filled(ar, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
            p.rect_stroke(
                ar,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(
                    1.0,
                    if resp.hovered() || self.alerts.open {
                        ACCENT
                    } else {
                        LINE
                    },
                ),
                StrokeKind::Inside,
            );
            p.text(
                ar.center(),
                Align2::CENTER_CENTER,
                "Alerts",
                theme::regular(12.5),
                TEXT_2,
            );
            left = ar.left();
        }
        // Phones (admin only): add a phone by QR code, or revoke one.
        if self.phones.is_admin()
            && matches!(*self.cameras.borrow(), Cameras::Loaded(_))
            && left - 88.0 > title.right() + 8.0
        {
            let phones_r = pill(left - 8.0, 72.0);
            self.bar_buttons.push((
                "phones".into(),
                [
                    phones_r.min.x,
                    phones_r.min.y,
                    phones_r.width(),
                    phones_r.height(),
                ],
            ));
            let resp = ui.interact(phones_r, id.with("phones"), Sense::click());
            if resp.clicked() {
                self.phones.show(self.token.clone(), ui.ctx());
            }
            p.rect_filled(phones_r, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
            p.rect_stroke(
                phones_r,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            p.text(
                phones_r.center(),
                Align2::CENTER_CENTER,
                "Phones",
                theme::regular(12.5),
                if resp.hovered() { TEXT } else { TEXT_2 },
            );
            left = phones_r.left();
        }
        // Zigbee (admin only, when the server has it): pairing and devices.
        if self.phones.is_admin()
            && self.zigbee.available()
            && loaded
            && left - 82.0 > title.right() + 8.0
        {
            let zr = pill(left - 8.0, if self.zigbee.pairing() { 82.0 } else { 70.0 });
            self.bar_buttons.push((
                "zigbee".into(),
                [zr.min.x, zr.min.y, zr.width(), zr.height()],
            ));
            let open = self.zigbee.is_open();
            if super::zigbee::bar_pill(ui, zr, id.with("zigbee"), open, self.zigbee.pairing()) {
                if open {
                    self.zigbee.close();
                } else {
                    self.search.open = false;
                    self.alerts.open = false;
                    self.spend.close();
                    self.garage.close();
                    self.zigbee.show(self.token.clone(), ui.ctx());
                }
            }
            left = zr.left();
        }
        // On narrow screens (phones) the less useful labels give way.
        let min_x = title.right() + 12.0;
        let g = p.layout_no_wrap(self.backend.clone(), theme::mono(11.0), TEXT_3);
        let backend = if left - 12.0 - g.size().x > min_x + 120.0 {
            p.text(
                pos2(left - 12.0, cy),
                Align2::RIGHT_CENTER,
                &self.backend,
                theme::mono(11.0),
                TEXT_3,
            )
        } else {
            Rect::from_min_max(pos2(left - 4.0, cy), pos2(left - 4.0, cy))
        };
        let mut left_used = backend.left();
        // Sign out: forget the token in this browser.
        if self.token.is_some() && matches!(*self.cameras.borrow(), Cameras::Loaded(_)) {
            let g = p.layout_no_wrap("Sign out".into(), theme::regular(12.5), TEXT_2);
            let r = Rect::from_min_size(
                pos2(backend.left() - 16.0 - g.size().x, cy - g.size().y / 2.0),
                g.size(),
            );
            if r.left() >= min_x {
                let resp = ui.interact(r.expand(4.0), id.with("signout"), Sense::click());
                let color = if resp.hovered() { TEXT } else { TEXT_2 };
                p.galley(r.min, g, color);
                if resp.clicked() {
                    self.sign_out(rs);
                    return;
                }
                left_used = r.left();
            }
        }
        // Wide screens: the search box, after the title and count.
        if loaded && wide {
            let x = title.right() + 130.0;
            let w = (left_used - 24.0 - x).min(340.0);
            if w >= 180.0 {
                let r = Rect::from_min_size(pos2(x, cy - 14.0), vec2(w, 28.0));
                let edit = ui.put(
                    r,
                    egui::TextEdit::singleline(&mut self.search.query)
                        .hint_text("Search events…")
                        .margin(vec2(12.0, 6.0))
                        .desired_width(w),
                );
                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let token = self.token.clone();
                    self.search.run(token, ui.ctx());
                }
                left_used = left_used.min(x + w + 400.0);
            }
        }
        // The camera count, if there's room left.
        let what = match &*self.cameras.borrow() {
            Cameras::Loading => "loading cameras…".to_string(),
            Cameras::Loaded(_) => format!("{n} cameras"),
            Cameras::Failed(_) => "no cameras".to_string(),
            Cameras::NeedToken(_) => "signed out".to_string(),
        };
        let g = p.layout_no_wrap(what, theme::regular(13.5), TEXT_2);
        if title.right() + 14.0 + g.size().x + 12.0 < left_used {
            p.galley(pos2(title.right() + 14.0, cy - g.size().y / 2.0), g, TEXT_2);
        }
    }

    fn tile_info(&mut self, i: usize) -> TileInfo {
        let show_stats = self.show_stats;
        if let Some(r) = &self.replay {
            let v = r.view(i);
            let message = if v.texture.is_some() {
                None
            } else if let Some(e) = r.error() {
                Some(e)
            } else {
                Some("Loading…".into())
            };
            let stats = (show_stats && !v.waiting)
                .then(|| v.behind_ms.map(|b| format!("{:+.0} ms", -b)))
                .flatten();
            return TileInfo {
                camera: v.camera,
                texture: v.texture,
                message,
                dot: None,
                stats,
            };
        }
        let focused = self.focus == Some(i);
        let t = &mut self.tiles[i];
        let v = t.view();
        let message = match (&v.texture, &v.status) {
            (Some(_), _) => None,
            (None, Status::Error(e)) => Some(e.clone()),
            (None, _) => Some("Connecting…".into()),
        };
        let stats = show_stats.then(|| {
            let lat = v.latency_ms.map_or("–".into(), |l| format!("{l:.0} ms"));
            let s = format!("{:.0} fps · {lat}", v.fps);
            match (focused, v.texture) {
                (true, Some((_, (w, h)))) => format!("{} {w}×{h} · {s}", t.stream),
                _ => s,
            }
        });
        TileInfo {
            camera: t.camera.clone(),
            texture: v.texture,
            message,
            dot: Some(if v.live { ALERT } else { TEXT_3 }),
            stats,
        }
    }

    fn draw_tile(&mut self, ui: &mut egui::Ui, i: usize, rect: Rect) {
        let hovered = ui.rect_contains_pointer(rect);
        let info = self.tile_info(i);
        let p = ui.painter_at(rect);
        let radius = CornerRadius::same(theme::TILE_RADIUS);
        p.rect_filled(rect, radius, SURFACE);
        if let Some((tex, (w, h))) = info.texture {
            let (x, y, fw, fh) = layout::fit(rect.width(), rect.height(), w as f32 / h as f32);
            let r = Rect::from_min_size(rect.min + vec2(x, y), vec2(fw, fh));
            egui::Image::new((tex, r.size()))
                .corner_radius(radius)
                .paint_at(ui, r);
        }
        if let Some(msg) = info.message {
            p.text(
                rect.center(),
                Align2::CENTER_CENTER,
                msg,
                theme::regular(12.5),
                TEXT_3,
            );
        }
        if hovered && self.replay.is_none() {
            p.rect_stroke(rect, radius, Stroke::new(1.5, ACCENT), StrokeKind::Inside);
        }
        // Name chip, top left.
        let name_galley = p.layout_no_wrap(info.camera, theme::semibold(13.5), TEXT);
        let chip = Rect::from_min_size(
            rect.min + vec2(8.0, 8.0),
            name_galley.size() + vec2(16.0, 8.0),
        );
        p.rect_filled(
            chip,
            CornerRadius::same(theme::PILL_RADIUS),
            BG.gamma_multiply(0.85),
        );
        p.galley(chip.min + vec2(8.0, 4.0), name_galley, TEXT);
        // Live dot, top right.
        let right = if let Some(dot) = info.dot {
            p.circle_filled(pos2(rect.right() - 16.0, rect.top() + 16.0), 4.0, dot);
            rect.right() - 30.0
        } else {
            rect.right() - 10.0
        };
        // Stats, top right (cameras print their own text at the bottom).
        if let Some(s) = info.stats {
            let g = p.layout_no_wrap(s, theme::mono(11.0), TEXT_2);
            let size = g.size() + vec2(12.0, 6.0);
            let r =
                Rect::from_min_size(pos2(right - size.x, rect.top() + 16.0 - size.y / 2.0), size);
            if r.left() < chip.right() + 6.0 {
                return; // a narrow tile: the name matters more
            }
            p.rect_filled(
                r,
                CornerRadius::same(theme::PILL_RADIUS),
                BG.gamma_multiply(0.85),
            );
            p.galley(r.min + vec2(6.0, 3.0), g, TEXT_2);
        }
    }

    /// Play/pause, ±10 s, the time, and a bar of the last hour with the
    /// recorded spans and the playhead. Click the bar to seek.
    fn timeline(&mut self, ui: &mut egui::Ui) {
        let Some((pos, playing)) = self.replay.as_ref().map(|r| (r.position_ms(), r.playing()))
        else {
            return;
        };
        let area = ui.max_rect();
        let p = ui.painter().clone();
        p.hline(area.x_range(), area.top() + 0.5, Stroke::new(1.0, LINE));
        let cy = area.center().y;
        let id = ui.scope_id();

        // Play / pause.
        let play = Rect::from_center_size(pos2(area.left() + 32.0, cy), vec2(32.0, 32.0));
        let resp = ui.interact(play, id.with("play"), Sense::click());
        p.circle_filled(play.center(), 16.0, SURFACE);
        p.circle_stroke(
            play.center(),
            16.0,
            Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
        );
        if playing {
            for dx in [-4.0, 4.0] {
                p.rect_filled(
                    Rect::from_center_size(play.center() + vec2(dx, 0.0), vec2(3.0, 12.0)),
                    CornerRadius::same(1),
                    TEXT,
                );
            }
        } else {
            let c = play.center();
            p.add(egui::Shape::convex_polygon(
                vec![
                    c + vec2(-4.0, -7.0),
                    c + vec2(7.0, 0.0),
                    c + vec2(-4.0, 7.0),
                ],
                TEXT,
                Stroke::NONE,
            ));
        }
        let toggle = resp.clicked() || ui.input(|i| i.key_pressed(egui::Key::Space));

        // ±10 s.
        let mut seek_to = None;
        let mut x = play.right() + 12.0;
        for (label, d) in [("−10 s", -10_000.0), ("+10 s", 10_000.0)] {
            let b = Rect::from_min_size(pos2(x, cy - 13.0), vec2(56.0, 26.0));
            let resp = ui.interact(b, id.with(label), Sense::click());
            p.rect_filled(b, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
            p.rect_stroke(
                b,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            p.text(
                b.center(),
                Align2::CENTER_CENTER,
                label,
                theme::mono(11.0),
                TEXT_2,
            );
            if resp.clicked() {
                seek_to = Some(pos + d);
            }
            x = b.right() + 6.0;
        }
        ui.input(|i| {
            if i.key_pressed(egui::Key::ArrowLeft) {
                seek_to = Some(pos - 10_000.0);
            }
            if i.key_pressed(egui::Key::ArrowRight) {
                seek_to = Some(pos + 10_000.0);
            }
        });

        // Time of the playhead, local.
        let clock = local_time(pos);
        let g = p.text(
            pos2(x + 10.0, cy - 7.0),
            Align2::LEFT_CENTER,
            clock.0,
            theme::mono(13.5),
            TEXT,
        );
        p.text(
            pos2(x + 10.0, cy + 9.0),
            Align2::LEFT_CENTER,
            clock.1,
            theme::mono(11.0),
            TEXT_3,
        );

        // The bar.
        let now = now_us() as f64 / 1000.0;
        let (t0, t1) = (now - TIMELINE_MS, now);
        let bar = Rect::from_min_max(
            pos2(g.right().max(x + 90.0) + 20.0, cy - 14.0),
            pos2(area.right() - 20.0, cy + 14.0),
        );
        self.timeline_rect_cache = Some([
            f64::from(bar.min.x),
            f64::from(bar.min.y),
            f64::from(bar.width()),
            f64::from(bar.height()),
            t0,
            t1,
        ]);
        let to_x =
            |t: f64| bar.left() + ((t - t0) / (t1 - t0)).clamp(0.0, 1.0) as f32 * bar.width();
        let track = Rect::from_min_max(pos2(bar.left(), cy - 3.0), pos2(bar.right(), cy + 3.0));
        p.rect_filled(track, CornerRadius::same(3), SURFACE);
        if now_ms() - self.spans.borrow().fetched_ms > 30_000.0 {
            self.fetch_spans(ui.ctx());
        }
        for &(a, b) in &self.spans.borrow().spans {
            if b < t0 || a > t1 {
                continue;
            }
            let s = Rect::from_min_max(
                pos2(to_x(a), cy - 3.0),
                pos2(to_x(b).max(to_x(a) + 1.0), cy + 3.0),
            );
            p.rect_filled(s, CornerRadius::same(3), TEXT_3);
        }
        // Hour labels at the ends.
        p.text(
            pos2(bar.left(), bar.bottom() + 2.0),
            Align2::LEFT_TOP,
            local_time(t0).0,
            theme::mono(11.0),
            TEXT_3,
        );
        p.text(
            pos2(bar.right(), bar.bottom() + 2.0),
            Align2::RIGHT_TOP,
            "now",
            theme::mono(11.0),
            TEXT_3,
        );
        // Playhead.
        let px = to_x(pos);
        p.vline(px, bar.y_range(), Stroke::new(1.5, ACCENT));
        p.circle_filled(pos2(px, cy), 4.0, ACCENT);
        // Hover hint and click to seek.
        let resp = ui.interact(bar, id.with("bar"), Sense::click());
        self.hover_ms = resp
            .hover_pos()
            .map(|h| t0 + f64::from((h.x - bar.left()) / bar.width()) * (t1 - t0));
        if let Some(h) = self.hover_ms {
            let hx = to_x(h);
            p.vline(hx, bar.y_range(), Stroke::new(1.0, TEXT_2));
            p.text(
                pos2(hx, bar.top() - 2.0),
                Align2::CENTER_BOTTOM,
                local_time(h).0,
                theme::mono(11.0),
                TEXT_2,
            );
            if resp.clicked() {
                seek_to = Some(h);
            }
        }
        if let Some(r) = &mut self.replay {
            if toggle {
                r.set_playing(!playing);
            }
            if let Some(t) = seek_to {
                r.seek(t.min(now));
            }
        }
    }
}

/// Loads `/api/cameras` into `cameras`. A token that works is remembered;
/// a refused one leads to the token prompt.
fn fetch_cameras(cameras: &Rc<RefCell<Cameras>>, token: Option<String>, ctx: &egui::Context) {
    *cameras.borrow_mut() = Cameras::Loading;
    let (c, ctx) = (cameras.clone(), ctx.clone());
    wasm_bindgen_futures::spawn_local(async move {
        let result = get_text("/api/cameras", token.as_deref()).await;
        *c.borrow_mut() = match result {
            Ok(body) => match serde_json::from_str::<CameraList>(&body) {
                Ok(list) => {
                    if token.is_some() {
                        store_token(token.as_deref());
                    }
                    Cameras::Loaded(list.cameras)
                }
                Err(e) => Cameras::Failed(e.to_string()),
            },
            Err(e) if e == UNAUTHORIZED => Cameras::NeedToken(
                token
                    .is_some()
                    .then(|| "That token didn't work. Check it and try again.".into()),
            ),
            Err(e) => Cameras::Failed(e),
        };
        ctx.request_repaint();
    });
}

/// `?t=MS&camera=NAME` (replay an event), `?brief=1`, `?spend=1` and
/// `?garage=1` from a notification's link; taken out of the address bar.
fn link_params() -> (Option<(f64, String)>, bool, bool, bool) {
    let Some(w) = web_sys::window() else {
        return (None, false, false, false);
    };
    let Ok(search) = w.location().search() else {
        return (None, false, false, false);
    };
    let Ok(q) = web_sys::UrlSearchParams::new_with_str(&search) else {
        return (None, false, false, false);
    };
    let at = q
        .get("t")
        .and_then(|t| t.parse::<f64>().ok())
        .zip(q.get("camera"));
    let brief = q.get("brief").is_some();
    let spend = q.get("spend").is_some();
    let garage = q.get("garage").is_some();
    if at.is_some() || brief || spend || garage {
        let mut rest = search.clone();
        for k in ["t", "camera", "brief", "spend", "garage"] {
            rest = crate::without_param(&rest, k);
        }
        if let (Ok(h), Ok(path)) = (w.history(), w.location().pathname()) {
            let _ = h.replace_state_with_url(
                &wasm_bindgen::JsValue::NULL,
                "",
                Some(&format!("{path}{rest}")),
            );
        }
    }
    (at, brief, spend, garage)
}

/// ("HH:MM:SS", "YYYY-MM-DD") in the viewer's local time zone.
fn local_time(ms: f64) -> (String, String) {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms));
    (
        format!(
            "{:02}:{:02}:{:02}",
            d.get_hours(),
            d.get_minutes(),
            d.get_seconds()
        ),
        format!(
            "{:04}-{:02}-{:02}",
            d.get_full_year(),
            d.get_month() + 1,
            d.get_date()
        ),
    )
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let Some(rs) = frame.wgpu_render_state().cloned() else {
            return;
        };
        self.connect(ctx, &rs);
        for t in &mut self.tiles {
            t.update(&rs);
        }
        if let Some(r) = &mut self.replay {
            r.update(&rs);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.set_focus(None);
        }
        self.publish_stats();
        if let Some(token) = self.code_signin.take_token() {
            // Approved from another device: this app is now signed in.
            self.token = Some(token.clone());
            self.phones_loaded = false;
            fetch_cameras(&self.cameras, Some(token), ctx);
        }
        if !self.phones_loaded && matches!(*self.cameras.borrow(), Cameras::Loaded(_)) {
            self.code_signin.stop();
            self.phones_loaded = true;
            self.phones.load(self.token.clone(), ctx);
            self.zigbee.probe(self.token.clone(), ctx);
            self.spend.probe(self.token.clone(), ctx);
            self.garage.probe(self.token.clone(), ctx);
            self.fridge.start(self.token.clone(), ctx);
            self.kind_checked = false;
        }
        // The fridge tablet opens on Today, once we know what we are.
        if !self.kind_checked
            && let Some(fridge) = self.phones.is_fridge()
        {
            self.kind_checked = true;
            self.fridge_device = fridge;
            if fridge {
                self.today = true;
            }
        }
        let touched = ctx.input(|i| i.pointer.any_pressed() || i.pointer.is_moving());
        if touched {
            self.last_touch_ms = now_ms();
        }
        if self.fridge_device && !self.today && now_ms() - self.last_touch_ms > FRIDGE_IDLE_MS {
            self.stop_replay(&rs);
            self.map = None;
            self.set_focus(None);
            self.today = true;
        }
        // A visitor at the doorbell: their camera, live, over everything.
        let visitor = if self.today || self.fridge_device {
            self.fridge.visitor_camera()
        } else {
            None
        };
        if visitor.is_some() && !self.today {
            self.stop_replay(&rs);
            self.map = None;
            self.today = true;
        }
        let stale = match (&visitor, &self.visitor_tile) {
            (Some(c), Some(t)) => {
                t.camera != *c || (t.failed() && now_ms() - t.opened_ms > RECONNECT_MS)
            }
            (None, Some(_)) => true,
            _ => false,
        };
        if stale && let Some(mut t) = self.visitor_tile.take() {
            t.release(&rs);
        }
        if let (Some(c), None) = (&visitor, &self.visitor_tile) {
            self.visitor_tile = Some(Tile::open(ctx, c, "sub", self.token.as_deref()));
        }
        if let Some(t) = &mut self.visitor_tile {
            t.update(&rs);
        }
        if self.garage.take_want_zigbee() {
            self.zigbee.show(self.token.clone(), ctx);
        }
        if self.open_garage && self.garage.available() {
            self.open_garage = false;
            self.garage.show();
        }
        // The garage camera, live, while the garage panel shows it.
        let want = self.garage.camera();
        let stale = match (&want, &self.garage_tile) {
            (Some(c), Some(t)) => {
                t.camera != *c || (t.failed() && now_ms() - t.opened_ms > RECONNECT_MS)
            }
            (None, Some(_)) => true,
            _ => false,
        };
        if stale && let Some(mut t) = self.garage_tile.take() {
            t.release(&rs);
        }
        if let (Some(c), None) = (&want, &self.garage_tile) {
            self.garage_tile = Some(Tile::open(ctx, c, "sub", self.token.as_deref()));
        }
        if let Some(t) = &mut self.garage_tile {
            t.update(&rs);
        }
        if self.open_spend && self.spend.available() {
            self.open_spend = false;
            self.spend.show(self.token.clone(), ctx);
        }

        // The fridge on Today is all screen: no bar.
        let bare = self.today && self.fridge_device;
        if !bare {
            egui::Panel::top("bar")
                .exact_size(44.0)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(BG))
                .show(ui, |ui| self.top_bar(ui, &rs));
        }
        if self.replay.is_some() {
            egui::Panel::bottom("timeline")
                .exact_size(TIMELINE_H)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(BG))
                .show(ui, |ui| self.timeline(ui));
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(BG).inner_margin(GAP))
            .show(ui, |ui| {
                let area = ui.available_rect_before_wrap();
                let need = match &*self.cameras.borrow() {
                    Cameras::NeedToken(e) => Some(e.clone()),
                    _ => None,
                };
                if let Some(error) = need {
                    self.token_prompt(ui, area, error);
                    return;
                }
                if self.today {
                    let full = ui.max_rect().expand(GAP);
                    let admin = self.phones.is_admin();
                    let video = self.visitor_tile.as_mut().and_then(|t| t.view().texture);
                    let fridge = self.fridge_device;
                    let action = self
                        .fridge
                        .ui(ui, full, self.garage.pill(), admin, fridge, video);
                    match action {
                        Some(FridgeAction::Garage) => {
                            self.family.close();
                            self.plans.close();
                            self.lists.close();
                            self.garage.show();
                        }
                        Some(FridgeAction::Cameras) => {
                            self.today = false;
                            self.last_touch_ms = now_ms();
                        }
                        Some(FridgeAction::Lists(reminders)) => {
                            self.garage.close();
                            self.family.close();
                            self.plans.close();
                            self.lists.show(self.token.clone(), ui.ctx(), reminders);
                        }
                        Some(FridgeAction::Calendar) => {
                            self.garage.close();
                            self.family.close();
                            self.lists.close();
                            self.plans.show(self.token.clone(), ui.ctx(), false);
                        }
                        Some(FridgeAction::Setup) => {
                            self.garage.close();
                            self.plans.close();
                            self.lists.close();
                            self.family.show(self.token.clone(), ui.ctx());
                        }
                        None => {}
                    }
                    return;
                }
                if self.map.is_some() {
                    let names = self.camera_names();
                    let admin = self.phones.is_admin();
                    let full = ui.max_rect().expand(GAP);
                    let action = self
                        .map
                        .as_mut()
                        .and_then(|m| m.ui(ui, full, &names, admin));
                    match action {
                        Some(MapAction::Live(camera)) => {
                            self.map = None;
                            self.focus = names.iter().position(|n| *n == camera);
                        }
                        Some(MapAction::Replay { camera, t_ms }) => {
                            self.map = None;
                            // A few seconds before the event starts.
                            self.start_replay(ui.ctx(), &rs, t_ms - 3000.0);
                            self.set_focus(names.iter().position(|n| *n == camera));
                        }
                        None => {}
                    }
                    return;
                }
                if let Cameras::Failed(e) = &*self.cameras.borrow() {
                    ui.painter().text(
                        area.center(),
                        Align2::CENTER_CENTER,
                        e,
                        theme::regular(13.5),
                        TEXT_2,
                    );
                    return;
                }
                let n = if self.replay.is_some() {
                    self.camera_names().len()
                } else {
                    self.tiles.len()
                };
                let mut rects = Vec::new();
                match self.focus.filter(|&i| i < n) {
                    Some(i) => {
                        self.draw_tile(ui, i, area);
                        rects.push((i, area));
                    }
                    None => {
                        let aspect = (0..n)
                            .find_map(|i| {
                                self.tile_info(i)
                                    .texture
                                    .map(|(_, (w, h))| w as f32 / h as f32)
                            })
                            .unwrap_or(4.0 / 3.0);
                        let (cols, rows, w, h) =
                            layout::grid(n, area.width(), area.height(), GAP, aspect);
                        let total = vec2(
                            cols as f32 * w + (cols as f32 - 1.0) * GAP,
                            rows as f32 * h + (rows as f32 - 1.0) * GAP,
                        );
                        let origin = area.min + (area.size() - total) / 2.0;
                        for i in 0..n {
                            let (c, r) = (i % cols.max(1), i / cols.max(1));
                            let min = origin + vec2(c as f32 * (w + GAP), r as f32 * (h + GAP));
                            let rect = Rect::from_min_size(min, Vec2::new(w, h));
                            self.draw_tile(ui, i, rect);
                            rects.push((i, rect));
                        }
                    }
                }
                // Live: double-click a tile for its main stream, full
                // window; again (or Escape) to go back to the grid.
                let dbl = ui.input(|i| {
                    i.pointer
                        .button_double_clicked(egui::PointerButton::Primary)
                        .then(|| i.pointer.latest_pos())
                        .flatten()
                });
                if let Some(pos) = dbl {
                    if let Some(&(i, _)) = rects.iter().find(|(_, r)| r.contains(pos)) {
                        self.set_focus(if self.focus == Some(i) { None } else { Some(i) });
                    }
                }
                self.tile_rects = rects;
            });
        self.phones
            .ui(ctx, self.token.clone(), now_us() as f64 / 1000.0);
        // Search results, over the right of everything below the bar.
        // Opened from a notification: replay that event once cameras are in.
        if let Some((t, camera)) = self.open_at.clone()
            && matches!(*self.cameras.borrow(), Cameras::Loaded(_))
        {
            self.open_at = None;
            let names = self.camera_names();
            self.start_replay(ctx, &rs, t - 3000.0);
            self.set_focus(names.iter().position(|n| *n == camera));
        }
        if self.alerts.open {
            if self.search.open {
                self.search.open = false;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.alerts.open = false;
            }
            let c = ctx.content_rect();
            let w = c.width().min(480.0);
            let panel = Rect::from_min_max(pos2(c.right() - w, c.top() + 44.0), c.max);
            let token = self.token.clone();
            let admin = self.phones.is_admin();
            let action = egui::Area::new(egui::Id::unique("argus-alerts"))
                .order(egui::Order::Foreground)
                .fixed_pos(panel.min)
                .show(ctx, |ui| {
                    ui.set_min_size(panel.size());
                    self.alerts.ui(ui, panel, token, admin)
                })
                .inner;
            if let Some(AlertAction::Replay { camera, t_ms }) = action {
                let names = self.camera_names();
                self.map = None;
                self.alerts.open = false;
                self.start_replay(ctx, &rs, t_ms);
                self.set_focus(names.iter().position(|n| *n == camera));
            }
        }
        if self.zigbee.is_open() {
            if self.search.open || self.alerts.open {
                self.zigbee.close();
            } else {
                let c = ctx.content_rect();
                let w = c.width().min(super::zigbee::WIDTH);
                let panel = Rect::from_min_max(pos2(c.right() - w, c.top() + 44.0), c.max);
                let token = self.token.clone();
                egui::Area::new(egui::Id::unique("argus-zigbee"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(panel.min)
                    .show(ctx, |ui| {
                        ui.set_min_size(panel.size());
                        self.zigbee.ui(ui, panel, token);
                    });
            }
        }
        if self.spend.is_open() {
            if self.search.open || self.alerts.open || self.zigbee.is_open() {
                self.spend.close();
            } else {
                let c = ctx.content_rect();
                let w = c.width().min(super::spend::WIDTH);
                let panel = Rect::from_min_max(pos2(c.right() - w, c.top() + 44.0), c.max);
                let token = self.token.clone();
                egui::Area::new(egui::Id::unique("argus-spend"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(panel.min)
                    .show(ctx, |ui| {
                        ui.set_min_size(panel.size());
                        self.spend.ui(ui, panel, token);
                    });
            }
        }
        if self.garage.is_open() {
            if self.search.open || self.alerts.open || self.zigbee.is_open() || self.spend.is_open()
            {
                self.garage.close();
            } else {
                let c = ctx.content_rect();
                let w = c.width().min(super::garage::WIDTH);
                let panel = Rect::from_min_max(pos2(c.right() - w, c.top() + 44.0), c.max);
                let token = self.token.clone();
                let video = self.garage_tile.as_mut().and_then(|t| t.view().texture);
                egui::Area::new(egui::Id::unique("argus-garage"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(panel.min)
                    .show(ctx, |ui| {
                        ui.set_min_size(panel.size());
                        self.garage.ui(ui, panel, token, video);
                    });
            }
        }
        if self.family.is_open() {
            if !self.today || self.garage.is_open() {
                self.family.close();
            } else {
                let c = ctx.content_rect();
                let w = c.width().min(super::family::WIDTH);
                let top = if bare { c.top() } else { c.top() + 44.0 };
                let panel = Rect::from_min_max(pos2(c.right() - w, top), c.max);
                let token = self.token.clone();
                egui::Area::new(egui::Id::unique("argus-family"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(panel.min)
                    .show(ctx, |ui| {
                        ui.set_min_size(panel.size());
                        self.family.ui(ui, panel, token);
                    });
            }
        }
        if self.plans.is_open() {
            if !self.today || self.garage.is_open() || self.family.is_open() {
                self.plans.close();
            } else {
                let c = ctx.content_rect();
                let w = c.width().min(super::plans::WIDTH);
                let top = if bare { c.top() } else { c.top() + 44.0 };
                let panel = Rect::from_min_max(pos2(c.right() - w, top), c.max);
                let token = self.token.clone();
                egui::Area::new(egui::Id::unique("argus-plans"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(panel.min)
                    .show(ctx, |ui| {
                        ui.set_min_size(panel.size());
                        self.plans.ui(ui, panel, token);
                    });
            }
        }
        if self.lists.is_open() {
            if !self.today || self.garage.is_open() || self.family.is_open() || self.plans.is_open()
            {
                self.lists.close();
            } else {
                let c = ctx.content_rect();
                let w = c.width().min(super::lists::WIDTH);
                let top = if bare { c.top() } else { c.top() + 44.0 };
                let panel = Rect::from_min_max(pos2(c.right() - w, top), c.max);
                let token = self.token.clone();
                egui::Area::new(egui::Id::unique("argus-lists"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(panel.min)
                    .show(ctx, |ui| {
                        ui.set_min_size(panel.size());
                        self.lists.ui(ui, panel, token);
                    });
            }
        }
        if self.lists.changes() != self.lists_seen {
            self.lists_seen = self.lists.changes();
            self.fridge.poke_calendar();
        }
        if self.plans.changes() != self.plans_seen {
            self.plans_seen = self.plans.changes();
            self.fridge.poke_calendar();
        }
        if self.search.open {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.search.open = false;
            }
            let c = ctx.content_rect();
            let w = c.width().min(460.0);
            let panel = Rect::from_min_max(pos2(c.right() - w, c.top() + 44.0), c.max);
            let token = self.token.clone();
            let action = egui::Area::new(egui::Id::unique("argus-search"))
                .order(egui::Order::Foreground)
                .fixed_pos(panel.min)
                .show(ctx, |ui| {
                    ui.set_min_size(panel.size());
                    self.search.ui(ui, panel, token)
                })
                .inner;
            if let Some(SearchAction::Replay { camera, t_ms }) = action {
                let names = self.camera_names();
                self.map = None;
                self.search.open = false;
                self.start_replay(ctx, &rs, t_ms - 3000.0);
                self.set_focus(names.iter().position(|n| *n == camera));
            }
        }
        // Keep the stats readout fresh even without new frames.
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }
}
