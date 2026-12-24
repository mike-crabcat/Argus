//! Turns rooms traced over a plan image into walls that meet.
//!
//! A model reading a plan is good at saying "this room's outline is here"
//! and bad at bookkeeping: walls it lists one by one stop short of each
//! other, so rooms never close. So it traces room outlines, in image
//! pixels, and this module does the rest: straightens the edges, brings
//! edges that are the same wall onto one line (moved onto the image's ink
//! when there is some), splits them where they meet, puts doors and
//! windows into the walls they lie on, and works out the scale from the
//! sizes written on the drawing. Then it says what still looks wrong.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::command::{Command, End};
use crate::geom::{Point, contains, project, pt, segments_cross, signed_area};
use crate::model::{Id, Leads, Level, OpeningKind, Plan};
use crate::rooms::{area_m2, faces, room_polygon};

/// Outside and inside wall thickness, mm.
const EXT: f64 = 230.0;
const INT: f64 = 90.0;
/// Edges this close (mm) are the same wall.
const SAME_WALL: f64 = 200.0;
/// A door or window this close (mm) to a wall belongs in it.
const OPENING_REACH: f64 = 450.0;
/// Shorter wall pieces and openings aren't worth keeping, mm.
const SCRAP: f64 = 120.0;

/// Narrower breaks in a wall are joints, piers' edges or specks, mm.
const BREAK: f64 = 420.0;
/// Double doors; wider breaks in an inside wall are open, mm.
const WIDEST_DOOR: f64 = 1900.0;

type Px = [f64; 2];

/// What the model read off the image. Positions are image pixels, x right
/// and y down.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Trace {
    /// Every room and hall, and outdoor areas drawn on the plan.
    pub rooms: Vec<TracedRoom>,
    #[serde(default)]
    pub openings: Vec<TracedOpening>,
    /// Distances with a written length, for the scale. Two or more, long
    /// ones, both across and up the drawing.
    #[serde(default)]
    pub measures: Vec<Measure>,
    /// Stairs drawn on this floor. Trace the space they are in as a room
    /// too.
    #[serde(default)]
    pub stairs: Vec<TracedStairs>,
}

/// Stairs as this floor's plan shows them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TracedStairs {
    /// The middle of the stairs from the bottom step to the top one, always
    /// walking UP, whichever way the drawing's arrow points. One point at
    /// each end and one in the middle of each landing where they turn; a
    /// half landing (a U-turn) takes two, one in line with each flight.
    pub path: Vec<Px>,
    /// How wide the stairs are, in pixels.
    pub width: f64,
    /// How many steps are drawn, over all flights: the spaces between the
    /// step lines, without landings.
    pub steps: u32,
    /// Whether they go up or down from this floor.
    pub leads: Leads,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TracedRoom {
    pub name: String,
    /// The corners in order, along the middle of the surrounding walls, so
    /// rooms sharing a wall share that edge.
    pub outline: Vec<Px>,
    /// A porch, patio, alfresco or yard: drawn as an area, without walls.
    #[serde(default)]
    pub outdoor: bool,
    /// The size written in the room, in mm: [across, up] as drawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mm: Option<[f64; 2]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TracedKind {
    Door,
    Window,
    /// No wall at all here: rooms that run into each other.
    Open,
}

/// A door, window or gap, from one side of it to the other along the wall.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TracedOpening {
    pub kind: TracedKind,
    pub a: Px,
    pub b: Px,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Measure {
    /// What it is ("overall width").
    pub what: String,
    pub a: Px,
    pub b: Px,
    pub mm: f64,
}

/// How much of the line from `a` to `b` (image pixels) lies on wall ink,
/// 0 to 1.
pub type Ink<'a> = dyn Fn(Px, Px) -> f64 + 'a;

/// The JSON Schema for a [`Trace`].
pub fn trace_schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Trace)).expect("schema is JSON")
}

/// What the image itself shows, to hold a trace against.
pub struct Look<'a> {
    pub ink: &'a Ink<'a>,
    /// Centrelines of the solid walls found in it.
    pub walls: &'a [(Px, Px)],
    /// The stretches of a line, as distances from its start, that solid
    /// wall runs along, in order and apart.
    pub solid: &'a Solid<'a>,
}

/// See [`Look::solid`].
pub type Solid<'a> = dyn Fn(Px, Px) -> Vec<(f64, f64)> + 'a;

impl Look<'_> {
    /// Whether the drawing has solid walls to go by. A pencil sketch or a
    /// plan with outlined walls may not.
    fn drawn_solid(&self) -> bool {
        self.walls.len() >= 6
    }

    /// The breaks in a solid wall from `a` to `b`, as distances from `a`:
    /// doors, windows and gaps. `least` is the narrowest worth noting.
    fn breaks(&self, a: Px, b: Px, least: f64) -> Vec<(f64, f64)> {
        let len = dist(a, b);
        let mut at = 0.0;
        let mut out = Vec::new();
        for (lo, hi) in (self.solid)(a, b) {
            if lo - at >= least {
                out.push((at, lo));
            }
            at = hi.max(at);
        }
        if len - at >= least {
            out.push((at, len));
        }
        out
    }
}

/// A traced plan made into a level's contents.
#[derive(Clone, Debug)]
pub struct Built {
    pub mm_per_px: f64,
    pub walls: Vec<BuiltWall>,
    pub rooms: Vec<BuiltRoom>,
    /// Things to look at again.
    pub problems: Vec<Problem>,
    /// Doors, windows and gaps nobody traced, put in where the image's
    /// walls have breaks: what, from, to.
    pub added: Vec<(TracedKind, Px, Px)>,
    pub stairs: Vec<TracedStairs>,
}

/// Something that looks wrong in a traced plan.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub message: String,
    /// It names image positions, so it only means something to the model.
    pub pixels: bool,
}

impl Problem {
    fn plain(message: String) -> Self {
        Problem {
            message,
            pixels: false,
        }
    }

