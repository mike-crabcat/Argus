//! The Detection panel (main token only): per camera, which kinds of thing
//! (people, animals, vehicles) make events anywhere in view, zones drawn
//! on its picture that only allow or block kinds, and limits that ignore
//! small or doubtful detections (see the server's `zones`).
//!
//! Drag across the picture to start a zone as a rectangle, or click to add
//! corners one at a time; Save keeps the camera's settings.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use eframe::egui::{self, Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, pos2, vec2};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{UNAUTHORIZED, fetch_image, get_text, request};

pub const WIDTH: f32 = 600.0;

/// The kinds rules are about, with what the panel calls them.
const KINDS: [(&str, &str); 3] = [
    ("person", "People"),
    ("animal", "Animals"),
    ("vehicle", "Vehicles"),
];

const MAX_POINTS: usize = 64;
const MAX_ZONES: usize = 16;
/// The picture's tallest, in points.
const MAX_PICTURE_HEIGHT: f32 = 340.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Allow,
    Block,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Zone {
    #[serde(default)]
    name: String,
    #[serde(default)]
    mode: Mode,
    kinds: BTreeSet<String>,
    #[serde(default)]
    must_stop: bool,
    points: Vec<[f32; 2]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Limit {
    #[serde(default)]
    min_score: f32,
    #[serde(default)]
    min_height: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Rules {
    #[serde(default)]
    kinds: Option<BTreeSet<String>>,
    #[serde(default)]
    zones: Vec<Zone>,
    #[serde(default)]
    limits: BTreeMap<String, Limit>,
}

impl Rules {
    fn records(&self, kind: &str) -> bool {
        self.kinds.as_ref().is_none_or(|k| k.contains(kind))
    }

    /// Ticks or unticks `kind` for anywhere in view.
    fn toggle(&mut self, kind: &str) {
        let k = self
            .kinds
            .get_or_insert_with(|| KINDS.iter().map(|(k, _)| k.to_string()).collect());
        if !k.remove(kind) {
            k.insert(kind.to_owned());
        }
        if k.len() == KINDS.len() {
            self.kinds = None;
        }
    }

    /// Whether `kind` is limited to allow zones.
    fn only_in_zones(&self, kind: &str) -> bool {
        self.zones
            .iter()
            .any(|z| z.mode == Mode::Allow && z.kinds.contains(kind))
    }

    /// As the server keeps it: zero limits dropped.
    fn tidy(&self) -> Self {
        let mut r = self.clone();
        r.limits.retain(|_, l| *l != Limit::default());
        r
    }

    /// In a sentence, what counts on this camera.
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (k, name) in KINDS {
            let name = name.to_lowercase();
            if self.only_in_zones(k) {
                parts.push(format!("{name} only in their zones"));
            } else if self.records(k) {
                parts.push(format!("{name} anywhere"));
            }
        }
        let blocked: Vec<&str> = KINDS
            .iter()
            .filter(|(k, _)| {
                self.zones
                    .iter()
                    .any(|z| z.mode == Mode::Block && z.kinds.contains(*k))
            })
            .map(|(_, n)| *n)
            .collect();
        let mut s = if parts.is_empty() {
            "Nothing makes events on this camera".to_string()
        } else {
            let mut s = format!("Events for {}", join(&parts));
            if !blocked.is_empty() {
                s += &format!(
                    ", except {} in block zones",
                    join(&blocked.iter().map(|b| b.to_lowercase()).collect::<Vec<_>>())
                );
            }
            s
        };
        s.push('.');
        s
    }
}

fn join(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [a] => a.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

thread_local! {
    /// Buttons drawn this frame, (key, [x, y, w, h]), for scripts.
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

fn remember(key: &str, r: Rect) {
    BUTTONS.with(|b| {
        b.borrow_mut()
            .push((key.to_owned(), [r.min.x, r.min.y, r.width(), r.height()]))
    });
}

/// Buttons and the picture drawn last frame, for scripts.
pub fn buttons() -> Vec<(String, [f32; 4])> {
    BUTTONS.with(|b| b.borrow().clone())
}

enum Picture {
    None,
    Loading,
    Ready(egui::TextureHandle),
    Failed(String),
}

#[derive(Default)]
struct Shared {
    open: bool,
    cameras: Vec<String>,
    /// The saved rules, by camera.
    saved: BTreeMap<String, Rules>,
    /// Cameras Argus's own detection watches (None: not loaded yet).
    detecting: Option<Vec<String>>,
    /// The camera being set, and its rules as edited so far.
    camera: Option<String>,
    draft: Rules,
    /// The zone being edited (an index into `draft.zones`).
    zone: Option<usize>,
    /// Where a drag across the picture started (picture fractions).
    drag_from: Option<[f32; 2]>,
    picture: Option<(String, [usize; 2], Vec<u8>)>,
    picture_failed: Option<String>,
    loading: bool,
    saving: bool,
    error: Option<String>,
    note: Option<String>,
    /// Bumped on each open and camera pick, so old fetches are dropped.
    generation: u64,
}

#[derive(Default)]
pub struct ZonesPanel {
    shared: Rc<RefCell<Shared>>,
    picture: Option<egui::TextureHandle>,
}

impl ZonesPanel {
    pub fn is_open(&self) -> bool {
        self.shared.borrow().open
    }

    pub fn close(&mut self) {
        self.shared.borrow_mut().open = false;
    }

    pub fn stats(&self) -> serde_json::Value {
        let s = self.shared.borrow();
        json!({
            "open": s.open,
            "camera": s.camera,
            "draft": s.draft,
            "zone": s.zone,
            "saved": s.saved,
            "detecting": s.detecting,
            "error": s.error,
            "note": s.note,
            "buttons": buttons(),
        })
    }

    /// Opens the panel on the first camera.
    pub fn show(&mut self, cameras: Vec<String>, token: Option<String>, ctx: &egui::Context) {
        let first = {
            let mut s = self.shared.borrow_mut();
            if s.open {
                return;
            }
            s.open = true;
            s.error = None;
            s.note = None;
            s.cameras = cameras;
            s.camera.clone().or_else(|| s.cameras.first().cloned())
        };
        let (sh, tok, c) = (self.shared.clone(), token.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let r = get_text("/api/zones", tok.as_deref())
                .await
                .and_then(|b| parse(&b));
            let mut s = sh.borrow_mut();
            match r {
                Ok((rules, d)) => {
                    s.detecting = Some(d);
                    if let Some(cam) = &s.camera {
                        s.draft = rules.get(cam).cloned().unwrap_or_default();
                        s.zone = None;
                    }
                    s.saved = rules;
                }
                Err(e) => s.error = Some(failed("load the settings", &e)),
            }
            c.request_repaint();
        });
        if let Some(cam) = first {
            self.pick(cam, token, ctx);
        }
    }

    /// Switches to `camera`: its saved rules and a fresh picture.
    fn pick(&mut self, camera: String, token: Option<String>, ctx: &egui::Context) {
        let generation = {
            let mut s = self.shared.borrow_mut();
            s.generation += 1;
            if s.camera.as_deref() != Some(camera.as_str()) {
                s.draft = s.saved.get(&camera).cloned().unwrap_or_default();
                s.zone = None;
            }
            s.camera = Some(camera.clone());
            s.picture = None;
            s.picture_failed = None;
            s.loading = true;
            s.note = None;
            s.generation
        };
        self.picture = None;
        let (sh, c) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let r = fetch_image(
                &format!("/api/cameras/{camera}/snapshot"),
                token.as_deref(),
                1280,
            )
            .await;
            let mut s = sh.borrow_mut();
            if s.generation != generation {
                return;
            }
            s.loading = false;
            match r {
                Ok((size, _, rgba)) => {
                    s.picture = Some((format!("zones-{camera}-{generation}"), size, rgba))
                }
                Err(e) => s.picture_failed = Some(format!("No picture from {camera} ({e}).")),
            }
            c.request_repaint();
        });
    }

    fn save(&mut self, token: Option<String>, ctx: &egui::Context) {
        let (camera, rules) = {
            let mut s = self.shared.borrow_mut();
            let Some(cam) = s.camera.clone() else { return };
            s.saving = true;
            s.error = None;
            s.note = None;
            (cam, s.draft.tidy())
        };
        let (sh, c) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let body = serde_json::to_string(&rules).unwrap_or_default();
            let r = request(
                "PUT",
                &format!("/api/zones/{camera}"),
                Some(&body),
                token.as_deref(),
            )
            .await
            .and_then(|b| parse(&b));
            let mut s = sh.borrow_mut();
            s.saving = false;
            match r {
                Ok((saved, d)) => {
                    let now = saved.get(&camera).cloned().unwrap_or_default();
                    let watched = d.contains(&camera);
                    s.note = Some(if !now.zones.is_empty() && watched {
                        format!("Saved. Argus's own detection makes {camera}'s events now.")
                    } else {
                        format!("Saved. {camera} uses the camera's own detection.")
                    });
                    s.draft = now;
                    s.zone = s.zone.filter(|&i| i < s.draft.zones.len());
                    s.saved = saved;
                    s.detecting = Some(d);
                }
                Err(e) => s.error = Some(failed("save", &e)),
            }
            c.request_repaint();
        });
    }

    /// The panel, on the right below the top bar.
    pub fn ui(&mut self, ui: &mut egui::Ui, panel: Rect, token: Option<String>) {
        BUTTONS.with(|b| b.borrow_mut().clear());
        if !self.is_open() {
            return;
        }
        let ctx = ui.ctx().clone();
        // A picture that has just arrived becomes a texture.
        let arrived = self.shared.borrow_mut().picture.take();
        if let Some((key, size, rgba)) = arrived {
            let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
            self.picture = Some(ctx.load_texture(key, img, Default::default()));
        }
        let p = ui.painter().clone();
        p.rect_filled(panel, CornerRadius::ZERO, BG);
        p.vline(panel.left() + 0.5, panel.y_range(), Stroke::new(1.0, LINE));
        let _ = ui.interact(panel, ui.scope_id().with("zones-bg"), Sense::click());
        let inner = panel.shrink2(vec2(16.0, 12.0));
        let mut action = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width() - 10.0);
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    action = self.body(ui);
                });
        });
        match action {
            Some(Action::Close) => self.close(),
            Some(Action::Pick(cam)) => self.pick(cam, token, &ctx),
            Some(Action::Save) => self.save(token, &ctx),
            Some(Action::Reload) => {
                let cam = self.shared.borrow().camera.clone();
                if let Some(cam) = cam {
                    self.pick(cam, token, &ctx);
                }
            }
            None => {}
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close();
        }
    }

    fn body(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Detection")
                    .font(theme::semibold(17.0))
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let r = draw_pill(ui, "Close", Kind::Plain, true);
                remember("close", r.rect);
                if r.clicked() {
                    action = Some(Action::Close);
                }
            });
        });
        note(
            ui,
            "Choose what makes events on each camera. Tick the kinds that count \
             anywhere in view, then draw zones on the picture: an allow zone means \
             its kinds count only inside it, a block zone means they never count \
             there. Things count where they touch the ground.",
            TEXT_2,
        );
        let (cameras, camera, saved_here, loading, saving, error, msg, failed_pic, watched) = {
            let s = self.shared.borrow();
            let watched = match (&s.detecting, &s.camera) {
                (Some(d), Some(c)) => d.contains(c),
                _ => true,
            };
            (
                s.cameras.clone(),
                s.camera.clone(),
                s.camera
                    .as_ref()
                    .map(|c| s.saved.get(c).cloned().unwrap_or_default()),
                s.loading,
                s.saving,
                s.error.clone(),
                s.note.clone(),
                s.picture_failed.clone(),
                watched,
            )
        };
        // The camera picker: a pill per camera, a dot where it has settings.
        ui.horizontal_wrapped(|ui| {
            for cam in &cameras {
                let on = camera.as_deref() == Some(cam.as_str());
                let has = self.shared.borrow().saved.contains_key(cam);
                let label = if has {
                    format!("{cam} ·")
                } else {
                    cam.clone()
                };
                let r = draw_pill(
                    ui,
                    &label,
                    if on { Kind::Primary } else { Kind::Plain },
                    !saving,
                );
                remember(&format!("camera-{cam}"), r.rect);
                if r.clicked() && !on {
                    action = Some(Action::Pick(cam.clone()));
                }
            }
        });
        if cameras.is_empty() {
            note(ui, "No cameras yet.", TEXT_3);
            return action;
        }
        let Some(camera) = camera else {
            note(ui, "Pick a camera.", TEXT_3);
            return action;
        };

        // Kinds that count anywhere.
        heading(ui, "Counts anywhere in view");
        ui.horizontal_wrapped(|ui| {
            for (k, name) in KINDS {
                let (on, only) = {
                    let s = self.shared.borrow();
                    (s.draft.records(k), s.draft.only_in_zones(k))
                };
                let label = if only {
                    format!("{name}: in zones")
                } else {
                    name.to_string()
                };
                let r = draw_pill(
                    ui,
                    &label,
                    if on && !only {
                        Kind::Primary
                    } else {
                        Kind::Plain
                    },
                    !saving && !only,
                );
                remember(&format!("kind-{k}"), r.rect);
                if r.clicked() {
                    let mut s = self.shared.borrow_mut();
                    s.draft.toggle(k);
                    s.note = None;
                }
            }
        });
        let summary = self.shared.borrow().draft.summary();
        note(ui, &summary, TEXT);

        // The picture, with the zones over it.
        heading(ui, "Zones");
        // As wide as the panel, but short enough to leave the zone
        // settings in view.
        let aspect = self
            .picture
            .as_ref()
            .map(|t| t.size_vec2().y / t.size_vec2().x)
            .unwrap_or(0.75);
        let w = ui.available_width().min(MAX_PICTURE_HEIGHT / aspect);
        let (rect, resp) = ui.allocate_exact_size(vec2(w, w * aspect), Sense::click_and_drag());
        remember("picture", rect);
        let p = ui.painter_at(rect);
        p.rect_filled(rect, CornerRadius::same(theme::TILE_RADIUS), SURFACE);
        let picture = match (&self.picture, loading, &failed_pic) {
            (Some(tex), _, _) => Picture::Ready(tex.clone()),
            (None, true, _) => Picture::Loading,
            (None, false, Some(e)) => Picture::Failed(e.clone()),
            _ => Picture::None,
        };
        match &picture {
            Picture::Ready(tex) => {
                p.image(
                    tex.id(),
                    rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            Picture::Loading => {
                p.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "Getting the camera's picture…",
                    theme::regular(13.0),
                    TEXT_2,
                );
            }
            Picture::Failed(e) => {
                p.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    e,
                    theme::regular(13.0),
                    ALERT,
                );
            }
            Picture::None => {}
        }
        let ready = matches!(picture, Picture::Ready(..));
        let frac = |at: Pos2| -> [f32; 2] {
            [
                ((at.x - rect.min.x) / rect.width()).clamp(0.0, 1.0),
                ((at.y - rect.min.y) / rect.height()).clamp(0.0, 1.0),
            ]
        };
        if ready && !saving && watched {
            let mut s = self.shared.borrow_mut();
            let s = &mut *s;
            // Drawing on the picture with no zone picked starts one.
            let start_zone = |s: &mut Shared| -> Option<usize> {
                if let Some(i) = s.zone {
                    return Some(i);
                }
                if s.draft.zones.len() >= MAX_ZONES {
                    return None;
                }
                s.draft.zones.push(new_zone(Mode::Allow));
                s.zone = Some(s.draft.zones.len() - 1);
                s.zone
            };
            if resp.drag_started() {
                // Where the press began, not where the drag was noticed.
                let origin = ui.input(|i| i.pointer.press_origin());
                s.drag_from = origin.or(resp.interact_pointer_pos()).map(frac);
            }
            if resp.drag_stopped() {
                let from = s.drag_from.take();
                let to = resp.interact_pointer_pos().map(frac);
                if let (Some(a), Some(b)) = (from, to)
                    && (a[0] - b[0]).abs() > 0.02
                    && (a[1] - b[1]).abs() > 0.02
                    && let Some(i) = start_zone(s)
                {
                    let (x0, x1) = (a[0].min(b[0]), a[0].max(b[0]));
                    let (y0, y1) = (a[1].min(b[1]), a[1].max(b[1]));
                    s.draft.zones[i].points = vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
                    s.note = None;
                }
            } else if resp.clicked()
                && let Some(at) = resp.interact_pointer_pos()
                && let Some(i) = start_zone(s)
                && s.draft.zones[i].points.len() < MAX_POINTS
            {
                s.draft.zones[i].points.push(frac(at));
                s.note = None;
            }
        }
        let (draft, selected, drag_from) = {
            let s = self.shared.borrow();
            (s.draft.clone(), s.zone, s.drag_from)
        };
        for (i, z) in draft.zones.iter().enumerate() {
            if Some(i) != selected {
                draw_zone(&p, rect, z, false);
            }
        }
        if let Some(z) = selected.and_then(|i| draft.zones.get(i)) {
            draw_zone(&p, rect, z, true);
        }
        // The rectangle being dragged out.
        if let (Some(a), Some(now)) = (drag_from, resp.interact_pointer_pos())
            && resp.dragged()
        {
            let b = frac(now);
            let at = |f: [f32; 2]| {
                pos2(
                    rect.min.x + f[0] * rect.width(),
                    rect.min.y + f[1] * rect.height(),
                )
            };
            p.rect_stroke(
                Rect::from_two_pos(at(a), at(b)),
                CornerRadius::ZERO,
                Stroke::new(2.0, ACCENT),
                egui::StrokeKind::Inside,
            );
        }
        if !watched {
            note(
                ui,
                "Argus's own detection isn't watching this camera (it needs the \
                 detection model), so zones and limits can't be used here. The \
                 kinds above still apply to the camera's own detections.",
                ALERT,
            );
        } else if draft.zones.is_empty() {
            note(
                ui,
                "No zones: the camera's own detection makes its events. Drag across \
                 the picture to draw a zone; a camera with zones has its events made \
                 by Argus's own detection.",
                TEXT_3,
            );
        }

        // The zone list, and the picked zone's settings.
        if watched {
            ui.horizontal_wrapped(|ui| {
                for (i, z) in draft.zones.iter().enumerate() {
                    let on = selected == Some(i);
                    let label = zone_label(z, i);
                    let r = draw_pill(
                        ui,
                        &label,
                        if on { Kind::Primary } else { Kind::Plain },
                        !saving,
                    );
                    remember(&format!("zone-{i}"), r.rect);
                    if r.clicked() {
                        self.shared.borrow_mut().zone = if on { None } else { Some(i) };
                    }
                }
                let can_add = !saving && draft.zones.len() < MAX_ZONES;
                for (mode, key, label) in [
                    (Mode::Allow, "add-allow", "+ Allow zone"),
                    (Mode::Block, "add-block", "+ Block zone"),
                ] {
                    let r = draw_pill(ui, label, Kind::Plain, can_add);
                    remember(key, r.rect);
                    if r.clicked() && can_add {
                        let mut s = self.shared.borrow_mut();
                        let n = s.draft.zones.len();
                        s.draft.zones.push(new_zone(mode));
                        s.zone = Some(n);
                        s.note = None;
                    }
                }
            });
            if let Some(i) = selected.filter(|&i| i < draft.zones.len()) {
                self.zone_editor(ui, i, saving);
            }
        }

        // Limits.
        if watched {
            heading(ui, "Ignore small or unsure detections");
            note(
                ui,
                "Used while Argus's own detection makes this camera's events. \
                 Height is the box's share of the picture's height.",
                TEXT_3,
            );
            egui::Grid::new("zone-limits")
                .num_columns(3)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    for (k, name) in KINDS {
                        ui.label(egui::RichText::new(name).color(TEXT_2));
                        let mut s = self.shared.borrow_mut();
                        let mut l = s.draft.limits.get(k).copied().unwrap_or_default();
                        let mut sure = (l.min_score * 100.0).round();
                        let mut tall = (l.min_height * 100.0).round();
                        let a = ui.add_enabled(
                            !saving,
                            egui::Slider::new(&mut sure, 0.0..=95.0)
                                .step_by(5.0)
                                .custom_formatter(|v, _| {
                                    if v == 0.0 {
                                        "any".into()
                                    } else {
                                        format!("{v:.0}% sure")
                                    }
                                }),
                        );
                        let b = ui.add_enabled(
                            !saving,
                            egui::Slider::new(&mut tall, 0.0..=50.0)
                                .step_by(1.0)
                                .custom_formatter(|v, _| {
                                    if v == 0.0 {
                                        "any size".into()
                                    } else {
                                        format!("{v:.0}% tall")
                                    }
                                }),
                        );
                        remember(&format!("limit-score-{k}"), a.rect);
                        remember(&format!("limit-height-{k}"), b.rect);
                        if a.changed() || b.changed() {
                            l.min_score = sure / 100.0;
                            l.min_height = tall / 100.0;
                            s.draft.limits.insert(k.to_string(), l);
                            s.note = None;
                        }
                        ui.end_row();
                    }
                });
        }

        // Save.
        let draft = self.shared.borrow().draft.tidy();
        let changed = saved_here.as_ref().map(|r| r.tidy()) != Some(draft.clone());
        let incomplete = draft
            .zones
            .iter()
            .any(|z| z.points.len() < 3 || z.kinds.is_empty());
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let can_save = changed && !incomplete && !saving;
            let r = draw_pill(
                ui,
                if saving { "Saving…" } else { "Save" },
                Kind::Primary,
                can_save,
            );
            remember("save", r.rect);
            if r.clicked() && can_save {
                action = Some(Action::Save);
            }
            let r = draw_pill(ui, "Revert", Kind::Plain, changed && !saving);
            remember("revert", r.rect);
            if r.clicked() {
                let mut s = self.shared.borrow_mut();
                s.draft = saved_here.clone().unwrap_or_default();
                s.zone = None;
                s.note = None;
            }
            let r = draw_pill(ui, "New picture", Kind::Plain, !loading);
            remember("reload", r.rect);
            if r.clicked() {
                action = Some(Action::Reload);
            }
        });
        if incomplete {
            note(
                ui,
                "Each zone needs at least 3 corners and a kind ticked before saving.",
                TEXT_3,
            );
        } else if !changed {
            note(ui, &format!("These are {camera}'s saved settings."), TEXT_3);
        }
        if let Some(m) = &msg {
            note(ui, m, ACCENT);
        }
        if let Some(e) = &error {
            note(ui, e, ALERT);
        }
        action
    }

    /// The settings of zone `i`: name, allow or block, kinds, stopping.
    fn zone_editor(&mut self, ui: &mut egui::Ui, i: usize, saving: bool) {
        let z = self.shared.borrow().draft.zones[i].clone();
        let colour = zone_colour(z.mode);
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, colour))
            .corner_radius(CornerRadius::same(theme::TILE_RADIUS))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Name").color(TEXT_2));
                    let mut name = z.name.clone();
                    let r = ui.add_enabled(
                        !saving,
                        egui::TextEdit::singleline(&mut name)
                            .desired_width(200.0)
                            .char_limit(40)
                            .hint_text(zone_label(&z, i)),
                    );
                    remember("zone-name", r.rect);
                    if r.changed() {
                        self.shared.borrow_mut().draft.zones[i].name = name;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    for (mode, key, label) in [
                        (Mode::Allow, "zone-allow", "Only allow here"),
                        (Mode::Block, "zone-block", "Block here"),
                    ] {
                        let on = z.mode == mode;
                        let r = draw_pill(
                            ui,
                            label,
                            if on { Kind::Primary } else { Kind::Plain },
                            !saving,
                        );
                        remember(key, r.rect);
                        if r.clicked() && !on {
                            let mut s = self.shared.borrow_mut();
                            let zz = &mut s.draft.zones[i];
                            zz.mode = mode;
                            if mode == Mode::Block {
                                zz.must_stop = false;
                            }
                            s.note = None;
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("For").color(TEXT_2));
                    for (k, name) in KINDS {
                        let on = z.kinds.contains(k);
                        let r = draw_pill(
                            ui,
                            name,
                            if on { Kind::Primary } else { Kind::Plain },
                            !saving,
                        );
                        remember(&format!("zone-kind-{k}"), r.rect);
                        if r.clicked() {
                            let mut s = self.shared.borrow_mut();
                            let kinds = &mut s.draft.zones[i].kinds;
                            if !kinds.remove(k) {
                                kinds.insert(k.to_string());
                            }
                            s.note = None;
                        }
                    }
                });
                if z.mode == Mode::Allow {
                    let mut stop = z.must_stop;
                    let r = ui.add_enabled(
                        !saving,
                        egui::Checkbox::new(
                            &mut stop,
                            egui::RichText::new(
                                "Only once it stops here (a car pulling in, not one passing)",
                            )
                            .color(TEXT_2),
                        ),
                    );
                    remember("zone-stop", r.rect);
                    if r.changed() {
                        self.shared.borrow_mut().draft.zones[i].must_stop = stop;
                    }
                }
                let hint = match z.points.len() {
                    0 => "Drag across the picture for a rectangle, or click to add corners.",
                    1 | 2 => "Keep clicking round the zone's edge (at least 3 corners).",
                    _ => "Click the picture to add more corners.",
                };
                note(ui, hint, TEXT_3);
                ui.horizontal(|ui| {
                    let r = draw_pill(ui, "Undo corner", Kind::Plain, !z.points.is_empty());
                    remember("zone-undo", r.rect);
                    if r.clicked() {
                        self.shared.borrow_mut().draft.zones[i].points.pop();
                    }
                    let r = draw_pill(ui, "Done", Kind::Plain, true);
                    remember("zone-done", r.rect);
                    if r.clicked() {
                        self.shared.borrow_mut().zone = None;
                    }
                    let r = draw_pill(ui, "Delete zone", Kind::Danger, !saving);
                    remember("zone-delete", r.rect);
                    if r.clicked() {
                        let mut s = self.shared.borrow_mut();
                        s.draft.zones.remove(i);
                        s.zone = None;
                        s.note = None;
                    }
                });
            });
    }
}

