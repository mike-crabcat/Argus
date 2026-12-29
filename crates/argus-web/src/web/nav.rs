//! Getting around: five places (Home, Plans, Cameras, Map, Activity) that
//! are the same on every screen, and Settings behind your initial.
//!
//! * Phones and narrow windows: a title header and a bottom tab bar; your
//!   initial (top right) opens the Settings sheet.
//! * Computers and wide tablets: a left rail with the places, Settings
//!   under them and live status at the foot; Ctrl/⌘K opens a palette that
//!   goes anywhere; keys 1–5 switch places.
//! * The fridge tablet: a big dock (Home, Plans, Talk, Cameras, Garage).
//! * One attention strip when something needs you, otherwise nothing.

use std::cell::RefCell;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Key, Modifiers, Painter, Pos2, Rect, Sense, Stroke,
    StrokeKind, pos2, vec2,
};

use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEMP_WARM, TEXT, TEXT_2, TEXT_3};

/// The rail's width on wide screens.
pub const RAIL_W: f32 = 212.0;
/// The phone header (title and initial).
pub const HEADER_H: f32 = 52.0;
/// The phone tab bar, above the home indicator.
pub const TABS_H: f32 = 56.0;
/// The fridge dock.
pub const DOCK_H: f32 = 92.0;
/// The attention strip.
pub const STRIP_H: f32 = 48.0;
/// Below this width the rail gives way to the tab bar.
pub const RAIL_MIN_WIDTH: f32 = 820.0;

thread_local! {
    /// Nav buttons drawn last frame, for scripts: (key, [x, y, w, h]).
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

pub fn buttons() -> Vec<(String, [f32; 4])> {
    BUTTONS.with(|b| b.borrow().clone())
}

pub fn clear_buttons() {
    BUTTONS.with(|b| b.borrow_mut().clear());
}

pub fn remember(key: &str, r: Rect) {
    BUTTONS.with(|b| {
        b.borrow_mut()
            .push((key.to_owned(), [r.min.x, r.min.y, r.width(), r.height()]))
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Place {
    #[default]
    Home,
    Plans,
    Cameras,
    Map,
    Activity,
}

impl Place {
    pub const ALL: [Place; 5] = [
        Place::Home,
        Place::Plans,
        Place::Cameras,
        Place::Map,
        Place::Activity,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Place::Home => "Home",
            Place::Plans => "Plans",
            Place::Cameras => "Cameras",
            Place::Map => "Map",
            Place::Activity => "Activity",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Place::Home => "home",
            Place::Plans => "plans",
            Place::Cameras => "cameras",
            Place::Map => "map",
            Place::Activity => "activity",
        }
    }

    pub fn from_key(k: &str) -> Option<Place> {
        Place::ALL.into_iter().find(|p| p.key() == k)
    }

    fn icon(self) -> Icon {
        match self {
            Place::Home => Icon::Home,
            Place::Plans => Icon::Calendar,
            Place::Cameras => Icon::Camera,
            Place::Map => Icon::Plan,
            Place::Activity => Icon::Bell,
        }
    }
}

/// How the screen is laid out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shell {
    Rail,
    Tabs,
    Dock,
}

pub fn shell(width: f32, fridge: bool) -> Shell {
    if fridge {
        Shell::Dock
    } else if width >= RAIL_MIN_WIDTH {
        Shell::Rail
    } else {
        Shell::Tabs
    }
}

/// Things that live in Settings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Setting {
    Garage,
    Zigbee,
    House,
    Family,
    Calendar,
    Phones,
    Voice,
    Spend,
    /// Other agents that may use this house.
    Assistants,
    /// What the recordings take, and the room left.
    Storage,
    Stats,
    SignOut,
    /// Teach Argus this phone's person's face.
    Face,
    /// Teach Argus this phone's person's voice.
    VoicePrint,
    /// What makes events on each camera: kinds, zones, limits.
    Detection,
}

impl Setting {
    pub fn label(self) -> &'static str {
        match self {
            Setting::Garage => "Garage door",
            Setting::Zigbee => "Zigbee devices",
            Setting::House => "House",
            Setting::Family => "Family",
            Setting::Calendar => "Calendar",
            Setting::Voice => "Voice",
            Setting::Phones => "Phones & tablets",
            Setting::Spend => "Agent spend",
            Setting::Assistants => "Assistants",
            Setting::Storage => "Storage",
            Setting::Stats => "Video stats",
            Setting::SignOut => "Sign out",
            Setting::Face => "Your face",
            Setting::VoicePrint => "Your voice",
            Setting::Detection => "Detection",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Setting::Garage => "set-garage",
            Setting::Zigbee => "set-zigbee",
            Setting::House => "set-house",
            Setting::Family => "set-family",
            Setting::Calendar => "set-calendar",
            Setting::Voice => "set-voice",
            Setting::Phones => "set-phones",
            Setting::Spend => "set-spend",
            Setting::Assistants => "set-assistants",
            Setting::Storage => "set-storage",
            Setting::Stats => "set-stats",
            Setting::SignOut => "sign-out",
            Setting::Face => "set-face",
            Setting::VoicePrint => "set-voiceprint",
            Setting::Detection => "set-detection",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Setting::Garage => Icon::Garage,
            Setting::Zigbee => Icon::Zigbee,
            Setting::House => Icon::Home,
            Setting::Family => Icon::People,
            Setting::Calendar => Icon::Calendar,
            Setting::Voice => Icon::Mic,
            Setting::Phones => Icon::Phone,
            Setting::Spend => Icon::Coin,
            Setting::Assistants => Icon::Robot,
            Setting::Storage => Icon::Disk,
            Setting::Stats => Icon::Chip,
            Setting::SignOut => Icon::Exit,
            Setting::Face => Icon::People,
            Setting::VoicePrint => Icon::Mic,
            Setting::Detection => Icon::Camera,
        }
    }

    /// Which section of the sheet it sits in.
    fn group(self) -> &'static str {
        match self {
            Setting::Garage | Setting::Zigbee | Setting::House | Setting::Detection => "HOUSE",
            Setting::Family
            | Setting::Calendar
            | Setting::Phones
            | Setting::Face
            | Setting::VoicePrint => "FAMILY",
            Setting::Voice | Setting::Assistants | Setting::Spend => "AGENT",
            Setting::Storage | Setting::Stats | Setting::SignOut => "SYSTEM",
        }
    }
}