    fn spot(message: String) -> Self {
        Problem {
            message,
            pixels: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BuiltWall {
    /// Ends in image pixels.
    pub a: Px,
    pub b: Px,
    pub outside: bool,
    /// Doors and windows: kind, centre from `a` and width, in pixels.
    pub openings: Vec<(OpeningKind, f64, f64)>,
}

#[derive(Clone, Debug)]
pub struct BuiltRoom {
    pub name: String,
    pub outline: Vec<Px>,
    pub outdoor: bool,
    /// Where the label goes: well inside.
    pub at: Px,
}

fn p(a: Px) -> Point {
    pt(a[0], a[1])
}

fn dist(a: Px, b: Px) -> f64 {
    p(a).dist(p(b))
}

fn median(v: &mut [f64]) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    match n {
        0 => None,
        n if n % 2 == 1 => Some(v[n / 2]),
        n => Some((v[n / 2 - 1] + v[n / 2]) / 2.0),
    }
}

fn bounds(o: &[Px]) -> (Px, Px) {
    o.iter()
        .fold(([f64::MAX; 2], [f64::MIN; 2]), |(lo, hi), q| {
            (
                [lo[0].min(q[0]), lo[1].min(q[1])],
                [hi[0].max(q[0]), hi[1].max(q[1])],
            )
        })
}

/// Millimetres per pixel from the written sizes, and which of them
/// disagree with the rest. None without any usable size.
pub fn scale(t: &Trace) -> Option<(f64, Vec<String>)> {
    // What, millimetres per pixel, pixels.
    let mut found: Vec<(String, f64, f64)> = Vec::new();
    for m in &t.measures {
        let d = dist(m.a, m.b);
        if d > 1.0 && m.mm > 0.0 {
            found.push((format!("\"{}\" ({:.0} mm)", m.what, m.mm), m.mm / d, d));
        }
    }
    let measures = found.len();
    for r in &t.rooms {
        let Some([w, h]) = r.size_mm.filter(|s| s[0] > 0.0 && s[1] > 0.0) else {
            continue;
        };
        let (lo, hi) = bounds(&r.outline);
        let (pw, ph) = (hi[0] - lo[0], hi[1] - lo[1]);
        if pw > 1.0 && ph > 1.0 {
            // Written sizes are inside the walls; outlines run along their
            // middles.
            let k = ((w + INT) / pw * ((h + INT) / ph)).sqrt();
            found.push((
                format!("the size written in {}", r.name),
                k,
                (pw * ph).sqrt(),
            ));
        }
    }
    // The longest dimensions that agree with each other win; a misread one
    // stands alone. Failing that, the middle of everything.
    let agreed = found[..measures]
        .iter()
        .map(|c| {
            let near = found[..measures]
                .iter()
                .filter(|f| (f.1 / c.1 - 1.0).abs() < 0.04);
            near.fold((0, 0.0, 0.0), |(n, sum, w), f| {
                (n + 1, sum + f.1 * f.2, w + f.2)
            })
        })
        .filter(|(n, _, _)| *n >= 2)
        .max_by(|a, b| a.2.total_cmp(&b.2))
        .map(|(_, sum, w)| sum / w);
    let k = match agreed {
        Some(k) => k,
        None => median(&mut found.iter().map(|f| f.1).collect::<Vec<_>>())?,
    };
    let odd = found[..measures]
        .iter()
        .filter(|(_, f, _)| (f / k - 1.0).abs() > 0.06)
        .map(|(what, f, _)| {
            format!(
                "{what} is {:.0}% off the other written sizes: check its two ends.",
                (f / k - 1.0).abs() * 100.0
            )
        })
        .collect();
    (k.is_finite() && k > 0.0).then_some((k, odd))
}

#[derive(Clone, Copy, PartialEq)]
enum Dir {
    Up,
    Across,
    Slant,
}

fn dir(a: Px, b: Px) -> Dir {
    let (dx, dy) = ((b[0] - a[0]).abs(), (b[1] - a[1]).abs());
    // Within about 10 degrees counts as straight.
    if dx <= 0.18 * dy {
        Dir::Up
    } else if dy <= 0.18 * dx {
        Dir::Across
    } else {
        Dir::Slant
    }
}

/// One straight edge: where it is on its own axis and the stretch it
/// covers on the other.
struct Edge {
    room: usize,
    i: usize,
    at: f64,
    lo: f64,
    hi: f64,
}

/// Brings edges that are the same wall onto one line each. `up` edges have
/// a common x, the others a common y. Returns the line of each edge.
fn line_up(
    mut edges: Vec<Edge>,
    up: bool,
    tol: f64,
    look: Option<&Look>,
) -> Vec<(usize, usize, f64)> {
    edges.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut groups: Vec<Vec<Edge>> = Vec::new();
    for e in edges {
        match groups.last_mut() {
            Some(g) if e.at - g[0].at <= tol => g.push(e),
            _ => groups.push(vec![e]),
        }
    }
    let mut lines: Vec<(f64, Vec<Edge>)> = groups
        .into_iter()
        .map(|g| {
            let len: f64 = g.iter().map(|e| e.hi - e.lo).sum();
            let mid = g.iter().map(|e| e.at * (e.hi - e.lo)).sum::<f64>() / len.max(1e-9);
            let at = look.map_or(mid, |look| onto_wall(&g, mid, up, tol, look));
            (at, g)
        })
        .collect();
    // Two groups that landed on the same ink are one wall.
    for i in 1..lines.len() {
        if (lines[i].0 - lines[i - 1].0).abs() < tol * 0.4 {
            lines[i].0 = lines[i - 1].0;
        }
    }
    lines
        .into_iter()
        .flat_map(|(at, g)| g.into_iter().map(move |e| (e.room, e.i, at)))
        .collect()
}

/// The line of the found wall most of the group's edges run along, or the
/// best ink near `mid`.
fn onto_wall(g: &[Edge], mid: f64, up: bool, tol: f64, look: &Look) -> f64 {
    let axis = if up { 0 } else { 1 };
    let best = look
        .walls
        .iter()
        .filter(|(a, b)| (a[axis] - b[axis]).abs() < 1.0)
        .filter_map(|(a, b)| {
            let off = (a[axis] - mid).abs();
            let (lo, hi) = (a[1 - axis].min(b[1 - axis]), a[1 - axis].max(b[1 - axis]));
            let shared: f64 = g
                .iter()
                .map(|e| (e.hi.min(hi) - e.lo.max(lo)).max(0.0))
                .sum();
            let worth = shared * (1.0 - 0.6 * off / (tol * 1.5));
            (off <= tol * 1.5 && shared > tol).then_some((worth, a[axis]))
        })
        .max_by(|x, y| x.0.total_cmp(&y.0));
    match best {
        Some((_, at)) => at,
        None => onto_ink(g, mid, up, tol, look.ink),
    }
}

/// The position near `mid` where the group's edges lie best on ink: the
/// middle of the stroke. `mid` itself if there is none worth following.
fn onto_ink(g: &[Edge], mid: f64, up: bool, tol: f64, ink: &Ink) -> f64 {
    let total: f64 = g.iter().map(|e| e.hi - e.lo).sum();
    let score = |at: f64| -> f64 {
        g.iter()
            .map(|e| {
                // Ends sit on crossing walls, which say nothing.
                let cut = ((e.hi - e.lo) * 0.1).min(tol);
                let (lo, hi) = (e.lo + cut, e.hi - cut);
                let s = if up {
                    ink([at, lo], [at, hi])
                } else {
                    ink([lo, at], [hi, at])
                };
                s * (e.hi - e.lo)
            })
            .sum::<f64>()
            / total.max(1e-9)
    };
    let steps = (tol * 1.25 / 0.5).ceil() as i32;
    let tried: Vec<(f64, f64)> = (-steps..=steps)
        .map(|k| {
            let d = k as f64 * 0.5;
            // Nearer strokes first.
            (d, score(mid + d) * (1.0 - 0.25 * d.abs() / (tol * 1.25)))
        })
        .collect();
    let best = tried.iter().fold(0.0f64, |m, t| m.max(t.1));
    if best < 0.4 {
        return mid;
    }
    // The run around the best position that is nearly as good.
    let top = tried.iter().position(|t| t.1 >= best).unwrap_or(0);
    let good = |i: usize| tried[i].1 >= best * 0.88;
    let (mut lo, mut hi) = (top, top);
    while lo > 0 && good(lo - 1) {
        lo -= 1;
    }
    while hi + 1 < tried.len() && good(hi + 1) {
        hi += 1;
    }
    mid + (tried[lo].0 + tried[hi].0) / 2.0
}

/// The rooms' outlines with straight edges on shared lines.
fn tidy(t: &Trace, tol: f64, look: Option<&Look>) -> Vec<Vec<Px>> {
    let mut outs: Vec<Vec<Px>> = t
        .rooms
        .iter()
        .map(|r| {
            let mut o: Vec<Px> = Vec::new();
            for &q in &r.outline {
                if o.last().is_none_or(|l| dist(*l, q) > tol * 0.4) {
                    o.push(q);
                }
            }
            while o.len() > 1 && dist(o[0], o[o.len() - 1]) <= tol * 0.4 {
                o.pop();
            }
            o
        })
        .collect();
    let mut ups = Vec::new();
    let mut acrosses = Vec::new();
    for (room, o) in outs.iter().enumerate() {
        for i in 0..o.len() {
            let (a, b) = (o[i], o[(i + 1) % o.len()]);
            let edge = |at, x: f64, y: f64| Edge {
                room,
                i,
                at,
                lo: x.min(y),
                hi: x.max(y),
            };
            match dir(a, b) {
                Dir::Up => ups.push(edge((a[0] + b[0]) / 2.0, a[1], b[1])),
                Dir::Across => acrosses.push(edge((a[1] + b[1]) / 2.0, a[0], b[0])),
                Dir::Slant => {}
            }
        }
    }
    // Per corner: the x and y its edges fix.
    let mut fixed: Vec<Vec<[Option<f64>; 2]>> =
        outs.iter().map(|o| vec![[None; 2]; o.len()]).collect();
    for (axis, lines) in [
        (0, line_up(ups, true, tol, look)),
        (1, line_up(acrosses, false, tol, look)),
    ] {
        for (room, i, at) in lines {
            let n = outs[room].len();
            for v in [i, (i + 1) % n] {
                fixed[room][v][axis].get_or_insert(at);
            }
        }
    }
    for (o, f) in outs.iter_mut().zip(&fixed) {
        for (q, f) in o.iter_mut().zip(f) {
            *q = [f[0].unwrap_or(q[0]), f[1].unwrap_or(q[1])];
        }
    }
    // Corners a slanting edge leaves loose go to the same corner of a
    // neighbour, or to the edge they nearly touch.
    let done: Vec<(usize, Px)> = outs
        .iter()
        .enumerate()
        .flat_map(|(r, o)| o.iter().map(move |q| (r, *q)))
        .collect();
    let edges: Vec<(usize, Px, Px)> = outs
        .iter()
        .enumerate()
        .flat_map(|(r, o)| (0..o.len()).map(move |i| (r, o[i], o[(i + 1) % o.len()])))
        .collect();
    let mut settled: Vec<Px> = Vec::new();
    for r in 0..outs.len() {
        for v in 0..outs[r].len() {
            let [fx, fy] = fixed[r][v];
            if fx.is_some() && fy.is_some() {
                continue;
            }
            let q = outs[r][v];
            let near = settled
                .iter()
                .copied()
                .chain(done.iter().filter(|d| d.0 != r).map(|d| d.1))
                .filter(|c| dist(*c, q) <= tol * 1.5)
                .min_by(|a, b| dist(*a, q).total_cmp(&dist(*b, q)));
            let to = near.or_else(|| {
                edges
                    .iter()
                    .filter(|e| e.0 != r)
                    .map(|e| project(p(q), p(e.1), p(e.2)))
                    .filter(|x| x.2 <= tol)
                    .min_by(|a, b| a.2.total_cmp(&b.2))
                    .map(|x| [x.1.x, x.1.y])
            });
            let to = to.unwrap_or(q);
            outs[r][v] = to;
            settled.push(to);
        }
    }
    for o in &mut outs {
        o.dedup_by(|a, b| dist(*a, *b) < 0.5);
        while o.len() > 1 && dist(o[0], o[o.len() - 1]) < 0.5 {
            o.pop();
        }
    }
    outs
}

/// Wall pieces between joints, from the closed rooms' edges.
struct Graph {
    nodes: Vec<Px>,
    /// Node, node, rooms along it.
    walls: Vec<(usize, usize, Vec<usize>)>,
}

impl Graph {
    fn node(&mut self, q: Px) -> usize {
        match self.nodes.iter().position(|n| dist(*n, q) < 0.75) {
            Some(i) => i,
            None => {
                self.nodes.push(q);
                self.nodes.len() - 1
            }
        }
    }

    fn new(outs: &[Vec<Px>], closed: &[bool]) -> Self {
        let mut g = Graph {
            nodes: Vec::new(),
            walls: Vec::new(),
        };
        let edges: Vec<(usize, Px, Px)> = outs
            .iter()
            .enumerate()
            .filter(|(r, _)| closed[*r])
            .flat_map(|(r, o)| (0..o.len()).map(move |i| (r, o[i], o[(i + 1) % o.len()])))
            .collect();
        for &(room, a, b) in &edges {
            let mut cuts: Vec<(f64, Px)> = vec![(0.0, a), (1.0, b)];
            for &(_, c, d) in &edges {
                for q in [c, d] {
                    let (t, on, off) = project(p(q), p(a), p(b));
                    if off < 0.75 && t > 0.0 && t < 1.0 {
                        cuts.push((t, [on.x, on.y]));
                    }
                }
                if segments_cross(p(a), p(b), p(c), p(d))
                    && let Some(x) = crate::geom::intersection(p(a), p(b), p(c), p(d))
                {
                    let (t, on, _) = project(x, p(a), p(b));
                    cuts.push((t, [on.x, on.y]));
                }
            }
            cuts.sort_by(|x, y| x.0.total_cmp(&y.0));
            let ids: Vec<usize> = cuts.iter().map(|c| g.node(c.1)).collect();
            for w in ids.windows(2) {
                let (x, y) = (w[0].min(w[1]), w[0].max(w[1]));
                if x == y {
                    continue;
                }
                match g.walls.iter_mut().find(|w| w.0 == x && w.1 == y) {
                    Some(w) => {
                        if !w.2.contains(&room) {
                            w.2.push(room);
                        }
                    }
                    None => g.walls.push((x, y, vec![room])),
                }
            }
        }
        g
    }

    /// Straight runs become one wall again where nothing else joins.
    fn merge(&mut self) {
        'again: loop {
            for n in 0..self.nodes.len() {
                let at: Vec<usize> = (0..self.walls.len())
                    .filter(|&i| self.walls[i].0 == n || self.walls[i].1 == n)
                    .collect();
                let [i, j] = at[..] else { continue };
                let far = |w: &(usize, usize, Vec<usize>)| if w.0 == n { w.1 } else { w.0 };
                let (a, b) = (far(&self.walls[i]), far(&self.walls[j]));
                let same = (self.walls[i].2.len() > 1) == (self.walls[j].2.len() > 1);
                let (_, _, off) = project(p(self.nodes[n]), p(self.nodes[a]), p(self.nodes[b]));
                if a == b || !same || off > 0.75 {
                    continue;
                }
                let mut rooms = self.walls[i].2.clone();
                rooms.extend(self.walls[j].2.clone());
                rooms.sort();
                rooms.dedup();
                // Which rooms no longer matters, only inside or outside.
                if self.walls[i].2.len() == 1 {
                    rooms.truncate(1);
                }
                self.walls[i] = (a.min(b), a.max(b), rooms);
                self.walls.remove(j);
                continue 'again;
            }
            return;
        }
    }
}

/// How far `q` is from the line through `a` and `b`, or from its ends if
/// it is well past them.
fn off_line(q: Point, a: Point, b: Point) -> f64 {
    let (t, on, off) = project(q, a, b);
    if (0.0..=1.0).contains(&t) && off > 0.0 {
        return off;
    }
    // Along the wall doesn't count: the break decides that.
    let u = b - a;
    let v = q - on;
    (u.x * v.y - u.y * v.x).abs() / u.len().max(1e-9)
}

fn breaks_in(look: &Look, walls: &[BuiltWall], least: f64) -> Vec<Vec<(f64, f64)>> {
    walls.iter().map(|w| look.breaks(w.a, w.b, least)).collect()
}

/// Whether something is drawn beside a break, as a door's leaf and swing
/// are; a passage has nothing there.
fn leaf_drawn(look: &Look, a: Px, b: Px, mm_per_px: f64) -> bool {
    let u = (p(b) - p(a)).scale(1.0 / dist(a, b).max(1e-9));
    [1.0, -1.0].iter().any(|side| {
        [200.0, 350.0, 500.0].iter().all(|mm| {
            let d = side * mm / mm_per_px;
            let by = |q: Px| [q[0] - u.y * d, q[1] + u.x * d];
            (look.ink)(by(a), by(b)) > 0.0
        })
    })
}

/// Puts something in every break nobody traced: outside a window, inside
/// (and in a garage's wide one) a door, or no wall at all where the break is too wide for one or no
/// door is drawn in it.
fn fill_breaks(
    look: &Look,
    walls: Vec<BuiltWall>,
    rooms: &[(&TracedRoom, &Vec<Px>)],
    mm_per_px: f64,
    added: &mut Vec<(TracedKind, Px, Px)>,
) -> Vec<BuiltWall> {
    let px = |mm: f64| mm / mm_per_px;
    let mut out = Vec::new();
    for mut w in walls {
        let len = dist(w.a, w.b);
        let spot = |d: f64| {
            let q = p(w.a).lerp(p(w.b), d / len);
            [q.x, q.y]
        };
        let edge = px(20.0);
        let mut cuts: Vec<(f64, f64)> = Vec::new();
        for (lo, hi) in look.breaks(w.a, w.b, px(BREAK)) {
            let taken = w
                .openings
                .iter()
                .any(|(_, c, d)| c - d / 2.0 < hi && c + d / 2.0 > lo);
            if taken {
                continue;
            }
            let (wide, narrow) = (hi - lo > px(WIDEST_DOOR), hi - lo < px(1000.0));
            let door = narrow || leaf_drawn(look, spot(lo), spot(hi), mm_per_px);
            if !w.outside && (wide || !door) {
                cuts.push((lo, hi));
                added.push((TracedKind::Open, spot(lo), spot(hi)));
                continue;
            }
            let (lo, hi) = (lo.max(edge), hi.min(len - edge));
            // A long outside wall without any ink is a line drawn thin
            // rather than one big window.
            if hi - lo < px(300.0) || hi - lo > px(6000.0) {
                continue;
            }
            let mid = spot((lo + hi) / 2.0);
            let garage = hi - lo > px(2100.0)
                && rooms.iter().any(|(r, o)| {
                    r.name.to_lowercase().contains("garage") && on_outline(o, mid, 0.75)
                });
            let (kind, traced) = if w.outside && !garage {
                (OpeningKind::Window, TracedKind::Window)
            } else {
                (OpeningKind::Door, TracedKind::Door)
            };
            added.push((traced, spot(lo), spot(hi)));
            w.openings.push((kind, (lo + hi) / 2.0, hi - lo));
        }
        if cuts.is_empty() {
            out.push(w);
            continue;
        }
        // What is left of the wall between the cuts, with its openings.
        let mut at = 0.0;
        cuts.push((len, len));
        for (lo, hi) in cuts {
            if lo - at > px(SCRAP) {
                out.push(BuiltWall {
                    a: if at > 0.0 { spot(at) } else { w.a },
                    b: if lo < len { spot(lo) } else { w.b },
                    outside: w.outside,
                    openings: w
                        .openings
                        .iter()
                        .filter(|(_, c, _)| *c > at && *c < lo)
                        .map(|(k, c, d)| (*k, c - at, *d))
                        .collect(),
                });
            }
            at = hi;
        }
    }
    out
}

/// A point well inside `o`: of a grid of points, the furthest from any edge.
pub fn inside(o: &[Px]) -> Px {
    let poly: Vec<Point> = o.iter().map(|q| p(*q)).collect();
    let (lo, hi) = bounds(o);
    let mut best = (-1.0, o[0]);
    for i in 1..24 {
        for j in 1..24 {
            let q = [
                lo[0] + (hi[0] - lo[0]) * i as f64 / 24.0,
                lo[1] + (hi[1] - lo[1]) * j as f64 / 24.0,
            ];
            if !contains(&poly, p(q)) {
                continue;
            }
            let d = (0..o.len())
                .map(|k| project(p(q), poly[k], poly[(k + 1) % o.len()]).2)
                .fold(f64::MAX, f64::min);
            if d > best.0 + 1e-6 {
                best = (d, q);
            }
        }
    }
    best.1
}

/// A better scale from the sizes written in the rooms, once their outlines
/// lie on the walls: several of them agreeing beat a few measured by eye.
/// None if they don't agree, or a long dimension is known.
fn from_rooms(t: &Trace, outs: &[Vec<Px>], k: f64) -> Option<f64> {
    if t.measures.iter().any(|m| m.mm > 10_000.0) {
        return None;
    }
    let mut each: Vec<f64> = Vec::new();
    for (r, o) in t.rooms.iter().zip(outs) {
        let Some(size) = r.size_mm else { continue };
        let (lo, hi) = bounds(o);
        for i in 0..2 {
            // Half an outside and half an inside wall, as most rooms have.
            let v = (size[i] + (EXT + INT) / 2.0) / (hi[i] - lo[i]).max(1.0);
            if (v / k - 1.0).abs() < 0.1 {
                each.push(v);
            }
        }
    }
    let mid = median(&mut each)?;
    let near: Vec<f64> = each
        .into_iter()
        .filter(|v| (v / mid - 1.0).abs() < 0.03)
        .collect();
    (near.len() >= 5).then(|| near.iter().sum::<f64>() / near.len() as f64)
}

/// Builds walls from a trace at `mm_per_px`, or at a scale close to it
/// that suits the rooms' written sizes better.
pub fn build(t: &Trace, mm_per_px: f64, look: Option<&Look>) -> Result<Built, String> {
    if !t.rooms.iter().any(|r| !r.outdoor) {
        return Err("no rooms were traced".into());
    }
    let finite = |q: &Px| q[0].is_finite() && q[1].is_finite();
    for r in &t.rooms {
        if r.name.trim().is_empty() {
            return Err("every room needs a name".into());
        }
        if r.outline.len() < 3 || !r.outline.iter().all(finite) {
            return Err(format!("{}'s outline needs at least 3 corners", r.name));
        }
    }
    let px = |mm: f64| mm / mm_per_px;
    let outs = tidy(t, px(SAME_WALL), look);
    let mm_per_px = from_rooms(t, &outs, mm_per_px).unwrap_or(mm_per_px);
    let px = |mm: f64| mm / mm_per_px;
    if let Some(i) = outs.iter().position(|o| o.len() < 3) {
        return Err(format!(
            "{}'s outline is too small to be a room at this scale ({mm_per_px:.1} mm per pixel)",
            t.rooms[i].name
        ));
    }
    let closed: Vec<bool> = t.rooms.iter().map(|r| !r.outdoor).collect();
    let mut problems = Vec::new();

    let mut g = Graph::new(&outs, &closed);
    g.merge();
    let mut walls: Vec<BuiltWall> = g
        .walls
        .iter()
        .map(|(a, b, rooms)| BuiltWall {
            a: g.nodes[*a],
            b: g.nodes[*b],
            outside: rooms.len() < 2,
            openings: Vec::new(),
        })
        .collect();

    let solid = look.filter(|l| l.drawn_solid());
    // Gaps first: they take walls away.
    let mut order: Vec<&TracedOpening> = t.openings.iter().collect();
    order.sort_by_key(|o| o.kind != TracedKind::Open);
    // The breaks in each wall, once the gaps have been cut.
    let mut breaks: Option<Vec<Vec<(f64, f64)>>> = None;
    for o in order {
        if o.kind != TracedKind::Open && breaks.is_none() {
            breaks = solid.map(|look| breaks_in(look, &walls, px(BREAK)));
        }
        if !finite(&o.a) || !finite(&o.b) {
            continue;
        }
        let what = match o.kind {
            TracedKind::Door => "door",
            TracedKind::Window => "window",
            TracedKind::Open => "gap",
        };
        let place = |why: &str| {
            Problem::spot(format!(
                "The {what} from ({:.0}, {:.0}) to ({:.0}, {:.0}) {why}",
                o.a[0], o.a[1], o.b[0], o.b[1]
            ))
        };
        let mid = [(o.a[0] + o.b[0]) / 2.0, (o.a[1] + o.b[1]) / 2.0];
        let along = |w: &BuiltWall| {
            let (u, v) = (p(w.b) - p(w.a), p(o.b) - p(o.a));
            (u.x * v.x + u.y * v.y).abs() / (u.len() * v.len()).max(1e-9)
        };
        if o.kind == TracedKind::Open {
            // A gap may run past several joints: cut every wall under it.
            let mut hit = false;
            let mut kept = Vec::new();
            for w in std::mem::take(&mut walls) {
                let len = dist(w.a, w.b);
                let (ta, _, _) = project(p(o.a), p(w.a), p(w.b));
                let (tb, _, _) = project(p(o.b), p(w.a), p(w.b));
                let (lo, hi) = (ta.min(tb).max(0.0) * len, ta.max(tb).min(1.0) * len);
                let at = p(w.a).lerp(p(w.b), (lo + hi) / 2.0 / len.max(1e-9));
                let off = project(at, p(o.a), p(o.b)).2;
                if along(&w) < 0.94 || off > px(OPENING_REACH) || hi - lo < px(SCRAP) {
                    kept.push(w);
                    continue;
                }
                hit = true;
                // Outside there are windows and sliding doors, not nothing.
                if w.outside && solid.is_some() {
                    kept.push(w);
                    continue;
                }
                // Where the image has a solid wall, it stays: an outline
                // marked open is often only partly so.
                let mut keep = vec![(0.0, lo)];
                if let Some(look) = look {
                    keep.extend(
                        (look.solid)(w.a, w.b)
                            .into_iter()
                            .map(|(x, y)| (x.max(lo), y.min(hi)))
                            .filter(|(x, y)| y - x > px(300.0)),
                    );
                }
                keep.push((hi, len));
                let mut whole: Vec<(f64, f64)> = Vec::new();
                for (x, y) in keep {
                    match whole.last_mut() {
                        Some(m) if x - m.1 <= px(SCRAP) => m.1 = m.1.max(y),
                        _ => whole.push((x, y)),
                    }
                }
                let spot = |d: f64| {
                    let q = p(w.a).lerp(p(w.b), d / len);
                    [q.x, q.y]
                };
                for (x, y) in whole {
                    if y - x > px(SCRAP) {
                        kept.push(BuiltWall {
                            a: if x > 0.0 { spot(x) } else { w.a },
                            b: if y < len { spot(y) } else { w.b },
                            ..w.clone()
                        });
                    }
                }
            }
            walls = kept;
            if !hit {
                problems.push(place("isn't along any wall."));
            }
            continue;
        }
        // Where the walls have breaks, a door or window is one of them.
        let snapped = breaks.as_ref().map(|all| {
            all.iter()
                .enumerate()
                .filter(|(i, _)| {
                    let w = &walls[*i];
                    let (a, b) = (p(w.a), p(w.b));
                    along(w) > 0.9 && off_line(p(mid), a, b) <= px(OPENING_REACH)
                })
                .flat_map(|(i, gaps)| gaps.iter().map(move |g| (i, *g)))
                .map(|(i, (lo, hi))| {
                    let w = &walls[i];
                    let c = p(w.a).lerp(p(w.b), (lo + hi) / 2.0 / dist(w.a, w.b));
                    // Nothing is lost if it already covers the spot.
                    let away = (c.dist(p(mid)) - (hi - lo) / 2.0).max(0.0);
                    (i, (lo, hi), away)
                })
                .filter(|(_, _, away)| *away <= px(700.0))
                .min_by(|a, b| a.2.total_cmp(&b.2))
        });
        let near = walls
            .iter()
            .enumerate()
            .filter(|(_, w)| along(w) > 0.9)
            .map(|(i, w)| (i, project(p(mid), p(w.a), p(w.b)).2))
            .filter(|(_, d)| *d <= px(OPENING_REACH))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let i = match (&snapped, near) {
            (Some(Some((i, _, _))), _) => *i,
            (Some(None), Some(_)) => {
                problems.push(place(
                    "is where the plan has solid wall, so it was left out.",
                ));
                continue;
            }
            (None, Some((i, _))) => i,
            (_, None) => {
                problems.push(place("isn't on any wall, so it was left out."));
                continue;
            }
        };
        let w = &mut walls[i];
        let len = dist(w.a, w.b);
        let t = |q: Px| project(p(q), p(w.a), p(w.b)).0.clamp(0.0, 1.0) * len;
        let (mut a, mut b) = (t(o.a).min(t(o.b)), t(o.a).max(t(o.b)));
        if let Some(Some((_, (lo, hi), _))) = snapped {
            // The whole break, unless that is far wider than was traced:
            // then there are several things in it.
            if hi - lo <= 2.0 * dist(o.a, o.b) || b.min(hi) - a.max(lo) < px(300.0) {
                (a, b) = (lo, hi);
            } else {
                (a, b) = (a.max(lo), b.min(hi));
            }
        }
        let edge = px(20.0);
        let (lo, hi) = (a.max(edge), b.min(len - edge));
        if hi - lo < px(300.0) {
            problems.push(place("is narrower than 300 mm, so it was left out."));
            continue;
        }
        if w.openings
            .iter()
            .any(|(_, c, d)| (c - d / 2.0) < hi && (c + d / 2.0) > lo)
        {
            problems.push(place("overlaps another one, so it was left out."));
            continue;
        }
        let kind = if o.kind == TracedKind::Window {
            OpeningKind::Window
        } else {
            OpeningKind::Door
        };
        w.openings.push((kind, (lo + hi) / 2.0, hi - lo));
    }

    let mut added = Vec::new();
    if let Some(look) = solid {
        walls = {
            let rooms: Vec<_> = t.rooms.iter().zip(&outs).collect();
            fill_breaks(look, walls, &rooms, mm_per_px, &mut added)
        };
    }

    let rooms: Vec<BuiltRoom> = t
        .rooms
        .iter()
        .zip(&outs)
        .map(|(r, o)| BuiltRoom {
            name: r.name.trim().to_owned(),
            outline: o.clone(),
            outdoor: r.outdoor,
            at: inside(o),
        })
        .collect();
    let mut b = Built {
        mm_per_px,
        walls,
        rooms,
        stairs: t.stairs.clone(),
        problems,
        added,
    };
    b.look_for_problems(t, look);
    Ok(b)
}

impl Built {
    fn look_for_problems(&mut self, t: &Trace, look: Option<&Look>) {
        let k = self.mm_per_px;
        let mut out = Vec::new();
        // Rooms over each other.
        for i in 0..self.rooms.len() {
            for j in i + 1..self.rooms.len() {
                let (a, b) = (&self.rooms[i], &self.rooms[j]);
                let m2 = overlap(&a.outline, &b.outline) * k * k / 1e6;
                if m2 > 0.3 {
                    out.push(Problem::plain(format!(
                        "{} and {} overlap by about {m2:.1} m².",
                        a.name, b.name
                    )));
                }
            }
        }
        // Sizes written in the rooms.
        for (r, b) in t.rooms.iter().zip(&self.rooms) {
            let Some([w, h]) = r.size_mm else { continue };
            let (lo, hi) = bounds(&b.outline);
            let (dw, dh) = ((hi[0] - lo[0]) * k - INT, (hi[1] - lo[1]) * k - INT);
            let off = |d: f64, s: f64| (d - s).abs() > 350.0 && (d / s - 1.0).abs() > 0.08;
            if off(dw, w) || off(dh, h) {
                out.push(Problem::spot(format!(
                    "{} is drawn {:.1} x {:.1} m but the plan says {:.1} x {:.1} m.",
                    b.name,
                    dw / 1000.0,
                    dh / 1000.0,
                    w / 1000.0,
                    h / 1000.0
                )));
            }
        }
        // Rooms you can't get into.
        let level = self.level();
        for b in self.rooms.iter().filter(|r| !r.outdoor) {
            let reach = 0.75;
            let doors = self.walls.iter().any(|w| {
                w.openings.iter().any(|(kind, at, _)| {
                    *kind == OpeningKind::Door && {
                        let q = p(w.a).lerp(p(w.b), at / dist(w.a, w.b).max(1e-9));
                        on_outline(&b.outline, [q.x, q.y], reach)
                    }
                })
            });
            if !doors && !self.is_open(b) {
                out.push(Problem::plain(format!(
                    "{} has no door or gap leading into it.",
                    b.name
                )));
            }
        }
        // Enclosed areas nobody named.
        for f in faces(&level) {
            let c = inside(&f.iter().map(|q| [q.x, q.y]).collect::<Vec<_>>());
            let named = self
                .rooms
                .iter()
                .any(|r| contains(&r.outline.iter().map(|q| p(*q)).collect::<Vec<_>>(), p(c)));
            let m2 = signed_area(&f).abs() * k * k / 1e6;
            if !named && m2 > 0.6 {
                out.push(Problem::spot(format!(
                    "There is an enclosed area of {m2:.1} m² around ({:.0}, {:.0}) that no room covers.",
                    c[0], c[1]
                )));
            }
        }
        // Outlines that run where there is no wall.
        if let Some(look) = look.filter(|l| l.drawn_solid()) {
            for w in self.walls.iter().filter(|w| w.outside) {
                let len = dist(w.a, w.b);
                let solid: f64 = (look.solid)(w.a, w.b).iter().map(|r| r.1 - r.0).sum();
                // A garage door someone traced is as good as wall.
                let traced: f64 = w
                    .openings
                    .iter()
                    .filter(|(_, at, _)| {
                        let q = p(w.a).lerp(p(w.b), at / len);
                        !self
                            .added
                            .iter()
                            .any(|(_, a, b)| p(*a).lerp(p(*b), 0.5).dist(q) < 1.0)
                    })
                    .map(|o| o.2)
                    .sum();
                if len * k > 1500.0 && solid + traced < 0.2 * len {
                    out.push(Problem::spot(format!(
                        "There is hardly any wall on the plan from ({:.0}, {:.0}) to ({:.0}, {:.0}), where your outline has an outside wall: the room probably ends somewhere else, or another room is missing there.",
                        w.a[0], w.a[1], w.b[0], w.b[1]
                    )));
                }
            }
        }
        // Walls the image doesn't show.
        if let Some(look) = look.filter(|l| !l.drawn_solid()) {
            for w in &self.walls {
                let len = dist(w.a, w.b);
                if len * k < 700.0 {
                    continue;
                }
                // Skip openings: they are drawn thin.
                let found = (look.solid)(w.a, w.b);
                let (mut seen, mut of) = (0.0, 0.0);
                let n = (len / 4.0).ceil() as usize;
                for s in 0..n {
                    let (x, y) = (s as f64 / n as f64 * len, (s + 1) as f64 / n as f64 * len);
                    let c = (x + y) / 2.0;
                    if w.openings.iter().any(|(_, at, d)| (c - at).abs() < d / 2.0) {
                        continue;
                    }
                    let q = |d: f64| {
                        let q = p(w.a).lerp(p(w.b), d / len);
                        [q.x, q.y]
                    };
                    let solid = found.iter().any(|(lo, hi)| c >= *lo && c <= *hi);
                    seen += if solid { 1.0 } else { (look.ink)(q(x), q(y)) };
                    of += 1.0;
                }
                if of > 0.0 && seen / of < 0.25 {
                    out.push(Problem::spot(format!(
                        "The image shows little or no wall from ({:.0}, {:.0}) to ({:.0}, {:.0}): move the edge onto the wall, or mark it open.",
                        w.a[0], w.a[1], w.b[0], w.b[1]
                    )));
                }
            }
        }
        self.problems.extend(out);
    }

