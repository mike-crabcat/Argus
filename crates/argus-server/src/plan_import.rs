//! The agent drawing a level from an uploaded plan
//! (`POST /api/plan/import`).
//!
//! The model traces rooms, doors and windows in image pixels; Argus makes
//! walls of them (`argus_plan::trace`), works out the scale from the sizes
//! written on the plan, and shows the model the result over the image with
//! a list of what looks wrong. The model corrects it until it is right or
//! out of rounds, then finishes with a summary and questions for the user
//! about what the plan can't tell. As with every agent edit, the answer is
//! a draft: nothing is saved here.

use std::sync::{Arc, Mutex};

use argus_agent::runner::{Limits, RunSpec, Tool, ToolOutcome};
use argus_agent::{AgentError, Part, ToolSpec};
use argus_plan::trace::{self, Built, Trace, TracedOpening, TracedRoom};
use argus_plan::{Background, Command, Id, Level, Plan, Point, pt};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{AppState, Role};
use crate::plan_agent::{admin, agent_of, check_batch, error_status, plan_model};
use crate::plan_image::PlanImage;

/// Drawings the model may submit; the last one stands.
const ROUNDS: usize = 6;
/// Model calls for one import, close-ups and mistakes included.
const STEPS: usize = 18;
/// A whole house is a long answer.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(300);
/// Other uploaded images sent along.
const OTHERS: usize = 2;
/// Times an unfinished drawing is sent back.
const MAX_CHECKS: usize = 3;
/// Times written sizes that disagree are sent back.
const MAX_DOUBTS: usize = 2;
const MAX_QUESTIONS: usize = 4;

#[derive(Deserialize)]
pub struct ImportRequest {
    /// An uploaded image (`POST /api/plan/assets`).
    pub asset: String,
    pub level: Id,
    /// Anything the user wants to add ("the top is north").
    #[serde(default)]
    pub notes: String,
    /// The `trace` of an earlier import of this image, to improve on it.
    #[serde(default)]
    pub trace: Option<Trace>,
    /// Answers to that import's questions.
    #[serde(default)]
    pub answers: Vec<Answer>,
}

#[derive(Deserialize)]
pub struct Answer {
    pub question: String,
    pub answer: String,
}

/// Something only the user can tell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    /// Likely answers, if there are a few.
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Deserialize)]
struct Revision {
    #[serde(default)]
    rooms: Vec<TracedRoom>,
    #[serde(default)]
    remove_rooms: Vec<String>,
    #[serde(default)]
    add_openings: Vec<TracedOpening>,
    /// Numbers from the report.
    #[serde(default)]
    remove_openings: Vec<usize>,
    #[serde(default)]
    stairs: Option<Vec<trace::TracedStairs>>,
}

const SYSTEM: &str = "\
You draw one floor of a house by tracing a plan of it. Work in image pixels: x to the right, \
y down, read off the labelled grid. Argus turns your trace into walls, so trace carefully and \
completely.