/// What the person asked for.
#[derive(Clone, PartialEq, Debug)]
pub enum NavAction {
    Go(Place),
    Open(Setting),
    /// The Settings sheet (phones).
    Sheet,
    Palette,
    Talk,
    /// A camera, live, full window.
    Camera(String),
    /// Activity, searching for this.
    Search(String),
}

/// One row of a Settings list, with the value shown on its right.
pub struct SettingRow {
    pub setting: Setting,
    pub value: String,
    pub value_colour: Color32,
}

/// Who's signed in, for the initial and the sheet's heading.
pub struct Who {
    pub initial: String,
    pub name: String,
    pub line: String,
    pub colour: Color32,
}

/// Something that needs you, for the strip.
#[derive(Clone)]
pub struct Attention {
    pub text: String,
    pub detail: String,
    pub button: &'static str,
    pub action: NavAction,
    pub colour: Color32,
}

/// What the rail shows at its foot.
pub struct Status {
    pub rows: Vec<(String, String, Color32)>,
    pub build: Option<String>,
}

// ---- icons ---------------------------------------------------------------

#[derive(Clone, Copy)]
enum Icon {
    Home,
    Calendar,
    Camera,
    Plan,
    Bell,
    Garage,
    Zigbee,
    People,
    Phone,
    Coin,
    Chip,
    Disk,
    Exit,
    Mic,
    Robot,
    Search,
    Gear,
}

