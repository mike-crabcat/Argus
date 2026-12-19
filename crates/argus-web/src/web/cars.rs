//! The Driveway panel (main token only): per camera, draw where cars
//! count on its picture. A car only becomes an event when it pulls into
//! that area and stops; cars passing on the street don't (see the
//! server's `car_areas`). Click the picture to add corners; Save keeps it.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use eframe::egui::{self, Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, pos2, vec2};
use serde_json::json;

use super::phones::{Kind, draw_pill};
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};
use super::{UNAUTHORIZED, fetch_image, get_text, request};

pub const WIDTH: f32 = 560.0;

type Area = Vec<[f32; 2]>;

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
    /// The saved areas, by camera.
    saved: BTreeMap<String, Area>,
    /// Cameras Argus's own detection watches (None: not loaded yet).
    detecting: Option<Vec<String>>,
    /// The camera being drawn on, and its area as drawn so far.
    camera: Option<String>,
    draft: Area,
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
pub struct Cars {
    shared: Rc<RefCell<Shared>>,
    picture: Option<egui::TextureHandle>,
}

impl Cars {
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
            "saved": s.saved,
            "detecting": s.detecting,
            "error": s.error,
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
            let r = get_text("/api/car-areas", tok.as_deref())
                .await
                .and_then(|b| {
                    serde_json::from_str::<serde_json::Value>(&b)
                        .map_err(|e| e.to_string())
                        .and_then(|v| {
                            let a = serde_json::from_value::<BTreeMap<String, Area>>(
                                v["areas"].clone(),
                            )
                            .map_err(|e| e.to_string())?;
                            let d = serde_json::from_value::<Vec<String>>(v["detecting"].clone())
                                .unwrap_or_default();
                            Ok((a, d))
                        })
                });
            let mut s = sh.borrow_mut();
            match r {
                Ok((a, d)) => {
                    s.detecting = Some(d);
                    if let Some(cam) = &s.camera {
                        s.draft = a.get(cam).cloned().unwrap_or_default();
                    }
                    s.saved = a;
                }
                Err(e) => s.error = Some(failed("load the areas", &e)),
            }
            c.request_repaint();
        });
        if let Some(cam) = first {
            self.pick(cam, token, ctx);
        }
    }

    /// Switches to `camera`: its saved area and a fresh picture.
    fn pick(&mut self, camera: String, token: Option<String>, ctx: &egui::Context) {
        let generation = {
            let mut s = self.shared.borrow_mut();
            s.generation += 1;
            s.draft = s.saved.get(&camera).cloned().unwrap_or_default();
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
                    s.picture = Some((format!("cars-{camera}-{generation}"), size, rgba))
                }
                Err(e) => s.picture_failed = Some(format!("No picture from {camera} ({e}).")),
            }
            c.request_repaint();
        });
    }

    fn save(&mut self, token: Option<String>, ctx: &egui::Context) {
        let (camera, points) = {
            let mut s = self.shared.borrow_mut();
            let Some(cam) = s.camera.clone() else { return };
            s.saving = true;
            s.error = None;
            s.note = None;
            (cam, s.draft.clone())
        };
        let (sh, c) = (self.shared.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let body = json!({ "points": points }).to_string();
            let r = request(
                "PUT",
                &format!("/api/car-areas/{camera}"),
                Some(&body),
                token.as_deref(),
            )
            .await;
            let mut s = sh.borrow_mut();
            s.saving = false;
            match r {
                Ok(_) => {
                    if points.is_empty() {
                        s.saved.remove(&camera);
                        s.note = Some(format!(
                            "Cleared: {camera} is back to the camera's own detection."
                        ));
                    } else {
                        s.saved.insert(camera.clone(), points);
                        s.note = Some(format!(
                            "Saved. On {camera}, cars now count only when they pull in here."
                        ));
                    }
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
        let _ = ui.interact(panel, ui.scope_id().with("cars-bg"), Sense::click());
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
                egui::RichText::new("Driveway")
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
            "Draw your driveway on a camera's picture. A car only counts \
             when it drives into this area and stops there for a few seconds, so \
             cars passing on the street are ignored. People and animals count \
             anywhere. Saving an area switches that camera to Argus's own \
             detection straight away; clearing it switches back.",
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
                s.camera.as_ref().and_then(|c| s.saved.get(c).cloned()),
                s.loading,
                s.saving,
                s.error.clone(),
                s.note.clone(),
                s.picture_failed.clone(),
                watched,
            )
        };
        // The camera picker: a pill per camera, a dot where an area is set.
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
                    true,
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
        // The picture, with the area over it.
        let w = ui.available_width();
        let aspect = self
            .picture
            .as_ref()
            .map(|t| t.size_vec2().y / t.size_vec2().x)
            .unwrap_or(0.75);
        let (rect, resp) = ui.allocate_exact_size(vec2(w, w * aspect), Sense::click());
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
        if ready && resp.clicked() && !saving {
            if let Some(at) = resp.interact_pointer_pos() {
                let f = [
                    ((at.x - rect.min.x) / rect.width()).clamp(0.0, 1.0),
                    ((at.y - rect.min.y) / rect.height()).clamp(0.0, 1.0),
                ];
                let mut s = self.shared.borrow_mut();
                if s.draft.len() < 64 {
                    s.draft.push(f);
                    s.note = None;
                }
            }
        }
        let draft = self.shared.borrow().draft.clone();
        draw_area(&p, rect, &draft);
        // What to do next, under the picture.
        let changed = saved_here.as_ref().unwrap_or(&Vec::new()) != &draft;
        let hint = match (draft.len(), changed) {
            (0, _) => "Click the picture to put the first corner of the driveway.",
            (1 | 2, _) => "Keep clicking round the driveway's edge (at least 3 corners).",
            (_, true) => "Save when the shaded area covers the driveway.",
            (_, false) => "This is the saved area.",
        };
        if watched {
            note(ui, hint, TEXT_3);
        } else {
            note(
                ui,
                "Argus's own detection isn't watching this camera (it needs the \
                 detection model), so an area here can't be used yet.",
                ALERT,
            );
        }
        ui.horizontal(|ui| {
            let can_save = changed
                && (draft.is_empty() || draft.len() >= 3)
                && !saving
                && (watched || draft.is_empty());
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
            let r = draw_pill(ui, "Undo corner", Kind::Plain, !draft.is_empty());
            remember("undo", r.rect);
            if r.clicked() {
                self.shared.borrow_mut().draft.pop();
            }
            let r = draw_pill(ui, "Clear", Kind::Danger, !draft.is_empty());
            remember("clear", r.rect);
            if r.clicked() {
                self.shared.borrow_mut().draft.clear();
            }
            let r = draw_pill(ui, "New picture", Kind::Plain, !loading);
            remember("reload", r.rect);
            if r.clicked() {
                action = Some(Action::Reload);
            }
        });
        if let Some(m) = &msg {
            note(ui, m, ACCENT);
        }
        if let Some(e) = &error {
            note(ui, e, ALERT);
        }
        if action.is_none() && camera.is_none() {
            note(ui, "Pick a camera.", TEXT_3);
        }
        action
    }
}