How to trace:
- Rooms: every enclosed space the plan shows, including halls and entries, stairs, pantry, WC, \
laundry, robes and cupboards big enough to step into, and the garage. Give each outline's corners \
in order along the MIDDLE of its walls, with extra corners where the room isn't a rectangle. \
Neighbouring rooms share a wall, so use the same coordinates for the shared edge. The rooms \
together must cover the whole inside of the house with no gaps and no overlaps; the hall is \
usually an L or T shape between the others.
- Porch, patio, alfresco, verandah, carport and yard: outdoor = true.
- Rooms open to each other (kitchen and dining, say) are separate rooms with an \"open\" opening \
along the whole shared edge.
- Bays and recesses belong to their room: follow the wall around them.
- Openings: every door (including sliding, double and garage doors), window and wide gap, from \
one side of the opening to the other ON the wall line, not the door leaf or its swing arc. Every \
room needs a way in.
- If a room has its size written in it, give size_mm as [across, down] as drawn (4.0 x 6.0 is \
metres: 4000, 6000). Written sizes leave out bays and alcoves.
- Stairs: besides the room they are in, give each staircase in stairs. The path runs along the \
middle of the flights from the bottom step to the top one, walking UP, with a point in the middle \
of each landing; stop where this floor's drawing stops showing them. The arrow drawn on stairs \
usually points up, but on an upper floor it may point down: when the stairs lead down from this \
floor, the end where you step onto this floor is the TOP. Count the steps in a close_up.
- Furniture, fixtures, hatching, eaves, dashed lines, dimension lines, roof lines and title \
blocks are not walls.
- Use the room names on the plan, in normal capitals (\"Bedroom 2\").

Steps: \
1. Look at the plans (use close_up for crowded parts or small text) and choose the one to trace. \
Call set_scale with three or more sizes written on it and the pixel positions of their two ends: overall dimensions if there are \
any, following each dimension line to its end marks, else the widths and depths of rooms, from \
the inner face of one wall to the inner face of the other. \
2. Argus finds the solid walls and shows them to you. Put your outlines on those lines wherever \
one belongs to the room: most rooms are bounded by them, with doors and windows in the breaks. \
Call trace_plan once with everything. \
3. Study the overlay you get back: your walls are drawn in blue over the plan, \
doors orange, windows green, rooms numbered. Compare it with the plan wall by wall, and fix what \
is off with revise_trace, sending only what changes. A listed problem can be a false alarm; use \
the picture to judge. When it matches the plan, call finish.

In finish, ask the user only what the images can't tell you and that matters for the map, such as \
two uploaded plans disagreeing, or stairs leading to a floor nobody uploaded. Never ask about \
something you can see, nor whether to trust your outlines, the written sizes or your doors: \
settle those yourself from the plan. Ask nothing if nothing is open, which is usual. The summary \
is one or two plain sentences for a home owner: which floor, how many rooms, and any spot worth a \
look. No pixels, no coordinates, nothing about these steps.";

/// The sizes' part of the trace, which has a step of its own.
fn scale_params() -> Value {
    let v = trace::trace_schema();
    json!({
        "type": "object",
        "properties": {
            "image": {"type": "integer", "description": "The image you will trace, by number."},
            "measures": v["properties"]["measures"],
        },
        "required": ["image", "measures"],
        "$defs": v["$defs"],
    })
}

/// A schema with its `$defs` and titles as a tool's parameters.
fn trace_params() -> Value {
    let mut v = trace::trace_schema();
    if let Some(o) = v.as_object_mut() {
        o.remove("$schema");
        o.remove("title");
        o.remove("description");
        if let Some(p) = o.get_mut("properties").and_then(Value::as_object_mut) {
            p.remove("measures");
        }
    }
    v
}

fn revise_params() -> Value {
    let v = trace_params();
    let list = |name: &str| v["properties"][name]["items"].clone();
    json!({
        "type": "object",
        "properties": {
            "rooms": {"type": "array", "items": list("rooms"),
                "description": "Rooms to add, or to replace (whole, by name)."},
            "remove_rooms": {"type": "array", "items": {"type": "string"}},
            "add_openings": {"type": "array", "items": list("openings")},
            "remove_openings": {"type": "array", "items": {"type": "integer"},
                "description": "Opening numbers from the last report. To move one, remove it and add it again."},
            "stairs": {"type": "array", "items": list("stairs"),
                "description": "All the stairs, in place of those traced before. Leave out to keep them."},
        },
        "$defs": v["$defs"],
    })
}

fn finish_params() -> Value {
    json!({
        "type": "object",
        "properties": {
            "summary": {"type": "string", "description": "One or two sentences on what you drew, for the user."},
            "questions": {"type": "array", "items": {
                "type": "object",
                "properties": {
                    "question": {"type": "string"},
                    "options": {"type": "array", "items": {"type": "string"},
                        "description": "Two to four likely answers, if there are some."},
                },
                "required": ["question"],
            }},
        },
        "required": ["summary", "questions"],
    })
}

/// One drawing the model made.
#[derive(Clone)]
struct Drawing {
    trace: Trace,
    built: Built,
}

/// Where the image goes on the plan.
#[derive(Clone)]
struct Place {
    background: Background,
    /// Uploaded pixels per seen pixel.
    factor: f64,
    /// The old walls were elsewhere or another size, so placed cameras and
    /// sensors may no longer be where they belong.
    moved: bool,
}

impl Place {
    /// Seen pixel to plan point.
    fn point(&self, q: [f64; 2]) -> Point {
        let b = &self.background;
        let k = b.mm_per_px * self.factor;
        let (u, v) = (q[0] * k, -q[1] * k);
        let (s, c) = b.rotation.to_radians().sin_cos();
        pt(b.offset.x + u * c - v * s, b.offset.y + u * s + v * c)
    }

    /// Keeps what is already on the plan in place where it can: the image
    /// stays put if it was the background at about this scale, or the new
    /// walls go where the old ones were.
    fn new(l: &Level, sheet: &Sheet, b: &Built) -> Self {
        let (asset, factor) = (sheet.asset.as_str(), sheet.image.factor);
        let mm_per_px = b.mm_per_px / factor;
        let old = l.background.as_ref().filter(|o| o.asset == asset);
        let mut place = Place {
            background: Background {
                asset: asset.to_owned(),
                mm_per_px,
                offset: pt(0.0, sheet.height as f64 * mm_per_px),
                rotation: 0.0,
                opacity: old.map_or(0.5, |o| o.opacity),
            },
            factor,
            moved: false,
        };
        if let Some(o) = old
            && (o.mm_per_px / mm_per_px - 1.0).abs() < 0.03
        {
            place.background = o.clone();
            return place;
        }
        let old: Vec<(Point, Point)> = l.walls.iter().filter_map(|w| l.wall_ends(w)).collect();
        if old.is_empty() {
            return place;
        }
        let new: Vec<(Point, Point)> = b
            .walls
            .iter()
            .map(|w| (place.point(w.a), place.point(w.b)))
            .collect();
        // The old drawing may show less than the new one, so match wall
        // lines rather than sizes.
        match (shift(&old, &new, true), shift(&old, &new, false)) {
            (Some(dx), Some(dy)) => {
                let o = &mut place.background.offset;
                *o = pt(o.x + dx, o.y + dy);
            }
            _ => place.moved = true,
        }
        place
    }
}

/// An uploaded image.
struct Sheet {
    asset: String,
    /// In uploaded pixels.
    height: u32,
    image: PlanImage,
}

/// How far to move `new` across (`up` walls) or up for the most wall to
/// land on `old`. None if little of the old drawing finds a match.
fn shift(old: &[(Point, Point)], new: &[(Point, Point)], up: bool) -> Option<f64> {
    // Where each wall of this direction is, and how long.
    let lines = |walls: &[(Point, Point)]| -> Vec<(f64, f64)> {
        walls
            .iter()
            .filter(|(a, b)| ((b.y - a.y).abs() > (b.x - a.x).abs()) == up)
            .map(|(a, b)| {
                let at = if up {
                    (a.x + b.x) / 2.0
                } else {
                    (a.y + b.y) / 2.0
                };
                (at, a.dist(*b))
            })
            .collect()
    };
    let (old, new) = (lines(old), lines(new));
    let total: f64 = old.iter().map(|o| o.1).sum();
    let score = |d: f64| -> f64 {
        old.iter()
            .map(|(at, len)| {
                let near: f64 = new
                    .iter()
                    .map(|n| (n.1, (n.0 + d - at).abs()))
                    .filter(|n| n.1 < 300.0)
                    .map(|n| n.0 * (1.0 - n.1 / 300.0))
                    .sum();
                near.min(*len)
            })
            .sum()
    };
    old.iter()
        .flat_map(|o| new.iter().map(move |n| o.0 - n.0))
        .map(|d| (d, score(d)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|(_, s)| *s > 0.5 * total)
        .map(|(d, _)| d)
}

struct Job {
    base: Plan,
    level: Id,
    /// The image asked for, then the other uploaded ones.
    images: Vec<Sheet>,
    /// The one being traced.
    on: usize,
    rounds: usize,
    measures: Vec<trace::Measure>,
    /// Times the written sizes were sent back for disagreeing.
    doubted: usize,
    /// Centrelines of the solid walls found, once there is a scale.
    walls: Vec<([f64; 2], [f64; 2])>,
    /// Times it was sent back to compare close-ups of its drawing with
    /// the plan.
    checks: usize,
    /// The round it was last sent back in.
    checked_at: usize,
    /// Corrections the user asked for to an earlier drawing.
    asked: String,
    /// The drawing being worked on.
    now: Option<Drawing>,
    /// The one with the fewest problems, should the run break off.
    best: Option<Drawing>,
}

impl Job {
    fn sheet(&self) -> &Sheet {
        &self.images[self.on]
    }

    /// Finds the walls at `mm_per_px` (seen pixels).
    fn find_walls(&mut self, mm_per_px: f64) {
        self.walls = self
            .sheet()
            .image
            .strokes(mm_per_px, ([0.0; 2], [f64::INFINITY; 2]));
    }

    fn set_scale(&mut self, image: usize, measures: Vec<trace::Measure>) -> ToolOutcome {
        if image == 0 || image > self.images.len() {
            return ToolOutcome::Reply(format!("There are images 1 to {}.", self.images.len()));
        }
        if image - 1 != self.on {
            // Traces don't carry over: positions are the image's own.
            self.on = image - 1;
            (self.now, self.best) = (None, None);
        }
        let t = Trace {
            measures,
            ..Default::default()
        };
        let Some((k, odd)) = trace::scale(&t) else {
            return ToolOutcome::Reply(
                "Give at least one size with its two ends. Without any written size, use a \
                 single door (820 mm)."
                    .into(),
            );
        };
        // Two sizes that disagree don't say which one is wrong.
        let sure = t.measures.len() - odd.len() >= 2;
        if !sure && self.doubted < MAX_DOUBTS {
            self.doubted += 1;
            let each: Vec<String> = t
                .measures
                .iter()
                .map(|m| {
                    let d = (m.b[0] - m.a[0]).hypot(m.b[1] - m.a[1]);
                    format!(
                        "\"{}\": {:.0} mm over {d:.0} px = {:.2} mm/px",
                        m.what,
                        m.mm,
                        m.mm / d
                    )
                })
                .collect();
            return ToolOutcome::Reply(format!(
                "These sizes don't agree on a scale, or there is only one: {}. Look closer \
                 (close_up) at where each dimension line starts and ends and which number \
                 belongs to it, and call set_scale again with at least three.",
                each.join("; ")
            ));
        }
        self.measures = t.measures;
        self.find_walls(k);
        let mut s = format!(
            "The scale is {k:.2} mm per pixel, so an 820 mm door is {:.0} pixels wide.",
            820.0 / k
        );
        if self.walls.is_empty() {
            s.push_str(" No solid walls could be made out; go by the picture.");
            return ToolOutcome::Reply(s);
        }
        s.push_str(
            " Solid walls found (middle lines; a few may be furniture, text or borders, and \
             thin or short walls may be missing):",
        );
        for (a, b) in &self.walls {
            if (a[0] - b[0]).abs() < 1.0 {
                s.push_str(&format!("\nx={:.0}, y {:.0} to {:.0}", a[0], a[1], b[1]));
            } else {
                s.push_str(&format!("\ny={:.0}, x {:.0} to {:.0}", a[1], a[0], b[0]));
            }
        }
        ToolOutcome::Show(
            s,
            vec![
                Part::Text {
                    text: "The walls found, in blue on the plan:".into(),
                },
                Part::Image {
                    media_type: "image/jpeg".into(),
                    data: self.sheet().image.with_walls(&self.walls),
                },
            ],
        )
    }

    fn draw_trace(&mut self, mut t: Trace) -> ToolOutcome {
        if self.measures.is_empty() {
            return ToolOutcome::Reply("Call set_scale first.".into());
        }
        t.measures = self.measures.clone();
        let Some((k, _)) = trace::scale(&t) else {
            return ToolOutcome::Reply("Call set_scale first.".into());
        };
        let ink = self.sheet().image.ink(k);
        let thick = self.sheet().image.thick(k);
        let mut built = match trace::build(
            &t,
            k,
            Some(&trace::Look {
                ink: &*ink,
                walls: &self.walls,
                solid: &|a, b| thick.solid(a, b),
            }),
        ) {
            Ok(b) => b,
            Err(e) => return ToolOutcome::Reply(format!("That can't be drawn: {e}.")),
        };
        drop(ink);
        let missed = self.missed(&built);
        built.problems.splice(0..0, missed);
        let d = Drawing { trace: t, built };
        if let Err(e) = self.commands(&d) {
            return ToolOutcome::Reply(format!("That can't be drawn: {e}."));
        }
        self.rounds += 1;
        let picture = self.sheet().image.overlay(&d.built, None);
        let report = self.report(&d);
        let better = self
            .best
            .as_ref()
            .is_none_or(|b| d.built.problems.len() <= b.built.problems.len());
        if better {
            self.best = Some(d.clone());
        }
        self.now = Some(d);
        ToolOutcome::Show(
            report,
            vec![
                Part::Text {
                    text: "Your drawing over the plan:".into(),
                },
                Part::Image {
                    media_type: "image/jpeg".into(),
                    data: picture,
                },
            ],
        )
    }

    /// Walls the image shows that nothing in the drawing accounts for.
    fn missed(&self, b: &Built) -> Vec<trace::Problem> {
        let k = b.mm_per_px;
        let near = 250.0 / k;
        let (lo, hi) = house(b, 600.0 / k);
        let mut found: Vec<([f64; 2], [f64; 2])> = self
            .walls
            .iter()
            .copied()
            .filter(|(a, b)| {
                [a, b]
                    .iter()
                    .all(|q| (0..2).all(|i| q[i] >= lo[i] && q[i] <= hi[i]))
            })
            .filter(|(p, q)| {
                let n = 12;
                let covered = (0..=n)
                    .filter(|i| {
                        let t = *i as f64 / n as f64;
                        let at = pt(p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t);
                        b.walls.iter().any(|w| {
                            let (c, d) = (pt(w.a[0], w.a[1]), pt(w.b[0], w.b[1]));
                            // Only walls running the same way.
                            let same = ((d.x - c.x).abs() > (d.y - c.y).abs())
                                == ((q[0] - p[0]).abs() > (q[1] - p[1]).abs());
                            same && argus_plan::geom::project(at, c, d).2 < near
                        })
                    })
                    .count();
                covered * 2 < n
            })
            .collect();
        let len = |s: &([f64; 2], [f64; 2])| (s.1[0] - s.0[0]).hypot(s.1[1] - s.0[1]);
        found.sort_by(|a, b| len(b).total_cmp(&len(a)));
        found
            .iter()
            .take(12)
            .map(|(a, b)| trace::Problem {
                message: format!(
                    "The plan shows a wall from ({:.0}, {:.0}) to ({:.0}, {:.0}) that you haven't drawn. Which rooms does it divide?",
                    a[0], a[1], b[0], b[1]
                ),
                pixels: true,
            })
            .collect()
    }

    fn report(&self, d: &Drawing) -> String {
        let k = d.built.mm_per_px;
        let mut s = format!("Drawn at {k:.2} mm per pixel. Rooms:");
        for (i, r) in d.built.rooms.iter().enumerate() {
            let poly: Vec<Point> = r.outline.iter().map(|q| pt(q[0], q[1])).collect();
            let m2 = argus_plan::geom::signed_area(&poly).abs() * k * k / 1e6;
            let corners: Vec<String> = r
                .outline
                .iter()
                .map(|q| format!("{:.0},{:.0}", q[0], q[1]))
                .collect();
            s.push_str(&format!(
                "\n{}. {} ({m2:.1} m²{}): {}",
                i + 1,
                r.name,
                if r.outdoor { ", outdoor" } else { "" },
                corners.join(" ")
            ));
        }
        s.push_str("\nOpenings:");
        for (i, o) in d.trace.openings.iter().enumerate() {
            s.push_str(&format!(
                "\n{}. {:?} {:.0},{:.0} to {:.0},{:.0}",
                i + 1,
                o.kind,
                o.a[0],
                o.a[1],
                o.b[0],
                o.b[1]
            ));
        }
        for x in &d.built.stairs {
            let path: Vec<String> = x
                .path
                .iter()
                .map(|q| format!("{:.0},{:.0}", q[0], q[1]))
                .collect();
            s.push_str(&format!(
                "\nStairs (purple, arrow pointing up the stairs): {}, {} steps, leading {:?} from this floor.",
                path.join(" to "),
                x.steps,
                x.leads
            ));
        }
        if !d.built.added.is_empty() {
            s.push_str(
                "\nThe image's walls have breaks you gave no opening for, so Argus put these in \
                 (a window in an outside wall, a door inside, open where it is wide or no door is drawn). \
                 Look at each. Where the kind is wrong, for example a front door, sliding door or \
                 garage door shown as a window, add the right kind there and it is replaced:",
            );
            for (kind, a, b) in &d.built.added {
                s.push_str(&format!(
                    "\n- {kind:?} {:.0},{:.0} to {:.0},{:.0}",
                    a[0], a[1], b[0], b[1]
                ));
            }
        }
        if d.built.problems.is_empty() {
            s.push_str("\nNothing looks wrong by itself.");
        } else {
            s.push_str("\nProblems:");
            for p in &d.built.problems {
                s.push_str(&format!("\n- {}", p.message));
            }
        }
        s.push_str(if self.rounds >= ROUNDS {
            "\nThat was the last round: call finish."
        } else {
            "\nCheck the overlay against the plan, then revise_trace or finish."
        });
        s
    }

    fn revise(&mut self, r: Revision) -> ToolOutcome {
        let Some(d) = &self.now else {
            return ToolOutcome::Reply("Call trace_plan first.".into());
        };
        if self.rounds >= ROUNDS {
            return ToolOutcome::Reply("No rounds left: call finish.".into());
        }
        let mut t = d.trace.clone();
        let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
        for name in &r.remove_rooms {
            let n = t.rooms.len();
            t.rooms.retain(|x| !same(&x.name, name));
            if t.rooms.len() == n {
                return ToolOutcome::Reply(format!("There is no room called {name:?}."));
            }
        }
        for room in r.rooms {
            match t.rooms.iter_mut().find(|x| same(&x.name, &room.name)) {
                Some(x) => *x = room,
                None => t.rooms.push(room),
            }
        }
        let mut i = 0;
        t.openings.retain(|_| {
            i += 1;
            !r.remove_openings.contains(&i)
        });
        t.openings.extend(r.add_openings);
        if let Some(stairs) = r.stairs {
            t.stairs = stairs;
        }
        self.draw_trace(t)
    }

    /// The draft: the image under the level, then the drawing in place of
    /// the level's walls and rooms.
    fn commands(&self, d: &Drawing) -> Result<(Vec<Command>, Place), String> {
        let l = self.base.level(self.level).ok_or("no such level")?;
        let place = Place::new(l, self.sheet(), &d.built);
        let mut cmds = vec![Command::SetBackground {
            level: self.level,
            background: Some(place.background.clone()),
        }];
        cmds.extend(
            d.built
                .commands(&self.base, self.level, &|q| place.point(q)),
        );
        check_batch(&self.base, &cmds)?;
        Ok((cmds, place))
    }

    fn answer(&self, d: &Drawing, summary: &str, questions: &[Question]) -> Result<Value, String> {
        let (cmds, place) = self.commands(d)?;
        let l = self.base.level(self.level).ok_or("no such level")?;
        let mut warnings: Vec<String> = Vec::new();
        if place.moved && !(l.cameras.is_empty() && l.sensors.is_empty()) {
            warnings.push(
                "The house is a different size than before: check where cameras and sensors sit."
                    .into(),
            );
        }
        warnings.extend(
            d.built
                .problems
                .iter()
                .filter(|p| !p.pixels)
                .map(|p| p.message.clone()),
        );
        Ok(json!({
            "commands": cmds,
            "summary": summary,
            "scale_mm_per_px": place.background.mm_per_px,
            "warnings": warnings,
            "questions": questions,
            "asset": self.sheet().asset,
            "trace": d.trace,
        }))
    }

    fn finish(&mut self, args: &Value) -> ToolOutcome {
        let Some(d) = &self.now else {
            return ToolOutcome::Reply("Nothing is drawn yet: call trace_plan first.".into());
        };
        // Always once, and again after a change that left something
        // looking wrong. Finishing twice in a row means it has judged that.
        let changed = self.rounds > self.checked_at;
        let again = changed && !d.built.problems.is_empty() && self.checks < MAX_CHECKS;
        if (self.checks == 0 || again) && self.rounds < ROUNDS {
            let (lo, hi) = house(&d.built, 700.0 / d.built.mm_per_px);
            let mid = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
            // A little overlap, so nothing is cut in half in both.
            let lap = [(hi[0] - lo[0]) * 0.05, (hi[1] - lo[1]) * 0.05];
            let boxes = [
                (lo, [mid[0] + lap[0], mid[1] + lap[1]]),
                ([mid[0] - lap[0], lo[1]], [hi[0], mid[1] + lap[1]]),
                ([lo[0], mid[1] - lap[1]], [mid[0] + lap[0], hi[1]]),
                ([mid[0] - lap[0], mid[1] - lap[1]], hi),
            ];
            let parts = boxes
                .iter()
                .map(|b| Part::Image {
                    media_type: "image/jpeg".into(),
                    data: self.sheet().image.overlay(&d.built, Some(*b)),
                })
                .collect();
            let mut text = String::from(
                "Not handed over yet. Here are close-ups of your drawing over the plan: top \
                 left, top right, bottom left, bottom right. Go through every room on the plan. \
                 Is it drawn, with its outline on its own walls? Is every door where the plan \
                 has it (look for the swing arcs), and every window? Fix everything that is off \
                 with one revise_trace, then call finish again. What looks wrong:",
            );
            for p in &d.built.problems {
                text.push_str(&format!("\n- {}", p.message));
            }
            if !self.asked.is_empty() {
                text.push_str(&format!(
                    "\nAnd check that each thing the user asked for is now in the drawing:\n{}",
                    self.asked
                ));
            }
            self.checks += 1;
            self.checked_at = self.rounds;
            return ToolOutcome::Show(text, parts);
        }
        let questions: Vec<Question> = args["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|q| serde_json::from_value::<Question>(q.clone()).ok())
            .filter(|q| !q.question.trim().is_empty())
            .take(MAX_QUESTIONS)
            .collect();
        match self.answer(d, args["summary"].as_str().unwrap_or(""), &questions) {
            Ok(v) => ToolOutcome::Finish(v),
            Err(e) => ToolOutcome::Reply(e),
        }
    }
}

/// The box around the drawn walls, `margin` wider.
fn house(b: &Built, margin: f64) -> ([f64; 2], [f64; 2]) {
    let mut out = ([f64::MAX; 2], [f64::MIN; 2]);
    for q in b.rooms.iter().flat_map(|r| &r.outline) {
        for (i, v) in q.iter().enumerate() {
            out.0[i] = out.0[i].min(v - margin);
            out.1[i] = out.1[i].max(v + margin);
        }
    }
    out
}

fn bad(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg.into()}))).into_response()
}