/// A line icon about `s` across, centred on `c`.
fn icon(p: &Painter, which: Icon, c: Pos2, s: f32, col: Color32) {
    let k = s / 24.0;
    let pt = |x: f32, y: f32| c + vec2((x - 12.0) * k, (y - 12.0) * k);
    let st = Stroke::new(1.6 * k.max(0.8), col);
    let line = |pts: &[(f32, f32)]| {
        p.add(egui::Shape::line(
            pts.iter().map(|&(x, y)| pt(x, y)).collect(),
            st,
        ));
    };
    let rect = |x0: f32, y0: f32, x1: f32, y1: f32, r: f32| {
        p.rect_stroke(
            Rect::from_min_max(pt(x0, y0), pt(x1, y1)),
            CornerRadius::same((r * k) as u8),
            st,
            StrokeKind::Middle,
        );
    };
    match which {
        Icon::Home => {
            line(&[
                (3.5, 11.0),
                (12.0, 3.8),
                (20.5, 11.0),
                (20.5, 20.5),
                (14.5, 20.5),
                (14.5, 14.5),
                (9.5, 14.5),
                (9.5, 20.5),
                (3.5, 20.5),
                (3.5, 11.0),
            ]);
        }
        Icon::Calendar => {
            rect(3.5, 5.0, 20.5, 20.5, 2.5);
            line(&[(3.5, 9.5), (20.5, 9.5)]);
            line(&[(8.0, 3.0), (8.0, 6.5)]);
            line(&[(16.0, 3.0), (16.0, 6.5)]);
            for (x, y) in [
                (8.0, 13.5),
                (12.0, 13.5),
                (16.0, 13.5),
                (8.0, 17.0),
                (12.0, 17.0),
            ] {
                p.circle_filled(pt(x, y), 1.0 * k, col);
            }
        }
        Icon::Camera => {
            rect(2.5, 6.5, 16.0, 17.5, 2.5);
            line(&[(16.0, 10.5), (21.5, 7.5), (21.5, 16.5), (16.0, 13.5)]);
        }
        Icon::Plan => {
            rect(3.0, 3.5, 21.0, 20.5, 1.5);
            line(&[(3.0, 11.0), (10.0, 11.0), (10.0, 20.5)]);
            line(&[(10.0, 3.5), (10.0, 7.5)]);
            line(&[(14.0, 11.0), (21.0, 11.0)]);
            line(&[(14.0, 11.0), (14.0, 15.0)]);
        }
        Icon::Bell => {
            line(&[
                (3.0, 17.0),
                (5.5, 14.5),
                (6.0, 9.0),
                (8.0, 5.2),
                (12.0, 3.8),
                (16.0, 5.2),
                (18.0, 9.0),
                (18.5, 14.5),
                (21.0, 17.0),
                (3.0, 17.0),
            ]);
            line(&[(10.0, 20.0), (12.0, 21.0), (14.0, 20.0)]);
        }
        Icon::Garage => {
            line(&[
                (3.0, 20.5),
                (3.0, 9.5),
                (12.0, 4.0),
                (21.0, 9.5),
                (21.0, 20.5),
            ]);
            line(&[(6.5, 20.5), (6.5, 12.0), (17.5, 12.0), (17.5, 20.5)]);
            line(&[(6.5, 15.0), (17.5, 15.0)]);
            line(&[(6.5, 17.8), (17.5, 17.8)]);
        }
        Icon::Zigbee => {
            p.circle_stroke(c, 9.0 * k, st);
            line(&[(7.5, 8.5), (16.5, 8.5), (7.5, 15.5), (16.5, 15.5)]);
        }
        Icon::People => {
            p.circle_stroke(pt(9.0, 8.0), 3.5 * k, st);
            line(&[
                (2.5, 20.0),
                (4.5, 15.5),
                (9.0, 13.5),
                (13.5, 15.5),
                (15.5, 20.0),
            ]);
            line(&[(16.0, 4.8), (18.5, 7.5), (16.0, 11.2)]);
            line(&[(18.5, 14.0), (21.5, 20.0)]);
        }
        Icon::Phone => {
            rect(6.5, 2.5, 17.5, 21.5, 2.5);
            line(&[(11.0, 18.5), (13.0, 18.5)]);
        }
        Icon::Coin => {
            p.circle_stroke(c, 9.0 * k, st);
            p.text(
                c,
                Align2::CENTER_CENTER,
                "$",
                theme::semibold(12.0 * k),
                col,
            );
        }
        Icon::Chip => {
            rect(5.0, 5.0, 19.0, 19.0, 2.0);
            for v in [9.0, 15.0] {
                line(&[(v, 2.5), (v, 5.0)]);
                line(&[(v, 19.0), (v, 21.5)]);
                line(&[(2.5, v), (5.0, v)]);
                line(&[(19.0, v), (21.5, v)]);
            }
        }
        Icon::Disk => {
            rect(3.5, 5.0, 20.5, 19.0, 2.5);
            line(&[(3.5, 13.0), (20.5, 13.0)]);
            line(&[(7.0, 16.0), (12.0, 16.0)]);
            p.circle_filled(pt(16.8, 16.0), 1.2 * k, col);
        }
        Icon::Exit => {
            line(&[(9.0, 3.5), (4.5, 3.5), (4.5, 20.5), (9.0, 20.5)]);
            line(&[(15.5, 7.5), (20.5, 12.0), (15.5, 16.5)]);
            line(&[(20.5, 12.0), (9.5, 12.0)]);
        }
        Icon::Mic => {
            rect(9.0, 2.5, 15.0, 14.5, 3.0);
            line(&[
                (5.0, 11.0),
                (6.0, 14.5),
                (9.0, 17.2),
                (12.0, 18.0),
                (15.0, 17.2),
                (18.0, 14.5),
                (19.0, 11.0),
            ]);
            line(&[(12.0, 18.0), (12.0, 21.5)]);
        }
        Icon::Robot => {
            rect(4.0, 8.0, 20.0, 19.5, 3.0);
            line(&[(12.0, 8.0), (12.0, 4.5)]);
            line(&[(9.5, 16.2), (14.5, 16.2)]);
            p.circle_filled(pt(12.0, 3.8), 1.3 * k, col);
            for x in [8.8, 15.2] {
                p.circle_filled(pt(x, 12.6), 1.2 * k, col);
            }
        }
        Icon::Search => {
            p.circle_stroke(pt(11.0, 11.0), 6.5 * k, st);
            line(&[(16.0, 16.0), (20.5, 20.5)]);
        }
        Icon::Gear => {
            p.circle_stroke(c, 3.2 * k, st);
            p.circle_stroke(c, 7.0 * k, st);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                let d = vec2(a.cos(), a.sin());
                p.line_segment(
                    [c + d * 7.0 * k, c + d * 9.8 * k],
                    Stroke::new(2.2 * k, col),
                );
            }
        }
    }
}

/// The round initial that opens Settings.
fn avatar(p: &Painter, c: Pos2, r: f32, who: &Who, hot: bool) {
    p.circle_filled(c, r, Color32::from_rgb(0x15, 0x1A, 0x22));
    p.circle_stroke(
        c,
        r - 0.75,
        Stroke::new(1.5, if hot { TEXT } else { who.colour }),
    );
    p.text(
        c,
        Align2::CENTER_CENTER,
        &who.initial,
        theme::semibold(r * 0.85),
        who.colour,
    );
}

// ---- rail ----------------------------------------------------------------