enum Action {
    Close,
    Pick(String),
    Save,
    Reload,
}

/// The area as drawn: shaded once it has 3 corners, with its corners.
fn draw_area(p: &egui::Painter, rect: Rect, area: &[[f32; 2]]) {
    let at = |f: &[f32; 2]| -> Pos2 {
        pos2(
            rect.min.x + f[0] * rect.width(),
            rect.min.y + f[1] * rect.height(),
        )
    };
    let pts: Vec<Pos2> = area.iter().map(at).collect();
    let stroke = Stroke::new(2.0, ACCENT);
    if pts.len() >= 3 {
        // egui fills convex shapes only, so fill a fan of triangles: right
        // for any area that is star-shaped about its first corner (which a
        // driveway drawn round its edge is).
        let fill = Color32::from_rgba_unmultiplied(0x8A, 0xB4, 0xF8, 56);
        let mut mesh = egui::Mesh::default();
        for q in &pts {
            mesh.colored_vertex(*q, fill);
        }
        for i in 1..pts.len() as u32 - 1 {
            mesh.add_triangle(0, i, i + 1);
        }
        p.add(egui::Shape::mesh(mesh));
        p.add(egui::Shape::closed_line(pts.clone(), stroke));
    } else if pts.len() == 2 {
        p.line_segment([pts[0], pts[1]], stroke);
    }
    for (i, q) in pts.iter().enumerate() {
        p.circle_filled(*q, 5.0, if i == 0 { ACCENT } else { TEXT });
        p.circle_stroke(*q, 5.0, Stroke::new(1.5, BG));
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