/// Drawings under way and just finished. One takes minutes, longer than a
/// browser waits for an answer, so the editor asks how it is going.
#[derive(Default)]
pub struct Jobs {
    all: Mutex<Vec<Arc<Progress>>>,
}

struct Progress {
    id: u64,
    /// What it is doing now, and the outcome once there is one.
    state: tokio::sync::watch::Sender<(String, Option<Outcome>)>,
}

type Outcome = Result<Value, (StatusCode, String)>;

/// Finished drawings kept for the editor to collect.
const KEEP: usize = 8;

impl Jobs {
    fn start(&self) -> Arc<Progress> {
        let mut all = self.all.lock().unwrap();
        let p = Arc::new(Progress {
            id: all.last().map_or(1, |p| p.id + 1),
            state: tokio::sync::watch::Sender::new(("Reading the plan…".into(), None)),
        });
        all.push(p.clone());
        let extra = all.len().saturating_sub(KEEP);
        all.drain(..extra);
        p
    }

    fn get(&self, id: u64) -> Option<Arc<Progress>> {
        let all = self.all.lock().unwrap();
        all.iter().find(|p| p.id == id).cloned()
    }
}

impl Progress {
    fn doing(&self, what: &str) {
        self.state.send_modify(|s| s.0 = what.into());
    }
}