/// The left rail on wide screens: places, Settings, status, who.
pub fn rail(
    ui: &mut egui::Ui,
    here: Place,
    settings: &[SettingRow],
    open: Option<Setting>,
    status: &Status,
    who: &Who,
) -> Option<NavAction> {
    let area = ui.max_rect();
    let p = ui.painter().clone();
    p.rect_filled(area, CornerRadius::ZERO, BG);
    p.vline(area.right() - 0.5, area.y_range(), Stroke::new(1.0, LINE));
    let id = ui.scope_id();
    let mut act = None;
    let x0 = area.left() + 10.0;
    let w = area.width() - 20.0;

    // Name and build.
    let name = p.text(
        pos2(x0 + 10.0, area.top() + 28.0),
        Align2::LEFT_CENTER,
        "Argus",
        theme::semibold(17.0),
        TEXT,
    );
    if let Some(b) = &status.build {
        p.text(
            pos2(name.right() + 8.0, area.top() + 29.0),
            Align2::LEFT_CENTER,
            b,
            theme::mono(10.5),
            TEXT_3,
        );
    }

    // The palette opener: looks like a search box.
    let sr = Rect::from_min_size(pos2(x0, area.top() + 52.0), vec2(w, 32.0));
    let resp = ui.interact(sr, id.with("palette"), Sense::click());
    remember("palette", sr);
    p.rect_filled(sr, CornerRadius::same(9), SURFACE);
    p.rect_stroke(
        sr,
        CornerRadius::same(9),
        Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
        StrokeKind::Inside,
    );
    icon(
        &p,
        Icon::Search,
        pos2(sr.left() + 16.0, sr.center().y),
        15.0,
        TEXT_3,
    );
    p.text(
        pos2(sr.left() + 30.0, sr.center().y),
        Align2::LEFT_CENTER,
        "Go to…",
        theme::regular(13.0),
        TEXT_3,
    );
    p.text(
        pos2(sr.right() - 10.0, sr.center().y),
        Align2::RIGHT_CENTER,
        if mac() { "⌘K" } else { "Ctrl K" },
        theme::mono(10.5),
        TEXT_3,
    );
    if resp.clicked() {
        act = Some(NavAction::Palette);
    }

    // On shorter screens the rows close up, so that the foot still fits.
    let foot_h = 20.0 * status.rows.len() as f32 + 58.0;
    let shown = settings
        .iter()
        .filter(|s| s.setting != Setting::SignOut)
        .count();
    let gap = if settings.is_empty() { 0.0 } else { 50.0 };
    let room = area.bottom() - foot_h - 9.0 - gap - (sr.bottom() + 14.0);
    let row_h = (room / (Place::ALL.len() + shown) as f32 - 2.0).clamp(27.0, 36.0);

    let row = |ui: &mut egui::Ui,
               y: f32,
               key: &str,
               ic: Icon,
               label: &str,
               on: bool,
               right: Option<(String, Color32)>|
     -> (bool, f32) {
        let r = Rect::from_min_size(pos2(x0, y), vec2(w, row_h));
        let resp = ui.interact(r, id.with(key), Sense::click());
        remember(key, r);
        if on {
            p.rect_filled(
                r,
                CornerRadius::same(9),
                Color32::from_rgb(0x16, 0x19, 0x1F),
            );
        } else if resp.hovered() {
            p.rect_filled(r, CornerRadius::same(9), SURFACE);
        }
        let col = if on { TEXT } else { TEXT_2 };
        icon(
            &p,
            ic,
            pos2(r.left() + 20.0, r.center().y),
            19.0,
            if on { ACCENT } else { TEXT_2 },
        );
        p.text(
            pos2(r.left() + 40.0, r.center().y),
            Align2::LEFT_CENTER,
            label,
            theme::regular(14.0),
            col,
        );
        if let Some((t, c)) = right {
            p.text(
                pos2(r.right() - 10.0, r.center().y),
                Align2::RIGHT_CENTER,
                t,
                theme::mono(11.0),
                c,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        (resp.clicked(), r.bottom() + 2.0)
    };

    let mut y = sr.bottom() + 14.0;
    for (i, pl) in Place::ALL.into_iter().enumerate() {
        let (clicked, ny) = row(
            ui,
            y,
            pl.key(),
            pl.icon(),
            pl.label(),
            pl == here && open.is_none(),
            Some((format!("{}", i + 1), TEXT_3)),
        );
        if clicked {
            act = Some(NavAction::Go(pl));
        }
        y = ny;
    }

    if !settings.is_empty() {
        // A clear break, then the heading with its gear.
        p.hline(x0..=x0 + w, y + 10.5, Stroke::new(1.0, LINE));
        icon(&p, Icon::Gear, pos2(x0 + 20.0, y + 32.0), 17.0, TEXT_2);
        p.text(
            pos2(x0 + 40.0, y + 32.0),
            Align2::LEFT_CENTER,
            "Settings",
            theme::semibold(13.0),
            TEXT_2,
        );
        y += 50.0;
        for s in settings {
            if s.setting == Setting::SignOut {
                continue;
            }
            let (clicked, ny) = row(
                ui,
                y,
                s.setting.key(),
                s.setting.icon(),
                s.setting.label(),
                open == Some(s.setting),
                (!s.value.is_empty()).then(|| (s.value.clone(), s.value_colour)),
            );
            if clicked {
                act = Some(NavAction::Open(s.setting));
            }
            y = ny;
        }
    }

    // The foot: status, then who's signed in.
    let mut fy = area.bottom() - foot_h;
    if fy > y + 8.0 {
        p.hline(pos2(x0, fy).x..=x0 + w, fy - 0.5, Stroke::new(1.0, LINE));
        fy += 12.0;
        for (k, v, c) in &status.rows {
            p.text(
                pos2(x0 + 10.0, fy + 8.0),
                Align2::LEFT_CENTER,
                k,
                theme::regular(12.5),
                TEXT_2,
            );
            p.text(
                pos2(x0 + w - 10.0, fy + 8.0),
                Align2::RIGHT_CENTER,
                v,
                theme::regular(12.5),
                *c,
            );
            fy += 20.0;
        }
        fy += 6.0;
        let ar = Rect::from_min_size(pos2(x0, fy), vec2(w, 30.0));
        avatar(&p, pos2(ar.left() + 20.0, ar.center().y), 11.0, who, false);
        p.text(
            pos2(ar.left() + 38.0, ar.center().y),
            Align2::LEFT_CENTER,
            &who.name,
            theme::regular(13.0),
            TEXT,
        );
        if settings.iter().any(|s| s.setting == Setting::SignOut) {
            let g = p.layout_no_wrap("Sign out".into(), theme::regular(12.5), TEXT_3);
            let so = Rect::from_center_size(
                pos2(ar.right() - 10.0 - g.size().x / 2.0, ar.center().y),
                g.size() + vec2(8.0, 8.0),
            );
            let resp = ui.interact(so, id.with("sign-out"), Sense::click());
            remember("sign-out", so);
            p.galley(
                so.center() - g.size() / 2.0,
                g,
                if resp.hovered() { ALERT } else { TEXT_3 },
            );
            if resp.clicked() {
                act = Some(NavAction::Open(Setting::SignOut));
            }
        }
    }
    act
}

// ---- phone header and tabs -----------------------------------------------

/// The phone header: the place's name, and your initial for Settings.
pub fn header(ui: &mut egui::Ui, title: &str, who: &Who) -> Option<NavAction> {
    let area = ui.max_rect();
    let p = ui.painter().clone();
    p.rect_filled(area, CornerRadius::ZERO, BG);
    p.text(
        pos2(area.left() + 18.0, area.center().y),
        Align2::LEFT_CENTER,
        title,
        theme::semibold(24.0),
        TEXT,
    );
    let c = pos2(area.right() - 32.0, area.center().y);
    let r = Rect::from_center_size(c, vec2(44.0, 44.0));
    let resp = ui.interact(r, ui.scope_id().with("me"), Sense::click());
    remember("me", r);
    avatar(&p, c, 16.0, who, resp.hovered());
    resp.clicked().then_some(NavAction::Sheet)
}

/// The phone tab bar. `inset` is the home indicator's height.
pub fn tabs(ui: &mut egui::Ui, here: Place, inset: f32) -> Option<NavAction> {
    let area = ui.max_rect();
    let p = ui.painter().clone();
    p.rect_filled(area, CornerRadius::ZERO, BG);
    p.hline(area.x_range(), area.top() + 0.5, Stroke::new(1.0, LINE));
    let bar = Rect::from_min_max(area.min, pos2(area.right(), area.bottom() - inset));
    let w = (bar.width() - 8.0) / 5.0;
    let mut act = None;
    for (i, pl) in Place::ALL.into_iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(bar.left() + 4.0 + i as f32 * w, bar.top()),
            vec2(w, bar.height()),
        );
        let resp = ui.interact(r, ui.scope_id().with(pl.key()), Sense::click());
        remember(pl.key(), r);
        let on = pl == here;
        let col = if on { ACCENT } else { TEXT_3 };
        icon(&p, pl.icon(), pos2(r.center().x, r.top() + 20.0), 22.0, col);
        p.text(
            pos2(r.center().x, r.top() + 41.0),
            Align2::CENTER_CENTER,
            pl.label(),
            theme::regular(10.5),
            if on { ACCENT } else { TEXT_2 },
        );
        if resp.clicked() {
            act = Some(NavAction::Go(pl));
        }
    }
    act
}

