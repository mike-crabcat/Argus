//! Push-to-talk on the Today screen. The talking itself happens in
//! `static/voice.js` (`window.argusVoice`): the browser streams the
//! microphone to the speech model over WebRTC, and Argus starts the call and
//! runs the model's tools (lists, reminders, calendar, weather, the house).
//! Here: the round talk button, and while a call is on, a full-screen card
//! with what the model is doing and live captions of both sides.

use std::f32::consts::TAU;

use eframe::egui::{self, Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, pos2, vec2};
use wasm_bindgen::{JsCast, JsValue};

use super::theme::{self, ACCENT, ALERT, BG, LINE, SURFACE, TEXT, TEXT_2, TEXT_3};

/// What `window.argusVoice` says now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Now {
    /// "idle", "connecting", "listening", "thinking", "speaking" or "error".
    pub state: String,
    /// Captions, oldest first: (spoken by the person here, text).
    pub lines: Vec<(bool, String)>,
    pub error: String,
    /// Who Argus recognised by voice (on the fridge): name, and sure?
    pub speaker: Option<(String, bool)>,
}

impl Now {
    /// A call is on (or just failed and wants reading).
    pub fn active(&self) -> bool {
        !matches!(self.state.as_str(), "" | "idle" | "warming" | "warm")
    }
}

fn voice_js() -> Option<JsValue> {
    let w = web_sys::window()?;
    js_sys::Reflect::get(&w, &"argusVoice".into())
        .ok()
        .filter(|v| v.is_object())
}

fn field(o: &JsValue, name: &str) -> JsValue {
    js_sys::Reflect::get(o, &name.into()).unwrap_or(JsValue::UNDEFINED)
}

/// Reads `window.argusVoice` (empty if voice.js didn't load).
pub fn now() -> Now {
    let Some(v) = voice_js() else {
        return Now::default();
    };
    let lines = js_sys::Array::from(&field(&v, "lines"))
        .iter()
        .map(|l| {
            (
                field(&l, "who").as_string().as_deref() == Some("you"),
                field(&l, "text").as_string().unwrap_or_default(),
            )
        })
        .filter(|(_, t)| !t.trim().is_empty())
        .collect();
    let who = field(&field(&v, "wake"), "speaker");
    let speaker = field(&who, "name").as_string().map(|n| {
        let sure = field(&who, "level").as_string().as_deref() == Some("sure");
        (n, sure)
    });
    Now {
        state: field(&v, "state").as_string().unwrap_or_default(),
        lines,
        error: field(&v, "error").as_string().unwrap_or_default(),
        speaker,
    }
}

fn call(method: &str, arg: Option<&str>) {
    let Some(v) = voice_js() else { return };
    if let Ok(f) = field(&v, method).dyn_into::<js_sys::Function>() {
        let _ = match arg {
            Some(a) => f.call1(&v, &a.into()),
            None => f.call0(&v),
        };
    }
}

/// Plays the doorbell's ding-dong.
pub fn ding() {
    call("ding", None);
}

/// Ding-dong, then says `text` out loud (who's at the door).
pub fn announce(text: &str) {
    call("announce", Some(text));
}

/// Listens for the wake word (if it's on in Settings > Voice), from now on.
pub fn listen(token: Option<&str>) {
    call("listen", Some(token.unwrap_or_default()));
}

/// The wake word's state ("off", "starting", "listening", "error") and
/// phrase ("Hi Argus").
pub fn wake() -> (String, String) {
    let Some(v) = voice_js() else {
        return ("off".into(), String::new());
    };
    let w = field(&v, "wake");
    (
        field(&w, "state").as_string().unwrap_or_default(),
        field(&w, "phrase").as_string().unwrap_or_default(),
    )
}

/// Connects in the background (mic off) so a tap is answered at once.
/// Does nothing unless the microphone is already allowed.
/// With `keep` (the fridge) the call stays open, renewed every ten minutes:
/// an open call with the mic off costs nothing.
pub fn warm(token: Option<&str>, keep: bool) {
    let Some(v) = voice_js() else { return };
    if let Ok(f) = field(&v, "warm").dyn_into::<js_sys::Function>() {
        let _ = f.call2(&v, &token.unwrap_or_default().into(), &keep.into());
    }
}

/// Starts a call as this device (asks for the microphone the first time).
pub fn start(token: Option<&str>) {
    call("start", Some(token.unwrap_or_default()));
}

/// Stops Argus mid-sentence so you can talk (the mic is off while it
/// speaks).
pub fn interrupt() {
    call("interrupt", None);
}

pub fn stop() {
    call("stop", None);
    call("reset", None);
}