#[derive(Deserialize)]
pub struct ProgressQuery {
    /// What the asker last saw: the answer waits until it is something
    /// else, for up to 20 seconds.
    #[serde(default)]
    seen: String,
}

/// `GET /api/plan/import/{job}`: how a drawing is going. `{"doing": ".."}`
/// until it is done, then the draft, or the error with its status.
pub async fn progress(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    UrlPath(id): UrlPath<u64>,
    Query(q): Query<ProgressQuery>,
) -> Response {
    if let Err(r) = admin(role) {
        return *r;
    }
    let Some(p) = st.plan.as_ref().and_then(|s| s.jobs.get(id)) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "The drawing was lost, perhaps because Argus restarted. Start it again."})),
        )
            .into_response();
    };
    let mut rx = p.state.subscribe();
    let news = rx.wait_for(|s| s.1.is_some() || s.0 != q.seen);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(20), news).await;
    let (doing, outcome) = p.state.borrow().clone();
    match outcome {
        None => Json(json!({"doing": doing})).into_response(),
        Some(Ok(v)) => Json(v).into_response(),
        Some(Err((code, e))) => (code, Json(json!({"error": e}))).into_response(),
    }
}

/// `POST /api/plan/import`: start drafting a level from an uploaded image.
/// Answers `{"job": n}` to follow with [`progress`].
pub async fn import(
    State(st): State<AppState>,
    axum::Extension(role): axum::Extension<Role>,
    Json(req): Json<ImportRequest>,
) -> Response {
    if let Err(r) = admin(role) {
        return *r;
    }
    let Some(store) = st.plan.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(r) = agent_of(&st) {
        return *r;
    }
    let base = store.get().plan;
    if base.level(req.level).is_none() {
        return bad("no such level");
    }
    // Decoding and scaling take a moment. An earlier trace belongs to its
    // image, which stays the first.
    let asset = req.asset.clone();
    let files = store.clone();
    let read = tokio::task::spawn_blocking(move || {
        let sheet = |id: &str| {
            let (bytes, _) = files
                .asset(id)
                .ok_or("no such image; upload it first".to_owned())?;
            let (_, (_, height)) =
                crate::plan::image_info(&bytes).ok_or("not a PNG or JPEG".to_owned())?;
            Ok::<_, String>(Sheet {
                asset: id.to_owned(),
                height,
                image: PlanImage::read(&bytes)?,
            })
        };
        let mut all = vec![sheet(&asset)?];
        let others = files.assets().into_iter().filter(|a| *a != asset);
        all.extend(others.filter_map(|a| sheet(&a).ok()).take(OTHERS));
        Ok::<_, String>(all)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let images = match read {
        Ok(r) => r,
        Err(e) => return bad(e),
    };
    let p = store.jobs.start();
    let id = p.id;
    tokio::spawn(async move {
        // On a task of its own, so that a panic ends as an error too.
        let q = p.clone();
        let out = tokio::spawn(async move { draw(&st, req, base, images, &q).await }).await;
        let out = out.unwrap_or_else(|_| {
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong while drawing.".into(),
            ))
        });
        p.state.send_modify(|s| s.1 = Some(out));
    });
    (StatusCode::ACCEPTED, Json(json!({"job": id}))).into_response()
}