// ---- fridge dock ---------------------------------------------------------

/// The fridge's dock: big targets, no settings.
pub fn dock(
    ui: &mut egui::Ui,
    here: Place,
    talk: bool,
    garage: Option<(String, Color32)>,
) -> Option<NavAction> {
    let area = ui.max_rect();
    let p = ui.painter().clone();
    p.rect_filled(area, CornerRadius::ZERO, BG);
    // (key, icon, label, label colour, action, here)
    type Item = (&'static str, Icon, String, Option<Color32>, NavAction, bool);
    let mut items: Vec<Item> = vec![
        (
            "home",
            Icon::Home,
            "Home".into(),
            None,
            NavAction::Go(Place::Home),
            here == Place::Home,
        ),
        (
            "plans",
            Icon::Calendar,
            "Plans".into(),
            None,
            NavAction::Go(Place::Plans),
            here == Place::Plans,
        ),
    ];
    if talk {
        items.push((
            "talk",
            Icon::Mic,
            "Talk".into(),
            None,
            NavAction::Talk,
            false,
        ));
    }
    items.push((
        "cameras",
        Icon::Camera,
        "Cameras".into(),
        None,
        NavAction::Go(Place::Cameras),
        here == Place::Cameras,
    ));
    if let Some((state, c)) = garage {
        let warm = c != TEXT_3;
        items.push((
            "garage",
            Icon::Garage,
            if warm {
                format!("Garage {state}")
            } else {
                "Garage".into()
            },
            warm.then_some(TEMP_WARM),
            NavAction::Open(Setting::Garage),
            false,
        ));
    }
    let iw = 112.0;
    let ih = 64.0;
    let total = items.len() as f32 * (iw + 6.0) - 6.0 + 16.0;
    let dock = Rect::from_center_size(
        pos2(area.center().x, area.bottom() - 6.0 - (ih + 16.0) / 2.0),
        vec2(total, ih + 16.0),
    );
    p.rect_filled(
        dock,
        CornerRadius::same(28),
        Color32::from_rgb(0x13, 0x13, 0x16),
    );
    p.rect_stroke(
        dock,
        CornerRadius::same(28),
        Stroke::new(1.0, Color32::from_rgb(0x2E, 0x2E, 0x34)),
        StrokeKind::Inside,
    );
    let mut act = None;
    for (i, (key, ic, label, colour, action, on)) in items.into_iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(dock.left() + 8.0 + i as f32 * (iw + 6.0), dock.top() + 8.0),
            vec2(iw, ih),
        );
        let resp = ui.interact(r, ui.scope_id().with(("dock", key)), Sense::click());
        remember(key, r);
        let talk = key == "talk";
        if talk {
            p.rect_filled(r, CornerRadius::same(20), ACCENT);
        } else if on {
            p.rect_filled(
                r,
                CornerRadius::same(20),
                Color32::from_rgb(0x1A, 0x1E, 0x26),
            );
        } else if resp.hovered() {
            p.rect_filled(r, CornerRadius::same(20), SURFACE);
        }
        let col = if talk {
            BG
        } else if on {
            TEXT
        } else {
            colour.unwrap_or(TEXT_2)
        };
        icon(
            &p,
            ic,
            pos2(r.center().x, r.top() + 23.0),
            24.0,
            if on && !talk { ACCENT } else { col },
        );
        p.text(
            pos2(r.center().x, r.top() + 49.0),
            Align2::CENTER_CENTER,
            label,
            if talk {
                theme::semibold(14.0)
            } else {
                theme::regular(14.0)
            },
            col,
        );
        if resp.clicked() {
            act = Some(action);
        }
    }
    act
}