    /// Whether some of a room's outline has no wall.
    fn is_open(&self, r: &BuiltRoom) -> bool {
        let n = r.outline.len();
        let round: f64 = (0..n)
            .map(|i| dist(r.outline[i], r.outline[(i + 1) % n]))
            .sum();
        let walled: f64 = self
            .walls
            .iter()
            .filter(|w| {
                let m = p(w.a).lerp(p(w.b), 0.5);
                on_outline(&r.outline, [m.x, m.y], 0.75)
            })
            .map(|w| dist(w.a, w.b))
            .sum();
        (round - walled) * self.mm_per_px > 500.0
    }

    /// The walls alone, as a level in pixels.
    fn level(&self) -> Level {
        let mut l = Level::new(Id(0), "");
        let mut id = 1;
        for w in &self.walls {
            let mut end = |q: Px| {
                if let Some(n) = l.nodes.iter().find(|n| n.at.dist(p(q)) < 0.75) {
                    return n.id;
                }
                id += 1;
                l.nodes.push(crate::model::Node {
                    id: Id(id),
                    at: p(q),
                });
                Id(id)
            };
            let (a, b) = (end(w.a), end(w.b));
            id += 1;
            l.walls.push(crate::model::Wall {
                id: Id(id),
                a,
                b,
                thickness: 1.0,
            });
        }
        l
    }