/// Tokens one answer may take, thinking included. Traces took up to 30,000
/// in testing.
const LONGEST: u32 = 40_000;

/// Has the model draw `req.level` from the first of `images`.
async fn draw(
    st: &AppState,
    req: ImportRequest,
    base: Plan,
    images: Vec<Sheet>,
    progress: &Progress,
) -> Outcome {
    let agent = agent_of(st).map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            crate::agent::SET_UP.to_owned(),
        )
    })?;
    let mut text = String::from("Image 1 is the one the user picked.");
    if images.len() > 1 {
        text.push_str(
            " The others were uploaded before and may show the same floor, another floor or \
             something else. When two show the same floor, trace the cleaner one, whichever the \
             user picked: a sales plan with plain black walls beats a construction drawing \
             crowded with dimensions and notes. Use the rest for names, sizes and doors \
             the traced one leaves unclear; positions never carry over from one to another.",
        );
    }
    if let Some(l) = base.level(req.level) {
        text.push_str(&format!(" The level to draw is called {:?}.", l.name));
    }
    let correcting = req.trace.is_some();
    let notes = req.notes.trim().to_owned();
    if !notes.is_empty() && !correcting {
        text.push_str(&format!("\nNotes from the user: {notes}"));
    }
    let mut user = vec![Part::Text { text }];
    for (i, s) in images.iter().enumerate() {
        let (w, h) = s.image.size();
        user.push(Part::Text {
            text: format!("Image {}, {w} x {h} pixels, with a grid every 100:", i + 1),
        });
        user.push(Part::Image {
            media_type: "image/jpeg".into(),
            data: s.image.with_grid(),
        });
    }
    let mut job = Job {
        base,
        level: req.level,
        images,
        on: 0,
        rounds: 0,
        measures: Vec::new(),
        doubted: 0,
        walls: Vec::new(),
        checks: 0,
        checked_at: 0,
        asked: String::new(),
        now: None,
        best: None,
    };
    if let Some(t) = req.trace {
        job.measures = t.measures.clone();
        if let Some((k, _)) = trace::scale(&t) {
            job.find_walls(k);
        }
        // Carry on from the earlier drawing.
        match job.draw_trace(t) {
            ToolOutcome::Show(report, parts) => {
                user.push(Part::Text {
                    text: format!("You have already traced it. Carry on from there.\n{report}"),
                });
                user.extend(parts);
            }
            ToolOutcome::Reply(e) => return Err((StatusCode::BAD_REQUEST, e)),
            ToolOutcome::Finish(_) => {}
        }
        job.rounds = 0;
    }
    if correcting && !notes.is_empty() {
        user.push(Part::Text {
            text: format!(
                "The user looked at that drawing and says:\n{notes}\nThey know the house, so \
                 make every change they ask for, moving room outlines where it takes that. If \
                 one can't be made, say which in the summary."
            ),
        });
        job.asked = notes;
    }
    let answers: Vec<String> = req
        .answers
        .iter()
        .filter(|a| !a.answer.trim().is_empty())
        .map(|a| format!("- {} {}", a.question.trim(), a.answer.trim()))
        .collect();
    if !answers.is_empty() {
        user.push(Part::Text {
            text: format!(
                "The user answered your questions; change the drawing to match and don't ask \
                 them again:\n{}",
                answers.join("\n")
            ),
        });
    }

    let job = Arc::new(Mutex::new(job));
    let tool = |name: &str, description: &str, parameters: Value, act: Act| {
        let job = job.clone();
        Tool {
            spec: ToolSpec {
                name: name.into(),
                description: description.into(),
                parameters,
            },
            run: Box::new(move |args: &Value| {
                let mut job = job.lock().unwrap();
                let out = act(&mut job, args);
                progress.doing(if job.now.is_some() {
                    "Checking the drawing against the plan…"
                } else if !job.walls.is_empty() {
                    "Tracing the rooms…"
                } else {
                    "Reading the plan…"
                });
                out
            }),
        }
    };
    let tools = vec![
        tool(
            "close_up",
            "An enlarged part of the plan, its grid labelled in the same pixels as the whole.",
            json!({"type": "object", "properties": {
                "image": {"type": "integer"},
                "x0": {"type": "number"}, "y0": {"type": "number"},
                "x1": {"type": "number"}, "y1": {"type": "number"},
            }, "required": ["image", "x0", "y0", "x1", "y1"]}),
            |job, a| {
                let n = |k: &str| a[k].as_f64().unwrap_or(0.0);
                let i = a["image"].as_u64().unwrap_or(1).max(1) as usize - 1;
                let Some(sheet) = job.images.get(i) else {
                    return ToolOutcome::Reply("There is no such image.".into());
                };
                match sheet.image.close_up([n("x0"), n("y0")], [n("x1"), n("y1")]) {
                    Some(data) => ToolOutcome::Show(
                        "The close-up follows.".into(),
                        vec![Part::Image {
                            media_type: "image/jpeg".into(),
                            data,
                        }],
                    ),
                    None => ToolOutcome::Reply("Give a box of at least 20 x 20 pixels.".into()),
                }
            },
        ),
        tool(
            "set_scale",
            "Say how big the drawing is, from sizes written on it. Argus answers with the scale and the solid walls it finds in the image. Do this first.",
            scale_params(),
            |job, a| match serde_json::from_value::<Vec<trace::Measure>>(a["measures"].clone()) {
                Ok(m) => job.set_scale(a["image"].as_u64().unwrap_or(1) as usize, m),
                Err(e) => ToolOutcome::Reply(format!("That doesn't fit the schema: {e}")),
            },
        ),
        tool(
            "trace_plan",
            "Submit the whole trace. Argus draws it and shows you the result over the plan.",
            trace_params(),
            |job, a| {
                if job.rounds >= ROUNDS {
                    return ToolOutcome::Reply("No rounds left: call finish.".into());
                }
                match serde_json::from_value::<Trace>(a.clone()) {
                    Ok(t) => job.draw_trace(t),
                    Err(e) => ToolOutcome::Reply(format!("That doesn't fit the schema: {e}")),
                }
            },
        ),
        tool(
            "revise_trace",
            "Correct the last trace: send only what changes. You get the new overlay.",
            revise_params(),
            |job, a| match serde_json::from_value::<Revision>(a.clone()) {
                Ok(r) => job.revise(r),
                Err(e) => ToolOutcome::Reply(format!("That doesn't fit the schema: {e}")),
            },
        ),
        tool(
            "finish",
            "The drawing matches the plan: hand it to the user.",
            finish_params(),
            Job::finish,
        ),
    ];
    let out = agent
        .run(RunSpec {
            kind: "plan-import".into(),
            camera: None,
            system: SYSTEM.into(),
            user,
            tools,
            limits: Limits {
                model: plan_model(st),
                max_tokens: Some(LONGEST),
                max_steps: Some(STEPS),
                timeout: Some(PATIENCE),
                think_hard: true,
            },
        })
        .await;
    let job = job.lock().unwrap();
    // A run that broke off after drawing something still has that to show.
    let rescued = |why: &str| {
        let d = job.best.as_ref()?;
        let mut v = job.answer(d, "", &[]).ok()?;
        v["summary"] = why.into();
        Some(v)
    };
    match out {
        Ok(o) => {
            let v = o.result.or_else(|| {
                rescued("Drawn from your plan. The agent stopped before a final check, so look it over.")
            });
            let mut v = v.ok_or_else(|| {
                let said: String = o.text.chars().take(300).collect();
                (
                    StatusCode::BAD_GATEWAY,
                    format!("The model answered without drawing anything: {said}"),
                )
            })?;
            v["run"] = json!({
                "id": o.run_id, "steps": o.steps, "cost_usd": o.cost_usd,
                "input_tokens": o.usage.input_tokens, "output_tokens": o.usage.output_tokens,
            });
            Ok(v)
        }
        // The cap is the user's to know about; after anything else a
        // drawing that was made is still worth showing.
        Err(e @ AgentError::CapReached { .. }) => Err((error_status(&e), e.to_string())),
        Err(e) => rescued(&format!(
            "Drawn from your plan, but the agent was cut off before a final check, so look it \
             over ({e})."
        ))
        .ok_or_else(|| (error_status(&e), e.to_string())),
    }
}

