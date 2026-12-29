//! The app: five places (Home, Plans, Cameras, Map, Activity) reached
//! from a rail, a tab bar or the fridge's dock (see `nav`). Cameras is a
//! grid of tiles, live or replay, over one timeline: click back in time to
//! replay, LIVE to come back. Double-click a tile for its main stream full
//! window.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};
use eframe::egui_wgpu::RenderState;

use super::alerts::{AlertAction, Alerts};
use super::assistants::Assistants;
use super::family::{Family, Part};
use super::fridge::{Fridge, FridgeAction};
use super::garage::Garage;
use super::lists::ListsPanel;
use super::nav::{self, Attention, NavAction, Palette, Place, Setting, SettingRow, Shell, Who};
use super::phones::Phones;
use super::plan::{MapAction, PlanView};
use super::plans::Plans;
use super::replay::Replay;
use super::search::{Search, SearchAction};
use super::signin::CodeSignIn;
use super::spend::Spend;
use super::stills::Stills;
use super::storage::Storage;
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::tile::{Status, Tile};
use super::zigbee::Zigbee;
use super::{
    UNAUTHORIZED, get_text, now_ms, now_us, page_token, store_token, stored_token,
    strip_token_from_url,
};
use crate::note::About;
use crate::{Camera, CameraList, layout, still_label};

const GAP: f32 = 8.0;
const RECONNECT_MS: f64 = 2000.0;
/// A placeholder older than this is worth a newer still, ms.
const STILL_OLD_MS: f64 = 5_000.0;
/// Video that hasn't moved for this long is labelled with its age, ms.
const STALE_MS: f64 = 5_000.0;
/// The fridge goes back to the Today screen after this long untouched, ms.
const FRIDGE_IDLE_MS: f64 = 3.0 * 60_000.0;
/// How much history the replay timeline shows.
const TIMELINE_MS: f64 = 3_600_000.0;
const TIMELINE_H: f32 = 64.0;
/// Plans and Activity are a column this wide at most.
const PAGE_W: f32 = 760.0;

/// The two places drawn from panels.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    None,
    Plans,
    Activity,
}

/// What the timeline asked for.
enum TimelineAct {
    /// Replay from this time (ms).
    From(f64),
    Live,
}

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
    /// How old the picture is, when it isn't live.
    age: Option<String>,
    dot: Option<Color32>,
    stats: Option<String>,
}

