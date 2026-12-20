//! "Teach Argus your voice": a full-screen step on the fridge, a phone or a
//! computer. The microphone is handled in `static/voiceprint.js`
//! (`window.argusVoiceprint`): it hears each sentence, cuts it where the
//! person stops, and sends it to Argus, which says whether it was clear and
//! what to read next. Here: the sentence, a level meter, and the words.

use std::cell::RefCell;

use eframe::egui::{self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, pos2, vec2};
use wasm_bindgen::{JsCast, JsValue};

use super::face::big_pill;
use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};

/// The green of a finished sentence.
const DONE: Color32 = Color32::from_rgb(0x7F, 0xC8, 0xA9);
const SENTENCES: usize = 3;

thread_local! {
    static BUTTONS: RefCell<Vec<(String, [f32; 4])>> = const { RefCell::new(Vec::new()) };
}

pub fn buttons() -> Vec<(String, [f32; 4])> {
    BUTTONS.with(|b| b.borrow().clone())
}

fn js() -> Option<JsValue> {
    let w = web_sys::window()?;
    js_sys::Reflect::get(&w, &"argusVoiceprint".into())
        .ok()
        .filter(|v| v.is_object())
}

fn field(o: &JsValue, name: &str) -> JsValue {
    js_sys::Reflect::get(o, &name.into()).unwrap_or(JsValue::UNDEFINED)
}

fn call(name: &str, args: &[JsValue]) {
    let Some(f) = js() else { return };
    let Ok(m) = field(&f, name).dyn_into::<js_sys::Function>() else {
        return;
    };
    let a = js_sys::Array::new();
    for v in args {
        a.push(v);
    }
    let _ = m.apply(&f, &a);
}

/// What `window.argusVoiceprint` says now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Now {
    /// "idle", "starting", "preparing", "ready", "recording", "checking",
    /// "saving", "saved" or "error".
    pub state: String,
    pub error: String,
    /// "mic" when the microphone failed, "argus" when Argus did.
    pub error_kind: String,
    /// Argus's last answer: "ok", "too_short", "too_quiet", "too_loud",
    /// "someone_else" (empty before the first sentence).
    pub hint: String,
    pub have: usize,
    pub sentence: String,
    /// Microphone level, 0..1.
    pub level: f32,
}

pub fn now() -> Now {
    let Some(f) = js() else {
        return Now::default();
    };
    let step = field(&f, "step");
    let s = |o: &JsValue, n: &str| field(o, n).as_string().unwrap_or_default();
    Now {
        state: s(&f, "state"),
        error: s(&f, "error"),
        error_kind: s(&f, "errorKind"),
        hint: s(&step, "hint"),
        have: field(&step, "have").as_f64().unwrap_or(0.0) as usize,
        sentence: s(&f, "sentence"),
        level: field(&f, "level").as_f64().unwrap_or(0.0) as f32,
    }
}

/// The headline and the line under it, for where things are.
pub fn words(n: &Now, name: &str) -> (String, String) {
    let s = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    match n.state.as_str() {
        "saved" => s(
            "Thanks, Argus will know your voice now",
            "On the fridge, say “Hi Argus, remind me…” and it'll know it's you.",
        ),
        "error" if n.error_kind == "mic" => ("The microphone didn't start".into(), n.error.clone()),
        "error" => ("Something went wrong in Argus".into(), n.error.clone()),
        "preparing" => s(
            "Getting ready",
            "Argus is fetching what it needs to learn voices. This only happens once and takes a minute or so.",
        ),
        "" | "idle" | "starting" => s(
            "Starting the microphone",
            "Allow the microphone if the browser asks.",
        ),
        "recording" => s("Listening…", "Keep going to the end of the sentence."),
        "checking" => s("Checking…", ""),
        "saving" => s("Saving", ""),
        _ => match n.hint.as_str() {
            "too_quiet" => s(
                "Argus could hardly hear you",
                "Come a little closer and read it again.",
            ),
            "too_loud" => s("That was too loud", "Step back a little and read it again."),
            "too_short" => s(
                "That was a bit short",
                "Read the whole sentence, then stop.",
            ),
            "someone_else" => (
                "That sounded like someone else".into(),
                format!("Only {name} should read these. Try that one again."),
            ),
            "ok" if n.have == SENTENCES - 1 => s("Great. Last one", "Read it when you're ready."),
            "ok" => s("Great. Now the next one", "Read it when you're ready."),
            _ => s(
                "Read this aloud",
                "In your normal voice, as if you were talking to Argus.",
            ),
        },
    }
}

/// The voice enrolment screen.
#[derive(Default)]
pub struct Enrol {
    /// Whose voice: (person id, name, colour).
    person: Option<(String, String, Color32)>,
}