type Act = fn(&mut Job, &Value) -> ToolOutcome;

/// A picture of the demo house and a scripted conversation about it for the
/// mock provider (tests and demos only): the first trace misses the hall
/// and puts the front door in solid wall, then both are corrected.
#[doc(hidden)]
pub mod demo {
    use argus_plan::trace::{Measure, Trace, TracedKind, TracedOpening, TracedRoom};
    use argus_plan::{Command, Id, Level, OpeningKind, Point, fixture, pt};
    use image::{Rgb, RgbImage};
    use serde_json::{Value, json};

    use crate::plan_image::PlanImage;

    /// Millimetres per picture pixel, and the white around the house.
    const MM: f64 = 20.0;
    const MARGIN: f64 = 50.0;
    const DEEP: f64 = 11_000.0;

    fn px(p: Point) -> [f64; 2] {
        [MARGIN + p.x / MM, MARGIN + (DEEP - p.y) / MM]
    }

    fn house() -> Level {
        fixture::demo_house().levels.remove(0)
    }

    /// The demo house drawn with black walls, as a PNG.
    pub fn picture() -> Vec<u8> {
        let l = house();
        let mut img = RgbImage::from_pixel(900, 650, Rgb([255, 255, 255]));
        for w in &l.walls {
            for q in argus_plan::outline::wall_pieces(&l, w) {
                let q = q.map(px);
                let span = |i: usize| {
                    let v = q.map(|c| c[i]);
                    let lo = v.iter().copied().fold(f64::MAX, f64::min);
                    let hi = v.iter().copied().fold(f64::MIN, f64::max);
                    lo.round() as u32..hi.round() as u32
                };
                for y in span(1) {
                    for x in span(0) {
                        img.put_pixel(x, y, Rgb([0, 0, 0]));
                    }
                }
            }
        }
        let mut out = std::io::Cursor::new(Vec::new());
        // Writing to memory doesn't fail.
        let _ = img.write_to(&mut out, image::ImageFormat::Png);
        out.into_inner()
    }