pub struct App {
    token: Option<String>,
    /// What's typed in the token prompt.
    token_input: String,
    cameras: Rc<RefCell<Cameras>>,
    tiles: Vec<Tile>,
    /// What tiles show until their video plays.
    stills: Stills,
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
    /// Plans or Activity, when one of them is the place.
    page: Page,
    /// Which half of Plans and of Activity shows.
    plans_tab: usize,
    activity_tab: usize,
    /// Where to go once the cameras are in (the last place, or a link's).
    pending_place: Option<Place>,
    /// The Settings sheet (phones) and the go-anywhere palette.
    sheet: bool,
    palette: Palette,
    /// Phones added by QR code (admin only).
    phones: Phones,
    /// Other agents that may use this house (admin only).
    assistants: Assistants,
    /// Whether `phones` knows our role for the current sign-in.
    phones_loaded: bool,
    /// Argus's Zigbee network: pairing and devices (admin only).
    zigbee: Zigbee,
    /// What the model costs, per day (admin only).
    spend: Spend,
    storage: Storage,
    zones: super::zones::ZonesPanel,
    /// Opened from a spend notification: show the Spend panel once
    /// signed in.
    open_spend: bool,
    /// The garage door (any signed-in device), and its camera while the
    /// panel is open.
    garage: Garage,
    garage_tile: Option<Tile>,
    /// Opened from a garage notification: show the panel once signed in.
    open_garage: bool,
    /// A tapped notification to show, once signed in.
    open_note: Option<String>,
    note: super::note::NotePage,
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
    /// Teaching Argus someone's face (full screen).
    enrol: super::face::Enrol,
    voice_enrol: super::voiceprint::Enrol,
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
        // Notification links: ?note=ID, and older ones: ?t=MS&camera=NAME
        // (replay), ?brief=1 or ?spend=1.
        let open_note = note_param();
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
            stills: Stills::default(),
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
            alerts: Alerts::opened(false),
            open_at,
            page: Page::None,
            plans_tab: 0,
            activity_tab: if show_brief { 1 } else { 0 },
            pending_place: Some(if today {
                Place::Home
            } else if show_brief {
                Place::Activity
            } else {
                nav::stored_place().unwrap_or(Place::Home)
            }),
            sheet: false,
            palette: Palette::default(),
            phones: Phones::default(),
            assistants: Assistants::default(),
            phones_loaded: false,
            zigbee: Zigbee::default(),
            spend: Spend::default(),
            storage: Storage::default(),
            zones: Default::default(),
            open_spend,
            garage: Garage::default(),
            garage_tile: None,
            open_garage,
            open_note,
            note: Default::default(),
            code_signin: CodeSignIn::default(),
            fridge: Fridge::default(),
            today: true,
            fridge_device: false,
            kind_checked: false,
            visitor_tile: None,
            last_touch_ms: 0.0,
            family: Family::default(),
            enrol: Default::default(),
            voice_enrol: Default::default(),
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
        self.fetch_stills(ctx, rs);
        if self.replay.is_some() || self.map.is_some() {
            return;
        }
        // Home, Plans and Activity show no camera grid: no streams meanwhile.
        if self.today || self.page != Page::None {
            for t in self.tiles.iter_mut() {
                self.stills.keep(rs, t);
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
                self.stills.keep(rs, t);
                *t = Tile::open(ctx, &cam.name, want, self.token.as_deref());
            }
        }
    }

    /// Keeps a recent picture of every camera to hand: one each as soon as
    /// we know the cameras, and a newer one for each that is waiting for
    /// its video.
    fn fetch_stills(&mut self, ctx: &egui::Context, rs: &RenderState) {
        self.stills.update(ctx, rs);
        let names = self.camera_names();
        for name in &names {
            if !self.stills.asked(name) {
                self.stills.ask(ctx, name, self.token.as_deref());
            }
        }
        if self.replay.is_some() {
            return;
        }
        let waiting = self
            .tiles
            .iter()
            .chain(&self.visitor_tile)
            .filter(|t| !t.has_picture());
        for t in waiting {
            let old = self
                .stills
                .get(&t.camera)
                .is_none_or(|p| now_ms() - p.at_ms > STILL_OLD_MS);
            if old {
                self.stills.ask(ctx, &t.camera, self.token.as_deref());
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
        self.stills.forget(rs);
        self.focus = None;
        self.phones.forget();
        self.assistants.forget();
        self.zigbee.forget();
        self.spend.forget();
        self.storage.forget();
        self.garage.forget();
        self.note.close();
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

    /// Where we are.
    fn place(&self) -> Place {
        if self.today {
            Place::Home
        } else if self.map.is_some() {
            Place::Map
        } else {
            match self.page {
                Page::Plans => Place::Plans,
                Page::Activity => Place::Activity,
                Page::None => Place::Cameras,
            }
        }
    }

    /// Closes every Settings panel.
    fn close_settings(&mut self) {
        self.garage.close();
        self.zigbee.close();
        self.spend.close();
        self.storage.close();
        self.zones.close();
        self.family.close();
        self.phones.open = false;
        self.assistants.close();
    }

    /// Goes to `place`. Going to Cameras again goes back to the grid, live.
    fn go(&mut self, ctx: &egui::Context, rs: &RenderState, place: Place) {
        self.close_settings();
        self.sheet = false;
        let here = self.place();
        if here == place {
            if place == Place::Cameras {
                self.set_focus(None);
            }
            return;
        }
        if !self.fridge_device {
            nav::store_place(place);
        }
        self.last_touch_ms = now_ms();
        self.stop_replay(rs);
        self.set_focus(None);
        self.search.open = false;
        self.alerts.open = false;
        self.plans.close();
        self.lists.close();
        self.today = place == Place::Home;
        self.page = match place {
            Place::Plans => Page::Plans,
            Place::Activity => Page::Activity,
            _ => Page::None,
        };
        if place == Place::Map {
            self.start_map(ctx, rs);
        } else {
            self.map = None;
        }
        match place {
            Place::Plans => self.open_plans_tab(ctx),
            Place::Activity => self.open_activity_tab(ctx),
            _ => {}
        }
    }

    fn open_plans_tab(&mut self, ctx: &egui::Context) {
        if self.plans_tab == 0 {
            self.lists.close();
            self.plans.show(self.token.clone(), ctx, false);
        } else {
            self.plans.close();
            self.lists.show(self.token.clone(), ctx, false);
        }
    }

    fn open_activity_tab(&mut self, ctx: &egui::Context) {
        if self.activity_tab == 0 {
            self.alerts.open = false;
            self.search.open = true;
            // The newest events until a search says otherwise.
            if !self.search.ran() {
                self.search.run(self.token.clone(), ctx);
            }
        } else {
            self.search.open = false;
            self.alerts.show(self.token.clone(), ctx);
        }
    }

    /// Opens a Settings panel (or does the setting).
    fn open_setting(&mut self, ctx: &egui::Context, rs: &RenderState, s: Setting) {
        self.close_settings();
        self.sheet = false;
        match s {
            Setting::Garage => self.garage.show(),
            Setting::Zigbee => self.zigbee.show(self.token.clone(), ctx),
            Setting::House => self.family.show(self.token.clone(), ctx, Part::House),
            Setting::Family => self.family.show(self.token.clone(), ctx, Part::Family),
            Setting::Calendar => self.family.show(self.token.clone(), ctx, Part::Calendar),
            Setting::Voice => self.family.show(self.token.clone(), ctx, Part::Voice),
            Setting::Phones => self.phones.show(self.token.clone(), ctx),
            Setting::Assistants => self.assistants.show(self.token.clone(), ctx),
            Setting::Spend => self.spend.show(self.token.clone(), ctx),
            Setting::Storage => self.storage.show(self.token.clone(), ctx),
            Setting::Detection => self
                .zones
                .show(self.camera_names(), self.token.clone(), ctx),
            Setting::Stats => self.show_stats = !self.show_stats,
            Setting::SignOut => self.sign_out(rs),
            Setting::Face => {
                if let Some(person) = self.phones.person() {
                    let [r, g, b] = crate::home::colour_rgb(&person.colour);
                    self.enrol.open(
                        &person.id,
                        &person.name,
                        egui::Color32::from_rgb(r, g, b),
                        self.token.clone(),
                    );
                }
            }
            Setting::VoicePrint => {
                if let Some(person) = self.phones.person() {
                    let [r, g, b] = crate::home::colour_rgb(&person.colour);
                    self.voice_enrol.open(
                        &person.id,
                        &person.name,
                        egui::Color32::from_rgb(r, g, b),
                        self.token.clone(),
                    );
                }
            }
        }
    }

    /// The Settings panel showing, if any.
    fn open_setting_now(&self) -> Option<Setting> {
        if self.garage.is_open() {
            Some(Setting::Garage)
        } else if self.zigbee.is_open() {
            Some(Setting::Zigbee)
        } else if self.family.is_open() {
            Some(match self.family.part() {
                Part::House => Setting::House,
                Part::Family => Setting::Family,
                Part::Calendar => Setting::Calendar,
                Part::Voice => Setting::Voice,
            })
        } else if self.spend.is_open() {
            Some(Setting::Spend)
        } else if self.storage.is_open() {
            Some(Setting::Storage)
        } else if self.zones.is_open() {
            Some(Setting::Detection)
        } else if self.assistants.is_open() {
            Some(Setting::Assistants)
        } else if self.phones.open {
            Some(Setting::Phones)
        } else {
            None
        }
    }

    /// Settings this device may use, with what each shows on its right.
    fn setting_rows(&self) -> Vec<SettingRow> {
        let admin = self.phones.is_admin();
        let mut rows = Vec::new();
        let row = |setting, value: String, value_colour| SettingRow {
            setting,
            value,
            value_colour,
        };
        if let Some((state, c)) = self.garage.pill() {
            let c = if c == TEXT_3 { TEXT_2 } else { c };
            rows.push(row(Setting::Garage, state, c));
        }
        if admin && self.zigbee.available() {
            let v = if self.zigbee.pairing() { "pairing" } else { "" };
            rows.push(row(Setting::Zigbee, v.into(), ACCENT));
        }
        if admin {
            rows.push(row(Setting::House, String::new(), TEXT_2));
            rows.push(row(Setting::Detection, String::new(), TEXT_2));
            rows.push(row(Setting::Family, String::new(), TEXT_2));
            rows.push(row(Setting::Calendar, String::new(), TEXT_2));
            let n = self.phones.count();
            rows.push(row(
                Setting::Phones,
                if n > 0 { n.to_string() } else { String::new() },
                TEXT_2,
            ));
            let on = self.fridge.voice_on();
            rows.push(row(
                Setting::Voice,
                if on { "on" } else { "off" }.into(),
                TEXT_2,
            ));
        }
        if admin {
            rows.push(row(Setting::Assistants, String::new(), TEXT_2));
        }
        if admin && self.spend.available() {
            let (v, c) = match self.spend.today() {
                Some((usd, over)) => (format!("${usd:.2}"), if over { ALERT } else { TEXT_2 }),
                None => (String::new(), TEXT_2),
            };
            rows.push(row(Setting::Spend, v, c));
        }
        if !admin && self.phones.person().is_some() {
            rows.push(row(Setting::Face, String::new(), TEXT_2));
            rows.push(row(Setting::VoicePrint, String::new(), TEXT_2));
        }
        if admin {
            rows.push(row(Setting::Storage, String::new(), TEXT_2));
        }
        rows.push(row(
            Setting::Stats,
            if self.show_stats { "on" } else { "off" }.into(),
            TEXT_2,
        ));
        rows.push(row(Setting::SignOut, String::new(), TEXT_2));
        rows
    }

    fn who(&self) -> Who {
        let (name, line, colour) = match self.phones.device() {
            Some((device, person)) => match person {
                Some((pname, c)) => (pname, device, c),
                None => (device.clone(), device, ACCENT),
            },
            None => (
                if self.phones.is_admin() {
                    "Admin".to_string()
                } else {
                    "Signed in".to_string()
                },
                "This browser".to_string(),
                ACCENT,
            ),
        };
        let role = self.phones.role().unwrap_or_default();
        let line = if role == "admin" {
            format!("Admin · {line}")
        } else {
            line
        };
        Who {
            initial: name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "·".into()),
            name,
            line,
            colour,
        }
    }

    /// The rail's foot: the door, today's spend, the cameras.
    fn rail_status(&mut self) -> nav::Status {
        let mut rows = Vec::new();
        if let Some((state, c)) = self.garage.pill() {
            rows.push((
                "Garage".to_string(),
                state,
                if c == TEXT_3 { TEXT } else { c },
            ));
        }
        if self.phones.is_admin()
            && let Some((usd, over)) = self.spend.today()
        {
            rows.push((
                "Spend today".to_string(),
                format!("${usd:.2}"),
                if over { ALERT } else { TEXT },
            ));
        }
        let n = self.camera_names().len();
        if n > 0 {
            let live = self
                .tiles
                .iter_mut()
                .map(|t| t.view().live)
                .filter(|l| *l)
                .count();
            let v = if self.place() == Place::Cameras && self.replay.is_none() {
                format!("{live} of {n} live")
            } else {
                n.to_string()
            };
            rows.push(("Cameras".to_string(), v, TEXT));
        }
        nav::Status {
            rows,
            build: self
                .phones
                .build_label()
                .map(|(l, _)| l.split(' ').next().unwrap_or("").to_string()),
        }
    }

    /// Whatever needs someone now, most pressing first.
    fn attention(&self) -> Option<Attention> {
        if let Some((text, detail)) = self.garage.attention() {
            return Some(Attention {
                text,
                detail,
                button: "Show",
                action: NavAction::Open(Setting::Garage),
                colour: theme::TEMP_WARM,
            });
        }
        if self.phones.is_admin()
            && let Some((usd, true)) = self.spend.today()
        {
            return Some(Attention {
                text: "Over today's agent budget".into(),
                detail: format!("${usd:.2} spent"),
                button: "Show",
                action: NavAction::Open(Setting::Spend),
                colour: ALERT,
            });
        }
        None
    }

    /// Everything the palette can go to.
    fn targets(&self) -> Vec<nav::Target> {
        let mut t: Vec<nav::Target> = Place::ALL
            .into_iter()
            .map(|p| nav::Target {
                label: p.label().into(),
                hint: "Place".into(),
                action: NavAction::Go(p),
            })
            .collect();
        for c in self.camera_names() {
            t.push(nav::Target {
                label: format!("{c} camera"),
                hint: "Cameras".into(),
                action: NavAction::Camera(c),
            });
        }
        for r in self.setting_rows() {
            if r.setting == Setting::SignOut {
                continue;
            }
            t.push(nav::Target {
                label: r.setting.label().into(),
                hint: if r.value.is_empty() {
                    "Settings".into()
                } else {
                    r.value.clone()
                },
                action: NavAction::Open(r.setting),
            });
        }
        t.push(nav::Target {
            label: "Calendar".into(),
            hint: "Plans".into(),
            action: NavAction::Go(Place::Plans),
        });
        t.push(nav::Target {
            label: "Shopping and lists".into(),
            hint: "Plans".into(),
            action: NavAction::Go(Place::Plans),
        });
        t.push(nav::Target {
            label: "Alerts and morning brief".into(),
            hint: "Activity".into(),
            action: NavAction::Go(Place::Activity),
        });
        t
    }

    /// Does what the nav asked.
    fn nav_action(&mut self, ctx: &egui::Context, rs: &RenderState, a: NavAction) {
        match a {
            NavAction::Go(p) => self.go(ctx, rs, p),
            NavAction::Open(s) => {
                if self.open_setting_now() == Some(s) {
                    self.close_settings();
                } else {
                    self.open_setting(ctx, rs, s);
                }
            }
            NavAction::Sheet => self.sheet = true,
            NavAction::Palette => self.palette.show(),
            NavAction::Talk => {
                if self.place() != Place::Home {
                    self.go(ctx, rs, Place::Home);
                }
                super::voice::start(self.token.as_deref());
            }
            NavAction::Camera(c) => {
                self.go(ctx, rs, Place::Cameras);
                let names = self.camera_names();
                self.set_focus(names.iter().position(|n| *n == c));
            }
            NavAction::Search(q) => {
                self.activity_tab = 0;
                self.go(ctx, rs, Place::Activity);
                self.search.query = q;
                self.search.run(self.token.clone(), ctx);
            }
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
                    "still_age_ms": self.stills.get(&t.camera).map(|h| now_ms() - h.at_ms),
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
            "bar": nav::buttons(),
            "place": self.place().key(),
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
            "assistants_open": self.assistants.is_open(),
            "assistants_buttons": super::assistants::buttons(),
            "zigbee": self.zigbee.stats(),
            "spend": self.spend.stats(),
            "storage": self.storage.stats(),
            "note": self.note.stats(),
            "zones": self.zones.stats(),
            "garage": self.garage.stats(),
            "today": self.today,
            "fridge_device": self.fridge_device,
            "fridge": self.fridge.stats(),
            "fridge_buttons": super::fridge::buttons(),
            "family_open": self.family.is_open(),
            "family_buttons": super::family::buttons(),
            "face": self.enrol.debug(),
            "voiceprint": self.voice_enrol.debug(),
            "voiceprint_buttons": super::voiceprint::buttons(),
            "face_buttons": super::face::buttons(),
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
                age: None,
                dot: None,
                stats,
            };
        }
        let focused = self.focus == Some(i);
        let t = &mut self.tiles[i];
        let v = t.view();
        // Until video plays, the last picture we have, with its age.
        let held = self.stills.get(&t.camera).filter(|_| v.texture.is_none());
        let message = match (v.texture.is_some() || held.is_some(), &v.status) {
            (true, _) => None,
            (false, Status::Error(e)) => Some(e.clone()),
            (false, _) => Some("Connecting…".into()),
        };
        let now = now_ms();
        let age = match held {
            Some(h) => Some(now - h.at_ms),
            None => Some(now - v.last_frame_ms).filter(|a| v.texture.is_some() && *a > STALE_MS),
        }
        .map(still_label);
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
            texture: v.texture.or(held.map(|h| h.texture)),
            message,
            age,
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
        if let Some(age) = info.age {
            let g = p.layout_no_wrap(age, theme::regular(12.5), TEXT);
            let size = g.size() + vec2(16.0, 8.0);
            let r =
                Rect::from_min_size(pos2(rect.left() + 8.0, rect.bottom() - 8.0 - size.y), size);
            p.rect_filled(
                r,
                CornerRadius::same(theme::PILL_RADIUS),
                BG.gamma_multiply(0.85),
            );
            p.galley(r.min + vec2(8.0, 4.0), g, TEXT);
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

    /// The Cameras timeline, live or replaying. Live: the playhead sits at
    /// now; click back in time to replay from there. Replaying: play/pause,
    /// ±10 s, and LIVE to come back.
    fn timeline(&mut self, ui: &mut egui::Ui) -> Option<TimelineAct> {
        let replaying = self.replay.as_ref().map(|r| (r.position_ms(), r.playing()));
        let live = replaying.is_none();
        let now = now_us() as f64 / 1000.0;
        let (pos, playing) = replaying.unwrap_or((now, true));
        let area = ui.max_rect();
        let narrow = area.width() < 560.0;
        let p = ui.painter().clone();
        p.hline(area.x_range(), area.top() + 0.5, Stroke::new(1.0, LINE));
        let cy = area.center().y;
        let id = ui.scope_id();
        let mut act = None;
        let typing = ui.ctx().memory(|m| m.focused().is_some());

        // Play / pause (replaying), or the live dot.
        let play = Rect::from_center_size(pos2(area.left() + 30.0, cy), vec2(32.0, 32.0));
        let mut toggle = false;
        if live {
            p.circle_filled(play.center(), 4.5, ALERT);
        } else {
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
            toggle = resp.clicked() || (!typing && ui.input(|i| i.key_pressed(egui::Key::Space)));
        }

        // ±10 s (not on phones).
        let mut seek_to = None;
        let mut x = play.right() + 10.0;
        if !narrow && !live {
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
        }
        if !typing {
            ui.input(|i| {
                if i.key_pressed(egui::Key::ArrowLeft) {
                    seek_to = Some(pos - 10_000.0);
                }
                if i.key_pressed(egui::Key::ArrowRight) && !live {
                    seek_to = Some(pos + 10_000.0);
                }
            });
        }

        // The playhead's time, or LIVE.
        let g = if live {
            p.text(
                pos2(x + 2.0, cy),
                Align2::LEFT_CENTER,
                "LIVE",
                theme::mono(12.5),
                TEXT,
            )
        } else {
            let clock = local_time(pos);
            let a = p.text(
                pos2(x + 4.0, cy - 7.0),
                Align2::LEFT_CENTER,
                clock.0,
                theme::mono(13.5),
                ACCENT,
            );
            let b = p.text(
                pos2(x + 4.0, cy + 9.0),
                Align2::LEFT_CENTER,
                clock.1,
                theme::mono(11.0),
                TEXT_3,
            );
            a.union(b)
        };

        // Back to live, on the right while replaying.
        let mut right = area.right() - 14.0;
        if !live {
            let lw = if narrow { 62.0 } else { 78.0 };
            let lr = Rect::from_min_size(pos2(right - lw, cy - 14.0), vec2(lw, 28.0));
            let resp = ui.interact(lr, id.with("golive"), Sense::click());
            nav::remember("golive", lr);
            p.rect_filled(lr, CornerRadius::same(theme::PILL_RADIUS), SURFACE);
            p.rect_stroke(
                lr,
                CornerRadius::same(theme::PILL_RADIUS),
                Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            p.circle_filled(pos2(lr.left() + 13.0, cy), 3.5, TEXT_3);
            p.text(
                pos2(lr.left() + 22.0, cy),
                Align2::LEFT_CENTER,
                if narrow { "LIVE" } else { "GO LIVE" },
                theme::mono(11.0),
                TEXT,
            );
            if resp.clicked() || (!typing && ui.input(|i| i.key_pressed(egui::Key::L))) {
                act = Some(TimelineAct::Live);
            }
            right = lr.left() - 14.0;
        }

        // The bar.
        let (t0, t1) = (now - TIMELINE_MS, now);
        let bar = Rect::from_min_max(
            pos2(
                g.right().max(x + if live { 40.0 } else { 80.0 }) + 16.0,
                cy - 14.0,
            ),
            pos2(right, cy + 14.0),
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
        // Playhead: red at now when live.
        let px = to_x(pos);
        let head = if live { ALERT } else { ACCENT };
        p.vline(px, bar.y_range(), Stroke::new(1.5, head));
        p.circle_filled(pos2(px, cy), 4.0, head);
        // Hover hint and click to seek (or to start replaying).
        let resp = ui.interact(bar, id.with("bar"), Sense::click_and_drag());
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
            if resp.clicked() || resp.drag_stopped() {
                seek_to = Some(h);
            }
        }
        if live {
            if let Some(t) = seek_to {
                act = Some(TimelineAct::From(t.min(now - 2_000.0)));
            }
        } else if let Some(r) = &mut self.replay {
            if toggle {
                r.set_playing(!playing);
            }
            if let Some(t) = seek_to {
                if t >= now - 1_000.0 {
                    act = Some(TimelineAct::Live);
                } else {
                    r.seek(t);
                }
            }
        }
        act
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

/// `?note=ID` from a notification's link; taken out of the address bar.
fn note_param() -> Option<String> {
    let w = web_sys::window()?;
    let search = w.location().search().ok()?;
    let id = web_sys::UrlSearchParams::new_with_str(&search)
        .ok()?
        .get("note")
        .filter(|id| !id.is_empty())?;
    let rest = crate::without_param(&search, "note");
    if let (Ok(h), Ok(path)) = (w.history(), w.location().pathname()) {
        let _ = h.replace_state_with_url(
            &wasm_bindgen::JsValue::NULL,
            "",
            Some(&format!("{path}{rest}")),
        );
    }
    Some(id)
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
            // "Hi Argus": the fridge and computers listen for the wake word
            // (if it's on in Settings > Voice); phones use the Talk button.
            if fridge || self.phones.is_admin() {
                super::voice::listen(self.token.as_deref());
            }
            if fridge {
                self.go(ctx, &rs, Place::Home);
            }
        }
        // A call started by the wake word shows on Today, wherever we were.
        if self.kind_checked && self.place() != Place::Home && super::voice::now().active() {
            self.go(ctx, &rs, Place::Home);
        }
        // Where to go first, once the cameras are in: a notification's
        // replay, or the place we were last time.
        if matches!(*self.cameras.borrow(), Cameras::Loaded(_))
            && let Some(p) = self.pending_place.take()
        {
            let p = if self.open_at.is_some() {
                Place::Cameras
            } else {
                p
            };
            self.go(ctx, &rs, p);
        }
        let touched = ctx.input(|i| i.pointer.any_pressed() || i.pointer.is_moving());
        if touched {
            self.last_touch_ms = now_ms();
        }
        if self.fridge_device && !self.today && now_ms() - self.last_touch_ms > FRIDGE_IDLE_MS {
            self.go(ctx, &rs, Place::Home);
        }
        // A visitor at the doorbell: their camera, live, over everything.
        let visitor = if self.today || self.fridge_device {
            self.fridge.visitor_camera()
        } else {
            None
        };
        if visitor.is_some() && !self.today {
            self.go(ctx, &rs, Place::Home);
        }
        let stale = match (&visitor, &self.visitor_tile) {
            (Some(c), Some(t)) => {
                t.camera != *c || (t.failed() && now_ms() - t.opened_ms > RECONNECT_MS)
            }
            (None, Some(_)) => true,
            _ => false,
        };
        if stale && let Some(mut t) = self.visitor_tile.take() {
            self.stills.keep(&rs, &mut t);
        }
        if let (Some(c), None) = (&visitor, &self.visitor_tile) {
            self.visitor_tile = Some(Tile::open(ctx, c, "sub", self.token.as_deref()));
        }
        if let Some(t) = &mut self.visitor_tile {
            t.update(&rs);
        }
        if self.garage.take_want_zigbee() {
            self.open_setting(ctx, &rs, Setting::Zigbee);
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

        // The nav: a rail, a header and tab bar, or the fridge's dock.
        let signed_in = matches!(*self.cameras.borrow(), Cameras::Loaded(_));
        let shell = nav::shell(ctx.content_rect().width(), self.fridge_device);
        let here = self.place();
        // Night and a visitor at the door take the fridge's whole screen.
        let bare = here == Place::Home
            && (visitor.is_some() || (self.fridge_device && self.fridge.is_night()));
        let inset = nav::safe_bottom();
        nav::clear_buttons();
        let mut act: Option<NavAction> = None;
        if signed_in && !bare {
            let who = self.who();
            match shell {
                Shell::Rail => {
                    let rows = self.setting_rows();
                    let status = self.rail_status();
                    let open = self.open_setting_now();
                    egui::Panel::left("rail")
                        .exact_size(nav::RAIL_W)
                        .resizable(false)
                        .show_separator_line(false)
                        .frame(egui::Frame::NONE.fill(BG))
                        .show(ui, |ui| {
                            act = nav::rail(ui, here, &rows, open, &status, &who);
                        });
                }
                Shell::Tabs => {
                    egui::Panel::bottom("tabs")
                        .exact_size(nav::TABS_H + inset)
                        .show_separator_line(false)
                        .frame(egui::Frame::NONE.fill(BG))
                        .show(ui, |ui| {
                            act = nav::tabs(ui, here, inset);
                        });
                    egui::Panel::top("header")
                        .exact_size(nav::HEADER_H)
                        .show_separator_line(false)
                        .frame(egui::Frame::NONE.fill(BG))
                        .show(ui, |ui| {
                            if let Some(a) = nav::header(ui, here.label(), &who) {
                                act = Some(a);
                            }
                        });
                }
                Shell::Dock => {
                    let talk = self.fridge.voice_on();
                    let garage = self.garage.pill();
                    egui::Panel::bottom("dock")
                        .exact_size(nav::DOCK_H)
                        .show_separator_line(false)
                        .frame(egui::Frame::NONE.fill(BG))
                        .show(ui, |ui| {
                            act = nav::dock(ui, here, talk, garage);
                        });
                }
            }
            // The fridge's Home and dock already show the door.
            let quiet = shell == Shell::Dock && here == Place::Home;
            if let Some(a) = self.attention().filter(|_| !quiet) {
                egui::Panel::top("strip")
                    .exact_size(nav::STRIP_H)
                    .show_separator_line(false)
                    .frame(egui::Frame::NONE.fill(BG))
                    .show(ui, |ui| {
                        if let Some(x) = nav::strip(ui, &a) {
                            act = Some(x);
                        }
                    });
            }
        }
        let mut tl = None;
        if signed_in && here == Place::Cameras {
            egui::Panel::bottom("timeline")
                .exact_size(TIMELINE_H)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(BG))
                .show(ui, |ui| tl = self.timeline(ui));
        }
        match tl {
            Some(TimelineAct::From(t)) => {
                let focus = self.focus;
                self.start_replay(ctx, &rs, t);
                self.set_focus(focus);
            }
            Some(TimelineAct::Live) => {
                let focus = self.focus;
                self.stop_replay(&rs);
                self.focus = focus;
            }
            None => {}
        }
        let mut search_act = None;
        let mut alert_act = None;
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
                    let mut video = self.visitor_tile.as_mut().and_then(|t| t.view().texture);
                    let mut age = None;
                    if video.is_none()
                        && let Some(t) = &self.visitor_tile
                        && let Some(h) = self.stills.get(&t.camera)
                    {
                        video = Some(h.texture);
                        age = Some(still_label(now_ms() - h.at_ms));
                    }
                    self.fridge.visitor_age = age;
                    let fridge = self.fridge_device;
                    let action = self
                        .fridge
                        .ui(ui, full, self.garage.pill(), admin, fridge, video);
                    match action {
                        Some(FridgeAction::Garage) => {
                            self.open_setting(ui.ctx(), &rs, Setting::Garage);
                        }
                        Some(FridgeAction::Lists(reminders)) => {
                            self.plans_tab = 1;
                            self.go(ui.ctx(), &rs, Place::Plans);
                            if reminders {
                                self.lists.show(self.token.clone(), ui.ctx(), true);
                            }
                        }
                        Some(FridgeAction::Calendar) => {
                            self.plans_tab = 0;
                            self.go(ui.ctx(), &rs, Place::Plans);
                        }
                        Some(FridgeAction::Face(id, name, colour)) => {
                            self.enrol.open(&id, &name, colour, self.token.clone());
                        }
                        Some(FridgeAction::Voice(id, name, colour)) => {
                            self.voice_enrol
                                .open(&id, &name, colour, self.token.clone());
                        }
                        None => {}
                    }
                    return;
                }
                if self.page != Page::None {
                    let full = ui.max_rect().expand(GAP);
                    let token = self.token.clone();
                    let (labels, on) = match self.page {
                        Page::Plans => (["Calendar", "Lists"], self.plans_tab),
                        _ => (["Events", "Alerts"], self.activity_tab),
                    };
                    let seg = Rect::from_min_max(
                        pos2(full.left(), full.top() + 6.0),
                        pos2(full.right(), full.top() + 48.0),
                    );
                    if let Some(i) = nav::segments(ui, seg, &labels, on) {
                        if self.page == Page::Plans {
                            self.plans_tab = i;
                            self.open_plans_tab(ui.ctx());
                        } else {
                            self.activity_tab = i;
                            self.open_activity_tab(ui.ctx());
                        }
                    }
                    let w = full.width().min(PAGE_W);
                    let body = Rect::from_min_max(
                        pos2(full.center().x - w / 2.0, seg.bottom() + 4.0),
                        pos2(full.center().x + w / 2.0, full.bottom()),
                    );
                    let admin = self.phones.is_admin();
                    match (self.page, on) {
                        (Page::Plans, 0) => self.plans.ui(ui, body, token),
                        (Page::Plans, _) => self.lists.ui(ui, body, token),
                        (_, 0) => search_act = self.search.ui(ui, body, token),
                        _ => alert_act = self.alerts.ui(ui, body, token, admin),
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
                            act = Some(NavAction::Camera(camera));
                        }
                        Some(MapAction::Replay { camera, t_ms }) => {
                            self.go(ui.ctx(), &rs, Place::Cameras);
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
        // An event picked in Activity: replay it.
        if let Some(SearchAction::Replay { camera, t_ms }) = search_act {
            let t = t_ms - 3000.0;
            self.go(ctx, &rs, Place::Cameras);
            let names = self.camera_names();
            self.start_replay(ctx, &rs, t);
            self.set_focus(names.iter().position(|n| *n == camera));
        }
        // A tapped notification, in full, whichever screen we were on.
        if let Some(AlertAction::Open(id)) = alert_act {
            self.open_note = Some(id);
        }
        if let Some(id) = super::note::tapped() {
            self.open_note = Some(id);
        }
        if signed_in && let Some(id) = self.open_note.take() {
            self.note.show(&id, self.token.clone(), ctx);
        }
        match self.note.ui(ctx, inset) {
            Some(About::Replay { camera, t_ms }) => self.open_at = Some((t_ms, camera)),
            Some(About::Garage) => self.open_setting(ctx, &rs, Setting::Garage),
            Some(About::Spend) => self.open_setting(ctx, &rs, Setting::Spend),
            Some(About::Nothing) | None => {}
        }
        // Opened from a notification: replay that event once cameras are in.
        if let Some((t, camera)) = self.open_at.clone()
            && signed_in
        {
            self.open_at = None;
            self.go(ctx, &rs, Place::Cameras);
            let names = self.camera_names();
            self.start_replay(ctx, &rs, t - 3000.0);
            self.set_focus(names.iter().position(|n| *n == camera));
        }

        // Settings panels, over the content (whole screen on phones).
        let panel = |w: f32| -> Rect {
            let c = ctx.content_rect();
            match shell {
                Shell::Tabs => c,
                Shell::Rail => {
                    let left = (c.right() - w).max(c.left() + nav::RAIL_W);
                    Rect::from_min_max(pos2(left, c.top()), c.max)
                }
                Shell::Dock => Rect::from_min_max(
                    pos2((c.right() - w).max(c.left()), c.top()),
                    pos2(c.right(), c.bottom() - nav::DOCK_H),
                ),
            }
        };
        let token = self.token.clone();
        if self.zigbee.is_open() {
            let r = panel(super::zigbee::WIDTH);
            egui::Area::new(egui::Id::unique("argus-zigbee"))
                .order(egui::Order::Foreground)
                .fixed_pos(r.min)
                .show(ctx, |ui| {
                    ui.set_min_size(r.size());
                    self.zigbee.ui(ui, r, token.clone());
                });
        }
        if self.assistants.is_open() {
            let r = panel(super::assistants::WIDTH);
            egui::Area::new(egui::Id::unique("argus-assistants"))
                .order(egui::Order::Foreground)
                .fixed_pos(r.min)
                .show(ctx, |ui| {
                    ui.set_min_size(r.size());
                    self.assistants.ui(ui, r, token.clone(), now_ms());
                });
        }
        if self.spend.is_open() {
            let r = panel(super::spend::WIDTH);
            egui::Area::new(egui::Id::unique("argus-spend"))
                .order(egui::Order::Foreground)
                .fixed_pos(r.min)
                .show(ctx, |ui| {
                    ui.set_min_size(r.size());
                    self.spend.ui(ui, r, token.clone());
                });
        }
        if self.storage.is_open() {
            let r = panel(super::storage::WIDTH);
            egui::Area::new(egui::Id::unique("argus-storage"))
                .order(egui::Order::Foreground)
                .fixed_pos(r.min)
                .show(ctx, |ui| {
                    ui.set_min_size(r.size());
                    self.storage.ui(ui, r, token.clone());
                });
        }
        if self.zones.is_open() {
            let r = panel(super::zones::WIDTH);
            egui::Area::new(egui::Id::unique("argus-zones"))
                .order(egui::Order::Foreground)
                .fixed_pos(r.min)
                .show(ctx, |ui| {
                    ui.set_min_size(r.size());
                    self.zones.ui(ui, r, token.clone());
                });
        }
        if self.garage.is_open() {
            let r = panel(super::garage::WIDTH);
            let video = self.garage_tile.as_mut().and_then(|t| t.view().texture);
            egui::Area::new(egui::Id::unique("argus-garage"))
                .order(egui::Order::Foreground)
                .fixed_pos(r.min)
                .show(ctx, |ui| {
                    ui.set_min_size(r.size());
                    self.garage.ui(ui, r, token.clone(), video);
                });
        }
        if self.family.is_open() {
            let r = panel(super::family::WIDTH);
            egui::Area::new(egui::Id::unique("argus-family"))
                .order(egui::Order::Foreground)
                .fixed_pos(r.min)
                .show(ctx, |ui| {
                    ui.set_min_size(r.size());
                    self.family.ui(ui, r, token.clone());
                });
            if let Some((id, name, colour)) = self.family.take_enrol() {
                self.enrol.open(&id, &name, colour, token.clone());
            }
            if let Some((id, name, colour)) = self.family.take_voice_enrol() {
                self.voice_enrol.open(&id, &name, colour, token.clone());
            }
        }
        if self.enrol.is_open() && self.enrol.ui(ctx, ctx.content_rect()) && self.family.is_open() {
            self.family.refresh(token.clone(), ctx);
        }
        if self.voice_enrol.is_open()
            && self.voice_enrol.ui(ctx, ctx.content_rect())
            && self.family.is_open()
        {
            self.family.refresh(token.clone(), ctx);
        }
        if self.lists.changes() != self.lists_seen {
            self.lists_seen = self.lists.changes();
            self.fridge.poke_calendar();
        }
        if self.plans.changes() != self.plans_seen {
            self.plans_seen = self.plans.changes();
            self.fridge.poke_calendar();
        }

        // Settings sheet (phones), the palette, and keys.
        if signed_in && self.sheet {
            let rows = self.setting_rows();
            let who = self.who();
            let (a, close) = nav::sheet(ctx, &who, &rows, inset);
            if close {
                self.sheet = false;
            }
            if a.is_some() {
                act = a;
            }
        }
        if signed_in && shell != Shell::Dock {
            if Palette::hotkey(ctx) {
                if self.palette.open {
                    self.palette.open = false;
                } else {
                    self.palette.show();
                }
            }
            let targets = self.targets();
            if let Some(a) = self.palette.ui(ctx, &targets) {
                act = Some(a);
            }
            let free = !self.palette.open
                && !self.sheet
                && ctx.memory(|m| m.focused().is_none())
                && shell == Shell::Rail;
            if free {
                let keys = [
                    egui::Key::Num1,
                    egui::Key::Num2,
                    egui::Key::Num3,
                    egui::Key::Num4,
                    egui::Key::Num5,
                ];
                for (k, p) in keys.into_iter().zip(Place::ALL) {
                    if ctx.input(|i| i.key_pressed(k) && i.modifiers.is_none()) {
                        act = Some(NavAction::Go(p));
                    }
                }
            }
        }
        if let Some(a) = act {
            self.nav_action(ctx, &rs, a);
        }
        // Keep the stats readout fresh even without new frames.
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }
}
