//! What a camera tile shows until its video plays: the last picture we had
//! of that camera, either the last video frame of a tile that has closed
//! or a small still from the server, whichever is newer. Always drawn with
//! its age, so it can't pass for live.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use eframe::egui;
use eframe::egui_wgpu::RenderState;

use super::tile::{Texture, Tile};
use super::{fetch_still, now_ms};

/// Ask the server for a camera's still at most this often, ms.
const ASK_EVERY_MS: f64 = 5_000.0;

enum Picture {
    Frame(Texture),
    Still(egui::TextureHandle),
}

struct Held {
    picture: Picture,
    /// When it was taken (page ms).
    at_ms: f64,
}

/// A picture to draw, and when it was taken (page ms).
#[derive(Clone, Copy)]
pub struct Placeholder {
    pub texture: (egui::TextureId, (u32, u32)),
    pub at_ms: f64,
}

struct Arrived {
    camera: String,
    image: egui::ColorImage,
    at_ms: f64,
}

#[derive(Default)]
pub struct Stills {
    held: HashMap<String, Held>,
    asked_ms: HashMap<String, f64>,
    /// Replaced on sign-out, so late replies go nowhere.
    arrived: Rc<RefCell<Vec<Arrived>>>,
}

impl Stills {
    /// Fetches `camera`'s still, unless we did just now.
    pub fn ask(&mut self, ctx: &egui::Context, camera: &str, token: Option<&str>) {
        let now = now_ms();
        if self
            .asked_ms
            .get(camera)
            .is_some_and(|t| now - t < ASK_EVERY_MS)
        {
            return;
        }
        self.asked_ms.insert(camera.to_owned(), now);
        let (arrived, ctx) = (self.arrived.clone(), ctx.clone());
        let (camera, token) = (camera.to_owned(), token.map(str::to_owned));
        wasm_bindgen_futures::spawn_local(async move {
            let path = format!("/api/cameras/{camera}/still");
            // No still (an older server, a camera that never connected):
            // the tile says "Connecting…" as before.
            if let Ok((size, rgba, age_ms)) = fetch_still(&path, token.as_deref()).await {
                arrived.borrow_mut().push(Arrived {
                    camera,
                    image: egui::ColorImage::from_rgba_unmultiplied(size, &rgba),
                    at_ms: now_ms() - age_ms,
                });
                ctx.request_repaint();
            }
        });
    }

    /// Whether we've ever asked for `camera`'s still.
    pub fn asked(&self, camera: &str) -> bool {
        self.asked_ms.contains_key(camera)
    }

    /// Takes in stills that have arrived. Call every frame.
    pub fn update(&mut self, ctx: &egui::Context, rs: &RenderState) {
        let arrived = std::mem::take(&mut *self.arrived.borrow_mut());
        for a in arrived {
            let tex = ctx.load_texture(
                format!("camera-still-{}", a.camera),
                a.image,
                egui::TextureOptions::LINEAR,
            );
            self.put(rs, a.camera, Picture::Still(tex), a.at_ms);
        }
    }

    /// Keeps the last frame of a tile that is about to close, and frees
    /// what else it holds on the GPU.
    pub fn keep(&mut self, rs: &RenderState, tile: &mut Tile) {
        if let Some((tex, at_ms)) = tile.take_picture() {
            self.put(rs, tile.camera.clone(), Picture::Frame(tex), at_ms);
        }
        tile.release(rs);
    }

    fn put(&mut self, rs: &RenderState, camera: String, picture: Picture, at_ms: f64) {
        let unused = if self.held.get(&camera).is_some_and(|h| h.at_ms > at_ms) {
            Some(picture)
        } else {
            self.held
                .insert(camera, Held { picture, at_ms })
                .map(|h| h.picture)
        };
        if let Some(Picture::Frame(t)) = unused {
            t.free(rs);
        }
    }

    pub fn get(&self, camera: &str) -> Option<Placeholder> {
        self.held.get(camera).map(|h| Placeholder {
            texture: match &h.picture {
                Picture::Frame(t) => t.id_and_size(),
                Picture::Still(t) => {
                    let [w, h] = t.size();
                    (t.id(), (w as u32, h as u32))
                }
            },
            at_ms: h.at_ms,
        })
    }

    /// Signed out: drops every picture.
    pub fn forget(&mut self, rs: &RenderState) {
        for (_, h) in self.held.drain() {
            if let Picture::Frame(t) = h.picture {
                t.free(rs);
            }
        }
        self.asked_ms.clear();
        self.arrived = Rc::default();
    }
}