    /// The house as a careful model would trace it off the picture.
    fn trace() -> Trace {
        let l = house();
        let factor = PlanImage::read(&picture()).map_or(1.0, |i| i.factor);
        let seen = |p: Point| px(p).map(|v| (v / factor).round());
        let rooms = l
            .rooms
            .iter()
            .filter_map(|r| {
                Some(TracedRoom {
                    name: r.name.clone(),
                    outline: argus_plan::rooms::room_polygon(&l, r)?
                        .into_iter()
                        .map(seen)
                        .collect(),
                    outdoor: false,
                    size_mm: None,
                })
            })
            .collect();
        let openings = l
            .openings
            .iter()
            .filter_map(|o| {
                let (a, b) = l.wall_ends(l.wall(o.wall)?)?;
                let at = |d: f64| seen(a.lerp(b, d / a.dist(b)));
                Some(TracedOpening {
                    kind: match o.kind {
                        OpeningKind::Door => TracedKind::Door,
                        OpeningKind::Window => TracedKind::Window,
                    },
                    a: at(o.offset - o.width / 2.0),
                    b: at(o.offset + o.width / 2.0),
                })
            })
            .collect();
        let size = |what: &str, a: Point, b: Point| Measure {
            what: what.into(),
            a: seen(a),
            b: seen(b),
            mm: a.dist(b),
        };
        Trace {
            stairs: Vec::new(),
            rooms,
            openings,
            measures: vec![
                size("overall width", pt(0.0, 0.0), pt(16_000.0, 0.0)),
                size("overall depth", pt(0.0, 0.0), pt(0.0, DEEP)),
            ],
        }
    }