    /// The commands that draw this on `level` of `plan`, in place of the
    /// walls and rooms already there. Cameras, sensors and dimensions
    /// stay. `place` turns image pixels into plan points.
    pub fn commands(&self, plan: &Plan, level: Id, place: &dyn Fn(Px) -> Point) -> Vec<Command> {
        let mut out = Vec::new();
        if let Some(l) = plan.level(level) {
            let gone = l.walls.iter().map(|w| w.id);
            for id in gone.chain(l.rooms.iter().map(|r| r.id)) {
                out.push(Command::DeleteEntity { level, id });
            }
        }
        let mut next = plan.next_id;
        let mut id = || {
            next += 1;
            Id(next - 1)
        };
        let spot = |q: Px| {
            let q = place(q);
            pt(q.x.round(), q.y.round())
        };
        for w in &self.walls {
            let (a, b) = (spot(w.a), spot(w.b));
            let len = a.dist(b);
            if len < 20.0 {
                continue;
            }
            let wall = id();
            out.push(Command::AddWall {
                level,
                id: Some(wall),
                a: End::At(a),
                b: End::At(b),
                thickness: if w.outside { EXT } else { INT },
            });
            let k = len / dist(w.a, w.b);
            for (kind, at, width) in &w.openings {
                out.push(Command::AddOpening {
                    level,
                    id: Some(id()),
                    wall,
                    kind: *kind,
                    offset: (at * k).round(),
                    width: (width * k - 2.0).floor(),
                    swing: None,
                });
            }
        }
        // Rooms follow their walls where those enclose them, so later wall
        // edits carry them along; open-plan and outdoor ones keep the
        // traced outline.
        let mut trial = plan.clone();
        let drawn = trial.apply_all_checked(&out).is_ok();
        for r in &self.rooms {
            let at = spot(r.at);
            let outline: Vec<Point> = r.outline.iter().map(|q| spot(*q)).collect();
            let probe = crate::model::Room {
                id: Id(0),
                name: r.name.clone(),
                at,
                polygon: None,
                show_name: None,
            };
            let enclosed = drawn
                && !r.outdoor
                && trial
                    .level(level)
                    .and_then(|l| room_polygon(l, &probe))
                    .is_some_and(|f| (area_m2(&f) / area_m2(&outline) - 1.0).abs() < 0.05);
            out.push(Command::AddRoom {
                level,
                id: Some(id()),
                name: r.name.clone(),
                at,
                polygon: (!enclosed).then_some(outline),
            });
        }
        // Stairs the user drew stay when the image showed none.
        if !self.stairs.is_empty()
            && let Some(l) = plan.level(level)
        {
            let gone = l.stairs.iter().map(|s| s.id);
            out.extend(gone.map(|id| Command::DeleteEntity { level, id }));
        }
        for s in &self.stairs {
            out.push(Command::AddStairs {
                level,
                id: Some(id()),
                path: straighten(&s.path).into_iter().map(spot).collect(),
                width: (s.width * self.mm_per_px).round().clamp(600.0, 3000.0),
                steps: s.steps.clamp(1, 60),
                leads: s.leads,
                to: plan.next_floor(level, s.leads),
                // Which way they go is easy to misread: the user checks.
                confirmed: false,
            });
        }
        out
    }
}

/// Makes a path's nearly straight legs straight, and drops points on top
/// of each other.
fn straighten(path: &[Px]) -> Vec<Px> {
    let mut out: Vec<Px> = Vec::new();
    for q in path {
        let mut q = *q;
        if let Some(last) = out.last() {
            match dir(*last, q) {
                Dir::Up => q[0] = last[0],
                Dir::Across => q[1] = last[1],
                Dir::Slant => {}
            }
            if dist(*last, q) < 2.0 {
                continue;
            }
        }
        out.push(q);
    }
    out
}

fn on_outline(o: &[Px], q: Px, reach: f64) -> bool {
    (0..o.len()).any(|i| project(p(q), p(o[i]), p(o[(i + 1) % o.len()])).2 < reach)
}

/// The area two outlines share, by sampling, in square pixels.
fn overlap(a: &[Px], b: &[Px]) -> f64 {
    let ((al, ah), (bl, bh)) = (bounds(a), bounds(b));
    let lo = [al[0].max(bl[0]), al[1].max(bl[1])];
    let hi = [ah[0].min(bh[0]), ah[1].min(bh[1])];
    if lo[0] >= hi[0] || lo[1] >= hi[1] {
        return 0.0;
    }
    let poly = |o: &[Px]| o.iter().map(|q| p(*q)).collect::<Vec<_>>();
    let (a, b) = (poly(a), poly(b));
    const N: usize = 40;
    let cell = [(hi[0] - lo[0]) / N as f64, (hi[1] - lo[1]) / N as f64];
    let hits = (0..N * N)
        .filter(|i| {
            let q = pt(
                lo[0] + ((i % N) as f64 + 0.5) * cell[0],
                lo[1] + ((i / N) as f64 + 0.5) * cell[1],
            );
            contains(&a, q) && contains(&b, q)
        })
        .count();
    hits as f64 * cell[0] * cell[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(name: &str, o: &[Px]) -> TracedRoom {
        TracedRoom {
            name: name.into(),
            outline: o.to_vec(),
            outdoor: false,
            size_mm: None,
        }
    }

    fn opening(kind: TracedKind, a: Px, b: Px) -> TracedOpening {
        TracedOpening { kind, a, b }
    }

    /// Two rooms side by side and a hall below, traced as a person would:
    /// a few pixels out everywhere. 20 mm per pixel.
    fn sloppy() -> Trace {
        Trace {
            stairs: Vec::new(),
            rooms: vec![
                room(
                    "Study",
                    &[[101.0, 99.0], [299.0, 102.0], [303.0, 251.0], [98.0, 248.0]],
                ),
                room(
                    "Lounge",
                    &[
                        [296.0, 97.0],
                        [502.0, 100.0],
                        [499.0, 252.0],
                        [298.0, 249.0],
                    ],
                ),
                room(
                    "Hall",
                    &[
                        [99.0, 253.0],
                        [503.0, 247.0],
                        [500.0, 331.0],
                        [102.0, 329.0],
                    ],
                ),
            ],
            openings: vec![
                opening(TracedKind::Door, [150.0, 254.0], [191.0, 254.0]),
                opening(TracedKind::Door, [350.0, 246.0], [391.0, 246.0]),
                opening(TracedKind::Door, [280.0, 333.0], [326.0, 333.0]),
                opening(TracedKind::Window, [350.0, 95.0], [440.0, 95.0]),
            ],
            measures: vec![
                Measure {
                    what: "overall width".into(),
                    a: [100.0, 60.0],
                    b: [500.0, 60.0],
                    mm: 8000.0,
                },
                Measure {
                    what: "overall depth".into(),
                    a: [60.0, 100.0],
                    b: [60.0, 330.0],
                    mm: 4600.0,
                },
            ],
        }
    }

    fn drawn(b: &Built) -> Plan {
        let mut plan = Plan::default();
        let level = plan.levels[0].id;
        let k = b.mm_per_px;
        let cmds = b.commands(&plan, level, &|q| pt(q[0] * k, (400.0 - q[1]) * k));
        plan.apply_all(&cmds).unwrap();
        plan
    }

    #[test]
    fn sloppy_outlines_make_closed_rooms() {
        let t = sloppy();
        let (k, odd) = scale(&t).unwrap();
        assert!((k - 20.0).abs() < 1e-9 && odd.is_empty());
        let b = build(&t, k, None).unwrap();
        assert_eq!(b.problems, Vec::new());
        let plan = drawn(&b);
        assert!(crate::validate::validate(&plan).is_empty());
        let l = &plan.levels[0];
        assert_eq!(l.rooms.len(), 3);
        assert_eq!(l.openings.len(), 4);
        for r in &l.rooms {
            assert!(r.polygon.is_none(), "{} follows its walls", r.name);
            assert!(room_polygon(l, r).is_some());
        }
        // 3 rooms: 2 + 2 outside walls each side of the joints, 3 inside.
        let inner = l.walls.iter().filter(|w| w.thickness == INT).count();
        assert_eq!(inner, 3, "study|lounge, study|hall, lounge|hall");
    }

    #[test]
    fn open_plan_rooms_keep_their_outline() {
        let mut t = sloppy();
        // No wall between study and lounge.
        t.openings
            .push(opening(TracedKind::Open, [300.0, 100.0], [300.0, 250.0]));
        let b = build(&t, 20.0, None).unwrap();
        let plan = drawn(&b);
        let l = &plan.levels[0];
        let study = l.rooms.iter().find(|r| r.name == "Study").unwrap();
        assert!(study.polygon.is_some());
        assert!((area_m2(study.polygon.as_ref().unwrap()) - 12.0).abs() < 0.5);
        assert!(
            l.rooms
                .iter()
                .any(|r| r.name == "Hall" && r.polygon.is_none())
        );
        assert!(crate::validate::validate(&plan).is_empty());
    }

    #[test]
    fn found_walls_win() {
        let mut t = sloppy();
        // Marked open all the way, but the image has a wall for the top
        // two thirds, a little to the right of the trace.
        t.openings
            .push(opening(TracedKind::Open, [300.0, 100.0], [300.0, 250.0]));
        let walls = [([305.0, 100.0], [305.0, 200.0])];
        let look = Look {
            ink: &|_, _| 0.0,
            walls: &walls,
            solid: &|a, _| {
                if a[0] == 305.0 {
                    vec![(0.0, 100.0)]
                } else {
                    Vec::new()
                }
            },
        };
        let b = build(&t, 20.0, Some(&look)).unwrap();
        let w = b.walls.iter().find(|w| w.a[0] == 305.0 && w.b[0] == 305.0);
        let w = w.expect("the wall is kept, on the line found");
        assert!((dist(w.a, w.b) - 100.0).abs() < 2.0, "{w:?}");
    }

    #[test]
    fn lines_move_onto_the_ink() {
        let t = sloppy();
        // The real walls: x = 100, 306, 500; y = 100, 250, 330, 6 px thick.
        let ink = |a: Px, b: Px| {
            let on = |v: f64, at: &[f64]| at.iter().any(|w| (v - w).abs() <= 3.0);
            let hit = if (a[0] - b[0]).abs() < 1e-9 {
                on(a[0], &[100.0, 306.0, 500.0])
            } else {
                on(a[1], &[100.0, 250.0, 330.0])
            };
            if hit { 1.0 } else { 0.0 }
        };
        let b = build(
            &t,
            20.0,
            Some(&Look {
                ink: &ink,
                walls: &[],
                solid: &|_, _| Vec::new(),
            }),
        )
        .unwrap();
        assert_eq!(b.problems, Vec::new());
        let mut xs: Vec<f64> = b.rooms[0].outline.iter().map(|q| q[0]).collect();
        xs.sort_by(f64::total_cmp);
        assert!(
            (xs[0] - 100.0).abs() < 1.1 && (xs[3] - 306.0).abs() < 1.1,
            "{xs:?}"
        );
    }

    #[test]
    fn says_what_is_wrong() {
        let mut t = sloppy();
        t.openings.remove(0); // the study's only door
        t.rooms[1].size_mm = Some([5900.0, 2900.0]);
        t.rooms[2].outline = vec![
            [100.0, 220.0],
            [500.0, 220.0],
            [500.0, 330.0],
            [100.0, 330.0],
        ];
        t.openings
            .push(opening(TracedKind::Door, [700.0, 0.0], [740.0, 0.0]));
        let b = build(&t, 20.0, None).unwrap();
        let all: Vec<&str> = b.problems.iter().map(|p| p.message.as_str()).collect();
        let all = all.join("\n");
        for want in [
            "Study has no door",
            "Lounge is drawn 3.9",
            "Study and Hall overlap",
            "(700, 0) to (740, 0) isn't on any wall",
        ] {
            assert!(all.contains(want), "{want}: {all}");
        }
        // A written size that can't be right is named.
        t.measures.push(Measure {
            what: "garage".into(),
            a: [0.0, 0.0],
            b: [100.0, 0.0],
            mm: 6000.0,
        });
        assert!(scale(&t).unwrap().1[0].contains("garage"));
    }

    #[test]
    fn redrawing_replaces_walls_but_keeps_cameras() {
        let b = build(&sloppy(), 20.0, None).unwrap();
        let mut plan = crate::fixture::demo_house();
        let level = plan.levels[0].id;
        let cams = plan.levels[0].cameras.clone();
        let cmds = b.commands(&plan, level, &|q| pt(q[0] * 20.0, -q[1] * 20.0));
        plan.apply_all(&cmds).unwrap();
        assert_eq!(plan.levels[0].rooms.len(), 3);
        assert_eq!(plan.levels[0].cameras, cams);
    }

    #[test]
    fn traced_stairs_go_to_the_next_floor_unconfirmed() {
        let mut plan = Plan::default();
        let ground = plan.levels[0].id;
        plan.apply(&Command::AddLevel {
            id: Some(Id(9)),
            name: "First".into(),
        })
        .unwrap();
        let mut t = sloppy();
        t.stairs.push(TracedStairs {
            path: vec![[250.0, 200.0], [150.0, 203.0], [150.0, 150.0]],
            width: 45.0,
            steps: 7,
            leads: Leads::Up,
        });
        let b = build(&t, 20.0, None).unwrap();
        let place = |q: Px| pt(q[0] * 20.0, -q[1] * 20.0);
        for _ in 0..2 {
            // Drawn again, the new ones replace the old.
            let commands = b.commands(&plan, ground, &place);
            plan.apply(&Command::Batch { commands }).unwrap();
            let [s] = &plan.levels[0].stairs[..] else {
                panic!("{:?}", plan.levels[0].stairs)
            };
            assert_eq!(
                s.path,
                vec![
                    pt(5000.0, -4000.0),
                    pt(3000.0, -4000.0),
                    pt(3000.0, -3000.0)
                ]
            );
            assert_eq!((s.width, s.steps, s.to), (900.0, 7, Some(Id(9))));
            assert!(!s.confirmed);
        }
        // A drawing without any leaves them alone.
        t.stairs.clear();
        let b = build(&t, 20.0, None).unwrap();
        let commands = b.commands(&plan, ground, &place);
        plan.apply(&Command::Batch { commands }).unwrap();
        assert_eq!(plan.levels[0].stairs.len(), 1);
    }
}
