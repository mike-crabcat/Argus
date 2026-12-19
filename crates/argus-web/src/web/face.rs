//! "Teach Argus your face": a full-screen step on the fridge, a phone or a
//! computer. The camera itself is handled in `static/face.js`
//! (`window.argusFace`): its picture is a <video> laid over the screen
//! where this module draws the frame, and a few times a second a still goes
//! to Argus, which answers with what it saw and which angles it still
//! needs. Here: the frame, the ring of angles, and the words.

use std::cell::RefCell;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, pos2, vec2,
};
use wasm_bindgen::{JsCast, JsValue};

use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};

/// The green of a finished angle.
const DONE: Color32 = Color32::from_rgb(0x7F, 0xC8, 0xA9);

/// The angles, in the order the server asks for them.
const ANGLES: [&str; 6] = ["straight", "left", "right", "up", "down", "straight"];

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

fn face_js() -> Option<JsValue> {
    let w = web_sys::window()?;
    js_sys::Reflect::get(&w, &"argusFace".into())
        .ok()
        .filter(|v| v.is_object())
}

fn field(o: &JsValue, name: &str) -> JsValue {
    js_sys::Reflect::get(o, &name.into()).unwrap_or(JsValue::UNDEFINED)
}

fn call(name: &str, args: &[JsValue]) {
    let Some(f) = face_js() else { return };
    let Ok(m) = js_sys::Reflect::get(&f, &name.into()) else {
        return;
    };
    let Ok(m) = m.dyn_into::<js_sys::Function>() else {
        return;
    };
    let a = js_sys::Array::new();
    for v in args {
        a.push(v);
    }
    let _ = m.apply(&f, &a);
}

/// What `window.argusFace` says now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Now {
    /// "idle", "starting", "running", "saving", "saved" or "error".
    pub state: String,
    pub error: String,
    pub hint: String,
    pub pose: Option<String>,
    pub need: Vec<String>,
    pub have: usize,
    /// Where the face is in the picture (0..1), if seen.
    pub bbox: Option<[f32; 4]>,
}

pub fn now() -> Now {
    let Some(f) = face_js() else {
        return Now::default();
    };
    let step = field(&f, "step");
    let s = |o: &JsValue, n: &str| field(o, n).as_string().unwrap_or_default();
    // `Array::from` throws on null, so only real arrays are read.
    let list = |v: JsValue| -> js_sys::Array {
        if js_sys::Array::is_array(&v) {
            v.into()
        } else {
            js_sys::Array::new()
        }
    };
    let bbox = list(field(&step, "bbox"));
    Now {
        state: s(&f, "state"),
        error: s(&f, "error"),
        hint: s(&step, "hint"),
        pose: field(&step, "pose").as_string(),
        need: list(field(&step, "need"))
            .iter()
            .filter_map(|v| v.as_string())
            .collect(),
        have: field(&step, "have").as_f64().unwrap_or(0.0) as usize,
        bbox: (bbox.length() == 4).then(|| {
            let v: Vec<f32> = bbox
                .iter()
                .map(|x| x.as_f64().unwrap_or(0.0) as f32)
                .collect();
            [v[0], v[1], v[2], v[3]]
        }),
    }
}

/// What to say for Argus's last answer. The camera's picture isn't
/// mirrored, so a face turned to the picture's left is turned to the
/// person's right.
pub fn words(n: &Now) -> (&'static str, &'static str) {
    let next = n.need.first().map(String::as_str);
    let ask = match next {
        Some("straight") if n.have == 0 => (
            "Look straight at the screen",
            "Keep your face inside the frame.",
        ),
        Some("straight") => ("Now straight at the screen again", "Last one."),
        Some("left") => (
            "Slowly turn your head to your right",
            "Just a little, keep your eyes on the screen.",
        ),
        Some("right") => (
            "Now slowly turn to your left",
            "Just a little, keep your eyes on the screen.",
        ),
        Some("up") => (
            "Tilt your chin up a little",
            "As if looking at the top of a door.",
        ),
        Some("down") => ("Now look down a little", "As if reading a phone."),
        _ => ("That's everything", "Saving your face."),
    };
    match n.hint.as_str() {
        "no_face" => ("Look at the screen", "Argus can't see a face yet."),
        "two_faces" => ("Just one face, please", "Someone else is in the picture."),
        "closer" => (
            "Come a bit closer",
            "Your face should fill most of the frame.",
        ),
        "dark" => ("It's too dark here", "Turn a light on, or face a window."),
        "blurry" => ("Hold still for a moment", "The picture is blurry."),
        "someone_else" => ("That looks like someone else", "One person at a time."),
        "straight" => (
            "Look straight at the screen first",
            "Then Argus asks for the other angles.",
        ),
        _ => ask,
    }
}