enum Action {
    Close,
    Pick(String),
    Save,
    Reload,
}

fn parse(body: &str) -> Result<(BTreeMap<String, Rules>, Vec<String>), String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let rules = serde_json::from_value(v["cameras"].clone()).map_err(|e| e.to_string())?;
    let detecting = serde_json::from_value(v["detecting"].clone()).unwrap_or_default();
    Ok((rules, detecting))
}

/// A new zone of `mode`: vehicles that stop for an allow zone (a
/// driveway), people for a block zone (a footpath).
fn new_zone(mode: Mode) -> Zone {
    match mode {
        Mode::Allow => Zone {
            mode,
            kinds: BTreeSet::from(["vehicle".to_string()]),
            must_stop: true,
            ..Zone::default()
        },
        Mode::Block => Zone {
            mode,
            kinds: BTreeSet::from(["person".to_string()]),
            ..Zone::default()
        },
    }
}

fn zone_label(z: &Zone, i: usize) -> String {
    if !z.name.trim().is_empty() {
        return z.name.trim().to_string();
    }
    match z.mode {
        Mode::Allow => format!("Allow zone {}", i + 1),
        Mode::Block => format!("Block zone {}", i + 1),
    }
}

fn zone_colour(mode: Mode) -> Color32 {
    match mode {
        Mode::Allow => ACCENT,
        Mode::Block => ALERT,
    }
}

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(text)
            .font(theme::semibold(14.0))
            .color(TEXT),
    );
}