// ---- attention strip -------------------------------------------------------

/// The strip across the top of the content when something needs you.
pub fn strip(ui: &mut egui::Ui, a: &Attention) -> Option<NavAction> {
    let area = ui.max_rect();
    let p = ui.painter().clone();
    p.rect_filled(area, CornerRadius::ZERO, BG);
    let r = area.shrink2(vec2(10.0, 5.0));
    let tint = Color32::from_rgb(0x1A, 0x16, 0x0F);
    p.rect_filled(r, CornerRadius::same(10), tint);
    p.rect_stroke(
        r,
        CornerRadius::same(10),
        Stroke::new(1.0, a.colour),
        StrokeKind::Inside,
    );
    let t = p.text(
        pos2(r.left() + 14.0, r.center().y),
        Align2::LEFT_CENTER,
        &a.text,
        theme::semibold(13.5),
        a.colour,
    );
    let g = p.layout_no_wrap(a.button.into(), theme::semibold(13.0), BG);
    let b = Rect::from_center_size(
        pos2(r.right() - 8.0 - (g.size().x + 26.0) / 2.0, r.center().y),
        vec2(g.size().x + 26.0, 28.0),
    );
    if t.right() + 10.0 < b.left() - 10.0 {
        p.with_clip_rect(Rect::from_min_max(
            pos2(t.right() + 10.0, r.top()),
            pos2(b.left() - 8.0, r.bottom()),
        ))
        .text(
            pos2(t.right() + 10.0, r.center().y),
            Align2::LEFT_CENTER,
            &a.detail,
            theme::regular(13.0),
            TEXT_2,
        );
    }
    let resp = ui.interact(b, ui.scope_id().with("strip"), Sense::click());
    remember("strip", b);
    p.rect_filled(b, CornerRadius::same(14), a.colour);
    p.galley(b.center() - g.size() / 2.0, g, BG);
    resp.clicked().then(|| a.action.clone())
}

// ---- settings sheet (phones) -------------------------------------------------