/// The enrolment screen.
#[derive(Default)]
pub struct Enrol {
    /// Whose face: (person id, name, colour).
    person: Option<(String, String, Color32)>,
}

impl Enrol {
    pub fn is_open(&self) -> bool {
        self.person.is_some()
    }

    /// Starts teaching Argus `name`'s face.
    pub fn open(&mut self, id: &str, name: &str, colour: Color32, token: Option<String>) {
        self.person = Some((id.to_owned(), name.to_owned(), colour));
        call(
            "start",
            &[
                JsValue::from_str(id),
                JsValue::from_str(token.as_deref().unwrap_or("")),
            ],
        );
    }

    pub fn close(&mut self) {
        if self.person.take().is_some() {
            call("stop", &[JsValue::TRUE]);
        }
    }

    /// For scripts: who and what the camera step says.
    pub fn debug(&self) -> serde_json::Value {
        let n = now();
        serde_json::json!({
            "open": self.is_open(),
            "person": self.person.as_ref().map(|p| p.0.clone()),
            "state": n.state,
            "hint": n.hint,
            "need": n.need,
            "have": n.have,
        })
    }

    /// Draws the screen over `area`; true once it's closed (saved or not).
    pub fn ui(&mut self, ctx: &egui::Context, area: Rect) -> bool {
        BUTTONS.with(|b| b.borrow_mut().clear());
        let Some((_, name, colour)) = self.person.clone() else {
            return true;
        };
        let n = now();
        let mut closed = false;
        egui::Area::new(egui::Id::unique("argus-face-enrol"))
            .order(egui::Order::Foreground)
            .fixed_pos(area.min)
            .show(ctx, |ui| {
                ui.set_min_size(area.size());
                closed = self.draw(ui, area, &n, &name, colour);
            });
        // Running: keep asking for frames so the words follow along.
        ctx.request_repaint_after(std::time::Duration::from_millis(150));
        if closed {
            self.close();
        }
        closed
    }