/// A microphone drawn with lines, centred on `c`, `s` tall.
fn mic(p: &egui::Painter, c: Pos2, s: f32, colour: Color32) {
    let w = s * 0.36;
    let body = Rect::from_center_size(c - vec2(0.0, s * 0.16), vec2(w, s * 0.56));
    p.rect_filled(body, CornerRadius::same((w / 2.0) as u8), colour);
    let stroke = Stroke::new((s * 0.075).max(1.5), colour);
    let r = s * 0.3;
    let centre = c - vec2(0.0, s * 0.08);
    let arc: Vec<Pos2> = (0..=16)
        .map(|i| {
            let a = TAU / 2.0 * i as f32 / 16.0;
            centre + vec2(-r * a.cos(), r * a.sin())
        })
        .collect();
    p.add(egui::Shape::line(arc, stroke));
    p.line_segment([centre + vec2(0.0, r), c + vec2(0.0, s * 0.42)], stroke);
    p.line_segment(
        [c + vec2(-s * 0.16, s * 0.42), c + vec2(s * 0.16, s * 0.42)],
        stroke,
    );
}

/// The round talk button, `d` across, centred on `c`. True when pressed.
pub fn talk_button(ui: &mut egui::Ui, p: &egui::Painter, c: Pos2, d: f32) -> (bool, Rect) {
    let r = Rect::from_center_size(c, vec2(d, d));
    let resp = ui.interact(r, ui.scope_id().with("voice-talk"), Sense::click());
    let fill = if resp.hovered() {
        ACCENT
    } else {
        ACCENT.linear_multiply(0.9)
    };
    p.circle_filled(
        c + vec2(0.0, d * 0.04),
        d / 2.0,
        Color32::from_black_alpha(90),
    );
    p.circle_filled(c, d / 2.0, fill);
    mic(p, c, d * 0.5, BG);
    (resp.clicked(), r)
}

