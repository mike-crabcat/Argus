//! Signing in by code, for an app that can't be handed a token: an iPhone
//! Home Screen app keeps its storage apart from Safari, so the QR code's
//! sign-in link (which opens in Safari) never reaches it.
//!
//! While signed out, the app asks the server for a short code and shows
//! it. Someone signed in as admin types the code into Phones on another
//! device; meanwhile this app asks every couple of seconds whether it was
//! approved, and if so collects its own device token. Codes expire, so a
//! new one is fetched when the old one runs out.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui;

use super::{get_text, now_ms, request, sleep_ms};
use crate::{PairPoll, PairStart, device_hint};

/// How often to ask whether the code was approved.
const POLL_MS: i32 = 2000;

#[derive(Default)]
struct State {
    /// The code on screen and when it expires (page clock, ms).
    code: Option<(String, f64)>,
    /// Couldn't get a code: why.
    error: Option<String>,
    /// The token, once approved, for the app to pick up.
    approved: Option<String>,
    /// Bumped by [`CodeSignIn::stop`]; a loop from an older run quits.
    run: u64,
    running: bool,
}

#[derive(Default)]
pub struct CodeSignIn {
    state: Rc<RefCell<State>>,
}

impl CodeSignIn {
    /// Starts asking for a code, unless already doing so.
    pub fn ensure(&self, ctx: &egui::Context) {
        let run = {
            let mut s = self.state.borrow_mut();
            if s.running || s.approved.is_some() {
                return;
            }
            s.running = true;
            s.run
        };
        let (st, ctx) = (self.state.clone(), ctx.clone());
        wasm_bindgen_futures::spawn_local(async move { run_loop(st, ctx, run).await });
    }

    /// Stops asking and forgets the code (signed in some other way).
    pub fn stop(&self) {
        let mut s = self.state.borrow_mut();
        s.run += 1;
        s.running = false;
        s.code = None;
        s.error = None;
    }

    /// The token, once the code was approved (given out once).
    pub fn take_token(&self) -> Option<String> {
        self.state.borrow_mut().approved.take()
    }

    /// The code to show and when it expires (page clock, ms).
    pub fn code(&self) -> Option<(String, f64)> {
        self.state.borrow().code.clone()
    }

    pub fn error(&self) -> Option<String> {
        self.state.borrow().error.clone()
    }
}

fn hint() -> String {
    let ua = web_sys::window()
        .and_then(|w| w.navigator().user_agent().ok())
        .unwrap_or_default();
    device_hint(&ua).to_owned()
}

async fn run_loop(st: Rc<RefCell<State>>, ctx: egui::Context, run: u64) {
    let current = |st: &Rc<RefCell<State>>| st.borrow().run == run;
    let body = serde_json::json!({ "name": hint() }).to_string();
    while current(&st) {
        // A fresh code.
        let start = request("POST", "/api/pair", Some(&body), None)
            .await
            .and_then(|b| serde_json::from_str::<PairStart>(&b).map_err(|e| e.to_string()));
        if !current(&st) {
            return;
        }
        let start = match start {
            Ok(p) => p,
            Err(e) => {
                {
                    let mut s = st.borrow_mut();
                    s.code = None;
                    s.error = Some(if e == "devices are not enabled" {
                        "This Argus can't add devices.".into()
                    } else {
                        "Can't reach Argus. Trying again…".into()
                    });
                }
                ctx.request_repaint();
                sleep_ms(5000).await;
                continue;
            }
        };
        // The server's clock and ours may differ: count down on ours.
        let left = (start.expires_ms - js_sys::Date::now() as i64).max(0) as f64;
        let expires = now_ms() + left;
        {
            let mut s = st.borrow_mut();
            s.code = Some((start.code.clone(), expires));
            s.error = None;
        }
        ctx.request_repaint();
        // Ask until approved or expired.
        let path = format!("/api/pair/{}", start.secret);
        loop {
            sleep_ms(POLL_MS).await;
            if !current(&st) {
                return;
            }
            ctx.request_repaint(); // the countdown
            match get_text(&path, None).await {
                Ok(b) => match serde_json::from_str::<PairPoll>(&b) {
                    Ok(PairPoll::Approved { token }) => {
                        if current(&st) {
                            let mut s = st.borrow_mut();
                            s.approved = Some(token);
                            s.running = false;
                            s.code = None;
                        }
                        ctx.request_repaint();
                        return;
                    }
                    Ok(PairPoll::Waiting { .. }) => {}
                    Err(_) => break,
                },
                // Expired or unknown: get a new code.
                Err(e) if e.starts_with("no such pairing code") => break,
                // A network blip: keep asking until the code runs out.
                Err(_) if now_ms() < expires => {}
                Err(_) => break,
            }
        }
    }
}