    fn draw(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        n: &Now,
        name: &str,
        colour: Color32,
    ) -> bool {
        let p = ui.painter_at(area);
        p.rect_filled(area, CornerRadius::ZERO, BG);
        let _ = ui.interact(area, ui.scope_id().with("face-bg"), Sense::click());
        let wide = area.width() > area.height() * 1.1 && area.width() > 700.0;
        let k = if wide {
            (area.width() / 1280.0).clamp(0.7, 1.4)
        } else {
            (area.width() / 390.0).clamp(0.8, 1.3)
        };
        let pad = if wide { 48.0 * k } else { 20.0 * k };
        // Title line and Cancel / Done.
        p.text(
            area.left_top() + vec2(pad, 30.0 * k),
            Align2::LEFT_TOP,
            "Teach Argus your face",
            theme::regular(15.0 * k),
            TEXT_2,
        );
        let t = p.layout_no_wrap(
            "Teach Argus your face".into(),
            theme::regular(15.0 * k),
            TEXT_2,
        );
        p.text(
            area.left_top() + vec2(pad + t.size().x + 8.0 * k, 30.0 * k),
            Align2::LEFT_TOP,
            format!("· {name}"),
            theme::regular(15.0 * k),
            TEXT,
        );
        let finished = n.state == "saved";
        let cancel = big_pill(
            ui,
            &p,
            pos2(area.right() - pad, area.top() + 38.0 * k),
            if finished { "Done" } else { "Cancel" },
            "face-cancel",
            k,
            finished,
        );
        // Where the camera goes.
        let cam = if wide {
            let s = (area.height() - 200.0 * k).min(area.width() * 0.48);
            Rect::from_min_size(pos2(area.left() + pad, area.top() + 120.0 * k), vec2(s, s))
        } else {
            let s = area.width() - 2.0 * pad;
            Rect::from_min_size(
                pos2(area.left() + pad, area.top() + 80.0 * k),
                vec2(s, s * 1.05),
            )
        };
        let live = matches!(n.state.as_str(), "running" | "starting");
        p.rect_filled(cam, CornerRadius::same(24), SURFACE);
        if live {
            // Points to CSS pixels.
            let dpr = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio()) as f32;
            let z = ui.ctx().pixels_per_point() / dpr;
            call(
                "place",
                &[
                    (cam.left() * z).into(),
                    (cam.top() * z).into(),
                    (cam.width() * z).into(),
                    (cam.height() * z).into(),
                ],
            );
        } else {
            call("place", &[0.into(), 0.into(), 0.into(), 0.into()]);
        }
        // The video sits above the app's canvas, so the angles are a row
        // of dots under the frame: green when done, blue for the next.
        let have: Vec<&str> = {
            let mut left: Vec<&str> = ANGLES.to_vec();
            for want in &n.need {
                if let Some(i) = left.iter().rposition(|a| a == want) {
                    left.remove(i);
                }
            }
            left
        };
        let next = n.need.first().cloned();
        let dots_y = cam.bottom() + 26.0 * k;
        let mut done_left: Vec<&str> = have.clone();
        let total = ANGLES.len();
        let gap = 28.0 * k;
        let x0 = cam.center().x - gap * (total as f32 - 1.0) / 2.0;
        let mut next_marked = false;
        for (i, angle) in ANGLES.iter().enumerate() {
            let done = if let Some(j) = done_left.iter().position(|a| a == angle) {
                done_left.remove(j);
                true
            } else {
                false
            };
            let cur = !done && !next_marked && next.as_deref() == Some(*angle);
            if cur {
                next_marked = true;
            }
            let pos = pos2(x0 + gap * i as f32, dots_y);
            let (fill, r) = if done {
                (DONE, 6.0 * k)
            } else if cur {
                (ACCENT, 6.0 * k)
            } else {
                (LINE, 5.0 * k)
            };
            p.circle_filled(pos, r, fill);
            arrow(&p, pos, angle, if done || cur { BG } else { TEXT_3 }, k);
        }
        // Words.
        let (head, sub) = if finished {
            (
                "Thanks, Argus will know you now",
                "It learns more each time you confirm it's you.",
            )
        } else if n.state == "error" {
            ("The camera didn't start", "")
        } else if n.state == "starting" || n.state.is_empty() {
            (
                "Starting the camera",
                "Allow the camera if the browser asks.",
            )
        } else if n.state == "saving" {
            ("Saving", "")
        } else {
            words(n)
        };
        let (tx, ty, tw) = if wide {
            let x = cam.right() + 64.0 * k;
            (x, cam.top() + 10.0 * k, area.right() - pad - x)
        } else {
            (
                area.left() + pad,
                dots_y + 36.0 * k,
                area.width() - 2.0 * pad,
            )
        };
        // Steps.
        let mut sx = tx;
        for (i, (label, on)) in [("Face", !finished), ("Done", finished)].iter().enumerate() {
            let text = format!("{} {}", if *on { "●" } else { "○" }, label);
            let colour = if *on {
                ACCENT
            } else if i == 0 {
                DONE
            } else {
                TEXT_3
            };
            let g = p.layout_no_wrap(text, theme::regular(14.0 * k), colour);
            let w = g.size().x;
            p.galley(pos2(sx, ty), g, colour);
            sx += w + 18.0 * k;
        }
        let hs = if wide { 44.0 } else { 28.0 } * k;
        let hg = p.layout(head.into(), theme::semibold(hs), TEXT, tw);
        let hy = ty + 40.0 * k;
        let hh = hg.size().y;
        p.galley(pos2(tx, hy), hg, TEXT);
        let mut y = hy + hh + 16.0 * k;
        let msg = if n.state == "error" {
            n.error.as_str()
        } else {
            sub
        };
        if !msg.is_empty() {
            let g = p.layout(
                msg.into(),
                theme::regular(if wide { 19.0 } else { 16.0 } * k),
                if n.state == "error" { ALERT } else { TEXT_2 },
                tw,
            );
            y += g.size().y;
            p.galley(pos2(tx, y - g.size().y), g, TEXT_2);
        }
        if !finished && n.state != "error" {
            y += 32.0 * k;
            let bar = Rect::from_min_size(pos2(tx, y), vec2(tw - 70.0 * k, 6.0 * k));
            p.rect_filled(bar, CornerRadius::same(3), LINE);
            let f = n.have as f32 / total as f32;
            p.rect_filled(
                Rect::from_min_size(bar.min, vec2(bar.width() * f, bar.height())),
                CornerRadius::same(3),
                ACCENT,
            );
            p.text(
                pos2(bar.right() + 12.0 * k, bar.center().y),
                Align2::LEFT_CENTER,
                format!("{} of {total}", n.have),
                theme::mono(13.0 * k),
                TEXT_2,
            );
            if wide {
                let note = "Argus keeps a few small pictures of your face on the Argus server, \
                            so it can relearn if its model changes. They never leave the house, \
                            and you can delete them in Settings, Family.";
                let g = p.layout(note.into(), theme::regular(14.0 * k), TEXT_3, tw);
                p.galley(pos2(tx, y + 48.0 * k), g, TEXT_3);
            }
        }
        if finished {
            // A badge in the person's colour where the camera was.
            p.circle_filled(
                cam.center(),
                cam.width() * 0.18,
                colour.linear_multiply(0.22),
            );
            p.circle_stroke(cam.center(), cam.width() * 0.18, Stroke::new(2.0, colour));
            p.text(
                cam.center(),
                Align2::CENTER_CENTER,
                "✓",
                theme::semibold(cam.width() * 0.14),
                colour,
            );
        }
        cancel
    }
}