/// The Settings sheet over everything: who, then the settings in groups.
/// Returns the choice, and whether to close the sheet.
pub fn sheet(
    ctx: &egui::Context,
    who: &Who,
    rows: &[SettingRow],
    inset: f32,
) -> (Option<NavAction>, bool) {
    let c = ctx.content_rect();
    let mut act = None;
    let mut close = ctx.input(|i| i.key_pressed(Key::Escape));
    egui::Area::new(egui::Id::unique("argus-sheet"))
        .order(egui::Order::Foreground)
        .fixed_pos(c.min)
        .show(ctx, |ui| {
            ui.set_min_size(c.size());
            let p = ui.painter().clone();
            p.rect_filled(c, CornerRadius::ZERO, Color32::from_black_alpha(200));
            let sheet = Rect::from_min_max(pos2(c.left(), c.top() + 12.0), c.max);
            p.rect_filled(
                sheet,
                CornerRadius {
                    nw: 20,
                    ne: 20,
                    sw: 0,
                    se: 0,
                },
                Color32::from_rgb(0x13, 0x13, 0x16),
            );
            let _ = ui.interact(sheet, ui.scope_id().with("sheet-bg"), Sense::click());
            p.rect_filled(
                Rect::from_center_size(pos2(sheet.center().x, sheet.top() + 9.0), vec2(38.0, 5.0)),
                CornerRadius::same(3),
                Color32::from_rgb(0x2E, 0x2E, 0x34),
            );
            // Who, and Done.
            let top = sheet.top() + 22.0;
            avatar(&p, pos2(sheet.left() + 40.0, top + 22.0), 21.0, who, false);
            p.text(
                pos2(sheet.left() + 72.0, top + 13.0),
                Align2::LEFT_CENTER,
                &who.name,
                theme::semibold(17.0),
                TEXT,
            );
            p.text(
                pos2(sheet.left() + 72.0, top + 33.0),
                Align2::LEFT_CENTER,
                &who.line,
                theme::regular(12.5),
                TEXT_2,
            );
            let g = p.layout_no_wrap("Done".into(), theme::regular(14.0), TEXT);
            let done = Rect::from_center_size(
                pos2(sheet.right() - 20.0 - (g.size().x + 30.0) / 2.0, top + 22.0),
                vec2(g.size().x + 30.0, 34.0),
            );
            let resp = ui.interact(done, ui.scope_id().with("done"), Sense::click());
            remember("sheet-done", done);
            p.rect_stroke(
                done,
                CornerRadius::same(17),
                Stroke::new(1.0, if resp.hovered() { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            p.galley(done.center() - g.size() / 2.0, g, TEXT);
            if resp.clicked() {
                close = true;
            }

            let body = Rect::from_min_max(
                pos2(sheet.left() + 16.0, top + 56.0),
                pos2(sheet.right() - 16.0, sheet.bottom() - inset),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        let mut group = "";
                        let mut i = 0;
                        while i < rows.len() {
                            let g = rows[i].setting.group();
                            if g != group {
                                group = g;
                                ui.add_space(10.0);
                                ui.label(
                                    egui::RichText::new(g)
                                        .font(theme::semibold(11.0))
                                        .color(TEXT_2),
                                );
                                ui.add_space(2.0);
                            }
                            let n = rows[i..]
                                .iter()
                                .take_while(|r| r.setting.group() == g)
                                .count();
                            let (block, _) =
                                ui.allocate_exact_size(vec2(w, n as f32 * 50.0), Sense::hover());
                            let p = ui.painter();
                            p.rect_filled(block, CornerRadius::same(12), SURFACE);
                            p.rect_stroke(
                                block,
                                CornerRadius::same(12),
                                Stroke::new(1.0, LINE),
                                StrokeKind::Inside,
                            );
                            for (j, row) in rows[i..i + n].iter().enumerate() {
                                let r = Rect::from_min_size(
                                    block.min + vec2(0.0, j as f32 * 50.0),
                                    vec2(w, 50.0),
                                );
                                if j > 0 {
                                    p.hline(
                                        r.left() + 52.0..=r.right(),
                                        r.top() + 0.5,
                                        Stroke::new(1.0, LINE),
                                    );
                                }
                                let resp = ui.interact(
                                    r,
                                    ui.scope_id().with(row.setting.key()),
                                    Sense::click(),
                                );
                                remember(row.setting.key(), r);
                                let danger = row.setting == Setting::SignOut;
                                let ib = Rect::from_center_size(
                                    pos2(r.left() + 26.0, r.center().y),
                                    vec2(28.0, 28.0),
                                );
                                p.rect_filled(
                                    ib,
                                    CornerRadius::same(8),
                                    Color32::from_rgb(0x22, 0x22, 0x28),
                                );
                                icon(
                                    p,
                                    row.setting.icon(),
                                    ib.center(),
                                    17.0,
                                    if danger { ALERT } else { TEXT_2 },
                                );
                                p.text(
                                    pos2(r.left() + 52.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    row.setting.label(),
                                    theme::regular(15.0),
                                    if danger { ALERT } else { TEXT },
                                );
                                let mut vx = r.right() - 14.0;
                                if !danger {
                                    p.text(
                                        pos2(vx, r.center().y),
                                        Align2::RIGHT_CENTER,
                                        "›",
                                        theme::regular(17.0),
                                        TEXT_3,
                                    );
                                    vx -= 16.0;
                                }
                                p.text(
                                    pos2(vx, r.center().y),
                                    Align2::RIGHT_CENTER,
                                    &row.value,
                                    theme::regular(13.0),
                                    row.value_colour,
                                );
                                if resp.clicked() {
                                    act = Some(NavAction::Open(row.setting));
                                }
                            }
                            i += n;
                        }
                        ui.add_space(16.0);
                    });
            });
        });
    if act.is_some() {
        close = true;
    }
    (act, close)
}

// ---- palette -----------------------------------------------------------------

/// Ctrl/⌘K: type to go anywhere.
#[derive(Default)]
pub struct Palette {
    pub open: bool,
    query: String,
    sel: usize,
    focus: bool,
}

/// One thing the palette can go to.
pub struct Target {
    pub label: String,
    pub hint: String,
    pub action: NavAction,
}

impl Palette {
    pub fn show(&mut self) {
        self.open = true;
        self.query.clear();
        self.sel = 0;
        self.focus = true;
    }

    /// Ctrl/⌘K anywhere opens it.
    pub fn hotkey(ctx: &egui::Context) -> bool {
        ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K))
    }

    pub fn ui(&mut self, ctx: &egui::Context, targets: &[Target]) -> Option<NavAction> {
        if !self.open {
            return None;
        }
        let q = self.query.trim().to_lowercase();
        let mut hits: Vec<&Target> = targets
            .iter()
            .filter(|t| q.is_empty() || t.label.to_lowercase().contains(&q))
            .take(9)
            .collect();
        let search = (!q.is_empty()).then(|| Target {
            label: format!("Search events for “{}”", self.query.trim()),
            hint: "Activity".into(),
            action: NavAction::Search(self.query.trim().to_owned()),
        });
        if let Some(s) = &search {
            hits.push(s);
        }
        self.sel = self.sel.min(hits.len().saturating_sub(1));
        let (up, down, enter, esc) = ctx.input(|i| {
            (
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Escape),
            )
        });
        if esc {
            self.open = false;
            return None;
        }
        if up {
            self.sel = self.sel.saturating_sub(1);
        }
        if down && self.sel + 1 < hits.len() {
            self.sel += 1;
        }
        let mut act = None;
        let c = ctx.content_rect();
        let w = c.width().min(600.0) - 32.0;
        let h = 58.0 + hits.len().max(1) as f32 * 38.0 + 10.0;
        let card = Rect::from_min_size(pos2(c.center().x - w / 2.0, c.top() + 110.0), vec2(w, h));
        egui::Area::new(egui::Id::unique("argus-palette"))
            .order(egui::Order::Foreground)
            .fixed_pos(c.min)
            .show(ctx, |ui| {
                ui.set_min_size(c.size());
                let p = ui.painter().clone();
                p.rect_filled(c, CornerRadius::ZERO, Color32::from_black_alpha(150));
                if ui
                    .interact(c, ui.scope_id().with("pal-bg"), Sense::click())
                    .clicked()
                    && !ui.input(|i| i.pointer.interact_pos().is_some_and(|q| card.contains(q)))
                {
                    self.open = false;
                }
                p.rect_filled(
                    card,
                    CornerRadius::same(14),
                    Color32::from_rgb(0x13, 0x13, 0x16),
                );
                p.rect_stroke(
                    card,
                    CornerRadius::same(14),
                    Stroke::new(1.0, Color32::from_rgb(0x2E, 0x2E, 0x34)),
                    StrokeKind::Inside,
                );
                let _ = ui.interact(card, ui.scope_id().with("pal-card"), Sense::click());
                icon(
                    &p,
                    Icon::Search,
                    pos2(card.left() + 24.0, card.top() + 28.0),
                    18.0,
                    TEXT_2,
                );
                let field = Rect::from_min_max(
                    pos2(card.left() + 40.0, card.top() + 12.0),
                    pos2(card.right() - 14.0, card.top() + 44.0),
                );
                let mut edit = None;
                ui.scope_builder(egui::UiBuilder::new().max_rect(field), |ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("Go to a place, camera or setting, or search events")
                            .frame(egui::Frame::NONE)
                            .font(theme::regular(16.0))
                            .desired_width(field.width()),
                    );
                    edit = Some(r);
                });
                if let Some(r) = &edit {
                    if std::mem::take(&mut self.focus) || !r.has_focus() {
                        r.request_focus();
                    }
                    if r.changed() {
                        self.sel = 0;
                    }
                }
                p.hline(card.x_range(), card.top() + 56.5, Stroke::new(1.0, LINE));
                let mut y = card.top() + 62.0;
                if hits.is_empty() {
                    p.text(
                        pos2(card.left() + 20.0, y + 19.0),
                        Align2::LEFT_CENTER,
                        "Nothing by that name.",
                        theme::regular(14.0),
                        TEXT_3,
                    );
                }
                for (i, t) in hits.iter().enumerate() {
                    let r = Rect::from_min_size(
                        pos2(card.left() + 6.0, y),
                        vec2(card.width() - 12.0, 38.0),
                    );
                    let resp = ui.interact(r, ui.scope_id().with(("pal", i)), Sense::click());
                    if resp.hovered() && ui.input(|i| i.pointer.is_moving()) {
                        self.sel = i;
                    }
                    if i == self.sel {
                        p.rect_filled(
                            r,
                            CornerRadius::same(8),
                            Color32::from_rgb(0x1A, 0x1E, 0x26),
                        );
                    }
                    p.text(
                        pos2(r.left() + 14.0, r.center().y),
                        Align2::LEFT_CENTER,
                        &t.label,
                        theme::regular(14.0),
                        TEXT,
                    );
                    p.text(
                        pos2(r.right() - 12.0, r.center().y),
                        Align2::RIGHT_CENTER,
                        &t.hint,
                        theme::regular(12.0),
                        TEXT_3,
                    );
                    if resp.clicked() || (enter && i == self.sel) {
                        act = Some(t.action.clone());
                    }
                    y += 38.0;
                }
            });
        if act.is_some() {
            self.open = false;
        }
        act
    }
}