/// A zone as drawn: shaded once it has 3 corners, in its mode's colour;
/// the zone being edited also shows its corners.
fn draw_zone(p: &egui::Painter, rect: Rect, z: &Zone, editing: bool) {
    let at = |f: &[f32; 2]| -> Pos2 {
        pos2(
            rect.min.x + f[0] * rect.width(),
            rect.min.y + f[1] * rect.height(),
        )
    };
    let pts: Vec<Pos2> = z.points.iter().map(at).collect();
    let c = zone_colour(z.mode);
    let stroke = Stroke::new(if editing { 2.5 } else { 1.5 }, c);
    if pts.len() >= 3 {
        // egui fills convex shapes only, so fill a fan of triangles: right
        // for any zone that is star-shaped about its first corner (which a
        // zone drawn round its edge usually is).
        let fill =
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), if editing { 64 } else { 40 });
        let mut mesh = egui::Mesh::default();
        for q in &pts {
            mesh.colored_vertex(*q, fill);
        }
        for i in 1..pts.len() as u32 - 1 {
            mesh.add_triangle(0, i, i + 1);
        }
        p.add(egui::Shape::mesh(mesh));
        p.add(egui::Shape::closed_line(pts.clone(), stroke));
        // Its name, at the top of the zone.
        let top = pts
            .iter()
            .copied()
            .fold(pts[0], |a, b| if b.y < a.y { b } else { a });
        let cx = pts.iter().map(|q| q.x).sum::<f32>() / pts.len() as f32;
        let label = if z.name.trim().is_empty() {
            match z.mode {
                Mode::Allow => "Allow",
                Mode::Block => "Block",
            }
        } else {
            z.name.trim()
        };
        let g = p.layout_no_wrap(label.to_string(), theme::regular(12.0), TEXT);
        let r = Rect::from_center_size(pos2(cx, top.y + 14.0), g.size() + vec2(10.0, 4.0));
        p.rect_filled(r, CornerRadius::same(6), Color32::from_black_alpha(170));
        p.galley(r.min + vec2(5.0, 2.0), g, TEXT);
    } else if pts.len() == 2 {
        p.line_segment([pts[0], pts[1]], stroke);
    }
    if editing {
        for (i, q) in pts.iter().enumerate() {
            p.circle_filled(*q, 5.0, if i == 0 { c } else { TEXT });
            p.circle_stroke(*q, 5.0, Stroke::new(1.5, BG));
        }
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

fn failed(what: &str, e: &str) -> String {
    if e == UNAUTHORIZED {
        "The server refused this token.".into()
    } else {
        format!("Couldn't {what} ({e}).")
    }
}