/// A small arrow inside a dot saying which way the angle is (the person's
/// point of view: "left" means the picture's left, so their right).
fn arrow(p: &egui::Painter, c: Pos2, angle: &str, colour: Color32, k: f32) {
    let d = match angle {
        "left" => vec2(1.0, 0.0),
        "right" => vec2(-1.0, 0.0),
        "up" => vec2(0.0, -1.0),
        "down" => vec2(0.0, 1.0),
        _ => {
            p.circle_filled(c, 1.6 * k, colour);
            return;
        }
    };
    let s = 3.0 * k;
    let tip = c + d * s;
    let side = vec2(-d.y, d.x) * s * 0.8;
    p.line_segment([tip, c - d * s * 0.2 + side], Stroke::new(1.4 * k, colour));
    p.line_segment([tip, c - d * s * 0.2 - side], Stroke::new(1.4 * k, colour));
}

/// A large pill whose right edge is at `right_mid`; true when tapped.
pub(super) fn big_pill(
    ui: &mut egui::Ui,
    p: &egui::Painter,
    right_mid: Pos2,
    label: &str,
    key: &str,
    k: f32,
    primary: bool,
) -> bool {
    let g = p.layout_no_wrap(label.into(), theme::regular(16.0 * k), TEXT);
    let size = vec2(g.size().x + 40.0 * k, 44.0 * k);
    let r = Rect::from_min_size(right_mid - vec2(size.x, size.y / 2.0), size);
    let resp = ui.interact(r, ui.scope_id().with(key), Sense::click());
    remember(key, r);
    let (fill, text) = if primary {
        (ACCENT, BG)
    } else {
        (SURFACE, TEXT)
    };
    p.rect_filled(r, CornerRadius::same(theme::PILL_RADIUS), fill);
    p.rect_stroke(
        r,
        CornerRadius::same(theme::PILL_RADIUS),
        Stroke::new(1.0, if primary { ACCENT } else { LINE }),
        StrokeKind::Inside,
    );
    p.galley(r.center() - g.size() / 2.0, g, text);
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hint: &str, need: &[&str], have: usize) -> Now {
        Now {
            state: "running".into(),
            hint: hint.into(),
            need: need.iter().map(|s| s.to_string()).collect(),
            have,
            ..Default::default()
        }
    }

    #[test]
    fn says_what_to_do_next() {
        let all = ["straight", "left", "right", "up", "down", "straight"];
        assert_eq!(words(&at("", &all, 0)).0, "Look straight at the screen");
        assert_eq!(words(&at("no_face", &all, 0)).0, "Look at the screen");
        assert_eq!(
            words(&at("ok", &all[1..], 1)).0,
            "Slowly turn your head to your right"
        );
        assert_eq!(
            words(&at("hold", &["down", "straight"], 4)).0,
            "Now look down a little"
        );
        assert_eq!(
            words(&at("ok", &["straight"], 5)).0,
            "Now straight at the screen again"
        );
        assert_eq!(words(&at("closer", &["up"], 3)).0, "Come a bit closer");
    }
}