/// The call card over `area`, with `k` the type scale. Returns the "Done"
/// button's rect and whether it (or a tap outside the card) was pressed.
pub fn overlay(ui: &mut egui::Ui, area: Rect, now: &Now, k: f32) -> (bool, Rect) {
    let p = ui.painter_at(area);
    let t = ui.input(|i| i.time) as f32;
    ui.ctx().request_repaint();
    p.rect_filled(area, CornerRadius::ZERO, Color32::from_black_alpha(215));
    let back = ui.interact(area, ui.scope_id().with("voice-scrim"), Sense::click());

    let w = (area.width() - 40.0).min(760.0 * k.max(1.0));
    let h = (area.height() - 40.0).min(560.0 * k);
    let card = Rect::from_center_size(area.center(), vec2(w, h));
    p.rect_filled(card, CornerRadius::same(theme::TILE_RADIUS * 2), SURFACE);
    p.rect_stroke(
        card,
        CornerRadius::same(theme::TILE_RADIUS * 2),
        Stroke::new(1.0, LINE),
        egui::StrokeKind::Inside,
    );

    // The orb: breathes while listening, ripples while speaking, spins
    // while thinking or connecting.
    let oc = pos2(card.center().x, card.top() + 90.0 * k);
    let base = 38.0 * k;
    let (word, colour) = match now.state.as_str() {
        "connecting" => ("Connecting…", TEXT_2),
        "listening" => ("Listening", ACCENT),
        "thinking" => ("Thinking…", ACCENT),
        "speaking" => ("Speaking", ACCENT),
        "error" => ("Voice isn't working", ALERT),
        _ => ("", TEXT_2),
    };
    match now.state.as_str() {
        "listening" => {
            let s = 1.0 + 0.06 * (t * 2.4).sin();
            p.circle_filled(oc, base * 1.45 * s, colour.linear_multiply(0.12));
            p.circle_filled(oc, base * s, colour);
        }
        "speaking" => {
            for i in 0..3 {
                let f = ((t * 0.9) + i as f32 / 3.0).fract();
                p.circle_stroke(
                    oc,
                    base * (1.0 + f * 0.9),
                    Stroke::new(2.0 * k, colour.linear_multiply(1.0 - f)),
                );
            }
            p.circle_filled(oc, base, colour);
        }
        "thinking" | "connecting" => {
            p.circle_filled(oc, base, colour.linear_multiply(0.25));
            let a0 = t * 4.0;
            let arc: Vec<Pos2> = (0..=20)
                .map(|i| {
                    let a = a0 + TAU * 0.3 * i as f32 / 20.0;
                    oc + vec2(a.cos(), a.sin()) * base * 1.25
                })
                .collect();
            p.add(egui::Shape::line(arc, Stroke::new(3.0 * k, colour)));
        }
        _ => {
            p.circle_filled(oc, base, colour.linear_multiply(0.3));
        }
    }
    mic(
        &p,
        oc,
        base * 1.05,
        if now.state == "error" { TEXT } else { BG },
    );
    // While Argus talks the mic is off; a tap on the orb (or the card)
    // stops it and listens.
    let tap = ui.interact(card, ui.scope_id().with("voice-card"), Sense::click());
    if now.state == "speaking" && tap.clicked() {
        interrupt();
    }

    // Who Argus thinks is talking (by voice, on the fridge).
    if let Some((name, sure)) = &now.speaker {
        let label = if *sure {
            name.clone()
        } else {
            format!("{name}?")
        };
        let g = p.layout_no_wrap(label, theme::regular(15.0 * k), TEXT);
        let chip = Rect::from_min_size(
            card.left_top() + vec2(24.0 * k, 24.0 * k),
            vec2(g.size().x + 40.0 * k, 32.0 * k),
        );
        p.rect_filled(chip, CornerRadius::same(theme::PILL_RADIUS), BG);
        p.circle_filled(
            pos2(chip.left() + 16.0 * k, chip.center().y),
            4.0 * k,
            if *sure { ACCENT } else { TEXT_3 },
        );
        p.galley(
            pos2(chip.left() + 28.0 * k, chip.center().y - g.size().y / 2.0),
            g,
            TEXT,
        );
    }
    p.text(
        oc + vec2(0.0, base * 1.9 + 16.0 * k),
        Align2::CENTER_CENTER,
        word,
        theme::semibold(20.0 * k),
        TEXT,
    );
    if now.state == "speaking" {
        p.text(
            oc + vec2(0.0, base * 1.9 + 42.0 * k),
            Align2::CENTER_CENTER,
            "Tap to interrupt",
            theme::regular(14.0 * k),
            TEXT_3,
        );
    }

    // Captions, newest at the bottom, older ones fading out above.
    let pad = 32.0 * k;
    let text_w = card.width() - pad * 2.0;
    let done_h = 48.0 * k;
    let bottom = card.bottom() - pad - done_h - 20.0 * k;
    let top = oc.y + base * 1.9 + 64.0 * k;
    let mut y = bottom;
    let mut lines: Vec<(bool, String)> = now.lines.clone();
    if now.state == "error" && !now.error.is_empty() {
        lines.push((false, now.error.clone()));
    } else if lines.is_empty() {
        let hint = match now.state.as_str() {
            "connecting" => "",
            _ => "Try “add milk to the shopping list” or “what's on today?”",
        };
        if !hint.is_empty() {
            let g = p.layout(hint.into(), theme::regular(18.0 * k), TEXT_3, text_w);
            p.galley(pos2(card.center().x - g.size().x / 2.0, top), g, TEXT_3);
        }
    }
    for (i, (you, text)) in lines.iter().rev().enumerate() {
        let size = if i == 0 { 22.0 } else { 18.0 } * k;
        let colour = if *you { TEXT_2 } else { TEXT };
        let fade = 1.0 - (i as f32 * 0.28).min(0.75);
        let font = if *you {
            theme::regular(size)
        } else {
            theme::semibold(size)
        };
        let shown = if *you {
            format!("“{text}”")
        } else {
            text.clone()
        };
        let g = p.layout(shown, font, colour.linear_multiply(fade), text_w);
        if y - g.size().y < top {
            break;
        }
        y -= g.size().y;
        let x = if *you {
            card.right() - pad - g.size().x
        } else {
            card.left() + pad
        };
        p.galley(pos2(x, y), g, colour);
        y -= 14.0 * k;
    }

    // Done.
    let label = if now.state == "error" {
        "Close"
    } else {
        "Done"
    };
    let g = p.layout_no_wrap(label.into(), theme::semibold(18.0 * k), TEXT);
    let r = Rect::from_center_size(
        pos2(card.center().x, card.bottom() - pad - done_h / 2.0),
        vec2(g.size().x + 64.0 * k, done_h),
    );
    let resp = ui.interact(r, ui.scope_id().with("voice-done"), Sense::click());
    p.rect_filled(
        r,
        CornerRadius::same(theme::PILL_RADIUS),
        if resp.hovered() { LINE } else { BG },
    );
    p.rect_stroke(
        r,
        CornerRadius::same(theme::PILL_RADIUS),
        Stroke::new(1.0, LINE),
        egui::StrokeKind::Inside,
    );
    p.galley(r.center() - g.size() / 2.0, g, TEXT);
    (resp.clicked() || back.clicked(), r)
}