impl Enrol {
    pub fn is_open(&self) -> bool {
        self.person.is_some()
    }

    /// Starts teaching Argus `name`'s voice.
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

    /// For scripts.
    pub fn debug(&self) -> serde_json::Value {
        let n = now();
        serde_json::json!({
            "open": self.is_open(),
            "person": self.person.as_ref().map(|p| p.0.clone()),
            "state": n.state,
            "hint": n.hint,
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
        egui::Area::new(egui::Id::unique("argus-voice-enrol"))
            .order(egui::Order::Foreground)
            .fixed_pos(area.min)
            .show(ctx, |ui| {
                ui.set_min_size(area.size());
                closed = draw(ui, area, &n, &name, colour);
            });
        ctx.request_repaint_after(std::time::Duration::from_millis(80));
        if closed {
            self.close();
        }
        closed
    }
}

fn draw(ui: &mut egui::Ui, area: Rect, n: &Now, name: &str, colour: Color32) -> bool {
    let p = ui.painter_at(area);
    p.rect_filled(area, CornerRadius::ZERO, BG);
    let _ = ui.interact(area, ui.scope_id().with("voice-enrol-bg"), Sense::click());
    let wide = area.width() > area.height() * 1.1 && area.width() > 700.0;
    let k = if wide {
        (area.width() / 1280.0).clamp(0.7, 1.4)
    } else {
        (area.width() / 390.0).clamp(0.8, 1.3)
    };
    let pad = if wide { 48.0 * k } else { 20.0 * k };
    let title = "Teach Argus your voice";
    p.text(
        area.left_top() + vec2(pad, 30.0 * k),
        Align2::LEFT_TOP,
        title,
        theme::regular(15.0 * k),
        TEXT_2,
    );
    let t = p.layout_no_wrap(title.into(), theme::regular(15.0 * k), TEXT_2);
    p.text(
        area.left_top() + vec2(pad + t.size().x + 8.0 * k, 30.0 * k),
        Align2::LEFT_TOP,
        format!("· {name}"),
        theme::regular(15.0 * k),
        TEXT,
    );
    let finished = n.state == "saved";
    let key = "voice-cancel";
    let r_mid = pos2(area.right() - pad, area.top() + 38.0 * k);
    let label = if finished { "Done" } else { "Cancel" };
    let cancel = big_pill(ui, &p, r_mid, label, key, k, finished);
    BUTTONS.with(|b| {
        let g = p.layout_no_wrap(label.into(), theme::regular(16.0 * k), TEXT);
        let size = vec2(g.size().x + 40.0 * k, 44.0 * k);
        let r = Rect::from_min_size(r_mid - vec2(size.x, size.y / 2.0), size);
        b.borrow_mut()
            .push((key.to_owned(), [r.min.x, r.min.y, r.width(), r.height()]))
    });

    // One column, centred.
    let w = (area.width() - 2.0 * pad).min(860.0 * k);
    let x = area.center().x - w / 2.0;
    let mut y = area.top() + if wide { 120.0 } else { 90.0 } * k;

    // Where we are: three dots.
    let have = if finished { SENTENCES } else { n.have };
    for i in 0..SENTENCES {
        let c = pos2(x + 8.0 * k + i as f32 * 26.0 * k, y + 8.0 * k);
        let (fill, r) = if i < have {
            (DONE, 7.0 * k)
        } else if i == have {
            (ACCENT, 7.0 * k)
        } else {
            (LINE, 6.0 * k)
        };
        p.circle_filled(c, r, fill);
    }
    p.text(
        pos2(x + 8.0 * k + SENTENCES as f32 * 26.0 * k, y + 8.0 * k),
        Align2::LEFT_CENTER,
        if finished {
            "All done".to_owned()
        } else {
            format!("Sentence {} of {SENTENCES}", (have + 1).min(SENTENCES))
        },
        theme::regular(14.0 * k),
        TEXT_2,
    );
    y += 36.0 * k;

    let (head, sub) = words(n, name);
    let hs = if wide { 40.0 } else { 26.0 } * k;
    let hg = p.layout(head, theme::semibold(hs), TEXT, w);
    let hh = hg.size().y;
    p.galley(pos2(x, y), hg, TEXT);
    y += hh + 10.0 * k;
    if !sub.is_empty() {
        let col = if n.state == "error" { ALERT } else { TEXT_2 };
        let g = p.layout(
            sub,
            theme::regular(if wide { 19.0 } else { 16.0 } * k),
            col,
            w,
        );
        let gh = g.size().y;
        p.galley(pos2(x, y), g, col);
        y += gh;
    }
    y += 28.0 * k;

    if finished {
        let c = pos2(area.center().x, y + 90.0 * k);
        let r = 70.0 * k;
        p.circle_filled(c, r, colour.linear_multiply(0.22));
        p.circle_stroke(c, r, Stroke::new(2.0, colour));
        p.text(
            c,
            Align2::CENTER_CENTER,
            "✓",
            theme::semibold(56.0 * k),
            colour,
        );
        return cancel;
    }
    if n.state == "error" {
        return cancel;
    }
    if n.state == "preparing" {
        // Nothing to read yet: a spinner while Argus fetches its model.
        let r = Rect::from_center_size(
            pos2(area.center().x, y + 40.0 * k),
            vec2(40.0 * k, 40.0 * k),
        );
        ui.put(r, egui::Spinner::new().size(40.0 * k).color(ACCENT));
        ui.ctx().request_repaint();
        return cancel;
    }

    // The sentence to read, big, on a card.
    let text = if n.sentence.is_empty() {
        "…".to_owned()
    } else {
        format!("“{}”", n.sentence)
    };
    let inner = w - 2.0 * 32.0 * k;
    let g = p.layout(
        text,
        theme::semibold(if wide { 34.0 } else { 24.0 } * k),
        TEXT,
        inner,
    );
    let card = Rect::from_min_size(pos2(x, y), vec2(w, g.size().y + 2.0 * 36.0 * k));
    let live = matches!(n.state.as_str(), "recording" | "checking");
    p.rect_filled(card, CornerRadius::same(24), SURFACE);
    p.rect_stroke(
        card,
        CornerRadius::same(24),
        Stroke::new(
            if live { 2.0 } else { 1.0 },
            if live { ACCENT } else { LINE },
        ),
        egui::StrokeKind::Inside,
    );
    p.galley(card.min + vec2(32.0 * k, 36.0 * k), g, TEXT);
    y = card.bottom() + 32.0 * k;

    // The level meter: bars that follow the microphone.
    let t = ui.input(|i| i.time) as f32;
    let bars = 32;
    let bw = 6.0 * k;
    let gap = 5.0 * k;
    let total = bars as f32 * (bw + gap) - gap;
    let mx = area.center().x - total / 2.0;
    let mh = 56.0 * k;
    let on = matches!(n.state.as_str(), "ready" | "recording");
    for i in 0..bars {
        let wobble = 0.55 + 0.45 * ((t * 7.0 + i as f32 * 0.9).sin() * 0.5 + 0.5);
        let centre = 1.0 - ((i as f32 - bars as f32 / 2.0).abs() / (bars as f32 / 2.0)) * 0.6;
        let h = if on {
            (n.level.sqrt() * wobble * centre * mh).max(4.0 * k)
        } else {
            4.0 * k
        };
        let bx = mx + i as f32 * (bw + gap);
        let r = Rect::from_center_size(pos2(bx + bw / 2.0, y + mh / 2.0), vec2(bw, h));
        let col = if n.state == "recording" { ACCENT } else { LINE };
        p.rect_filled(r, CornerRadius::same(3), col);
    }
    y += mh + 28.0 * k;
    if wide {
        let note = "Argus keeps these three recordings on the Argus server, so it can relearn \
                    if its model changes. They never leave the house, and you can delete them \
                    in Settings, Family. Argus uses voices to know who's asking, never as a \
                    password.";
        let g = p.layout(note.into(), theme::regular(14.0 * k), TEXT_3, w);
        p.galley(pos2(x, y), g, TEXT_3);
    }
    cancel
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(state: &str, hint: &str, have: usize) -> Now {
        Now {
            state: state.into(),
            hint: hint.into(),
            have,
            ..Default::default()
        }
    }

    #[test]
    fn says_what_to_do_next() {
        assert_eq!(words(&at("ready", "", 0), "Mia").0, "Read this aloud");
        assert_eq!(
            words(&at("ready", "ok", 1), "Mia").0,
            "Great. Now the next one"
        );
        assert_eq!(words(&at("ready", "ok", 2), "Mia").0, "Great. Last one");
        assert_eq!(
            words(&at("ready", "someone_else", 1), "Mia").1,
            "Only Mia should read these. Try that one again."
        );
        assert_eq!(words(&at("recording", "ok", 1), "Mia").0, "Listening…");
        assert!(words(&at("saved", "ok", 3), "Mia").1.contains("Hi Argus"));
        assert_eq!(words(&at("preparing", "", 0), "Mia").0, "Getting ready");
        // Only a microphone failure blames the microphone.
        let mut n = at("error", "", 0);
        n.error = "Argus couldn't download its voice model".into();
        n.error_kind = "argus".into();
        assert_eq!(words(&n, "Mia").0, "Something went wrong in Argus");
        n.error_kind = "mic".into();
        assert_eq!(words(&n, "Mia").0, "The microphone didn't start");
    }
}