/// Whether this looks like a Mac or iPad (for the ⌘ hint).
fn mac() -> bool {
    web_sys::window()
        .and_then(|w| w.navigator().platform().ok())
        .is_some_and(|p| p.starts_with("Mac") || p.starts_with("iP"))
}

/// The home indicator's height on iPhones (CSS px), from the page's
/// `#safe-bottom` probe; 0 elsewhere.
pub fn safe_bottom() -> f32 {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("safe-bottom"))
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
        .map_or(0.0, |e| e.offset_height() as f32)
}

/// Remembers the place across visits.
pub fn store_place(p: Place) {
    if let Some(s) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = s.set_item("argus.place", p.key());
    }
}

pub fn stored_place() -> Option<Place> {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|s| s.get_item("argus.place").ok().flatten())
        .and_then(|k| Place::from_key(&k))
}

use wasm_bindgen::JsCast;

/// A segmented control (Calendar | Lists, Events | Alerts) centred in
/// `area`'s top; returns the clicked index.
pub fn segments(ui: &mut egui::Ui, area: Rect, labels: &[&str], on: usize) -> Option<usize> {
    let p = ui.painter().clone();
    let w = (area.width() - 24.0).min(420.0);
    let r = Rect::from_center_size(pos2(area.center().x, area.top() + 20.0), vec2(w, 34.0));
    p.rect_filled(r, CornerRadius::same(10), SURFACE);
    p.rect_stroke(
        r,
        CornerRadius::same(10),
        Stroke::new(1.0, LINE),
        StrokeKind::Inside,
    );
    let sw = (w - 4.0) / labels.len() as f32;
    let mut clicked = None;
    for (i, l) in labels.iter().enumerate() {
        let s = Rect::from_min_size(
            pos2(r.left() + 2.0 + i as f32 * sw, r.top() + 2.0),
            vec2(sw, 30.0),
        );
        let resp = ui.interact(s, ui.scope_id().with(("seg", *l)), Sense::click());
        remember(&format!("seg-{}", l.to_lowercase()), s);
        if i == on {
            p.rect_filled(
                s,
                CornerRadius::same(8),
                Color32::from_rgb(0x26, 0x26, 0x2C),
            );
        }
        p.text(
            s.center(),
            Align2::CENTER_CENTER,
            *l,
            theme::regular(13.0),
            if i == on { TEXT } else { TEXT_2 },
        );
        if resp.clicked() && i != on {
            clicked = Some(i);
        }
    }
    clicked
}