    fn call(name: &str, arguments: Value, tokens: (u64, u64)) -> Value {
        json!({
            "tool_calls": [{"name": name, "arguments": arguments}],
            "usage": {"input_tokens": tokens.0, "output_tokens": tokens.1},
        })
    }

    /// The whole import.
    pub fn import_script() -> Value {
        let good = trace();
        let mut first = good.clone();
        let hall = first.rooms.iter().position(|r| r.name == "Hall");
        let hall = first.rooms.remove(hall.unwrap_or(0));
        // The front door, traced where the wall is solid.
        let door = first.openings.remove(0);
        let mut wrong = door.clone();
        // The outside wall of bedroom 1, which has no window there.
        let left = first.rooms[0].outline.iter().map(|q| q[0]);
        let left = left.fold(f64::MAX, f64::min);
        for (q, up) in [(&mut wrong.a, 50.0), (&mut wrong.b, 110.0)] {
            *q = [left, q[1] - up];
        }
        first.openings.push(wrong);
        let finish = json!({
            "summary": "A single-storey house, 16 x 11 m, with a double garage.",
            "questions": [{
                "question": "Is there an upstairs?",
                "options": ["Yes", "No"],
            }],
        });
        json!([
            call(
                "set_scale",
                json!({"image": 1, "measures": good.measures}),
                (3000, 300)
            ),
            call(
                "trace_plan",
                json!({"rooms": first.rooms, "openings": first.openings}),
                (5200, 4100)
            ),
            call(
                "revise_trace",
                json!({
                    "rooms": [hall],
                    "remove_openings": [first.openings.len()],
                    "add_openings": [door],
                }),
                (9800, 400)
            ),
            // The first one is sent back with close-ups.
            call("finish", finish.clone(), (12_000, 100)),
            call("finish", finish, (15_000, 100)),
        ])
    }

    /// "The garage is 6.2 m deep", for the demo house on `level`: first
    /// with a wall that isn't there, then right.
    pub fn ask_script(level: Id) -> Value {
        let l = house();
        let to = |x: f64, y: f64| Command::MoveNode {
            level,
            node: l.node_near(pt(x, 6500.0), 1.0).map_or(Id(0), |n| n.id),
            to: pt(x, y),
        };
        let right: Vec<Command> = [10_000.0, 11_500.0, 13_000.0, 16_000.0]
            .into_iter()
            .filter(|x| l.node_near(pt(*x, 6500.0), 1.0).is_some())
            .map(|x| to(x, 6200.0))
            .collect();
        let mut wrong = right.clone();
        wrong.push(Command::DeleteEntity {
            level,
            id: Id(999_999),
        });
        let submit = |cmds: &[Command]| {
            call(
                "submit_commands",
                json!({
                    "summary": "Moved the garage's back wall in so it is 6.2 m deep.",
                    "commands": cmds,
                }),
                (2600, 300),
            )
        };
        json!([submit(&wrong), submit(&right)])
    }
}
