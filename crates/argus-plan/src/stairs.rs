//! How stairs are drawn: flights with their steps, and a landing at every
//! corner of the path.

use crate::geom::{Point, contains, pt};
use crate::model::{Leads, Stairs};

/// What to draw for some stairs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StairShape {
    /// Flights and landings, bottom to top.
    pub parts: Vec<[Point; 4]>,
    /// The edges of the steps.
    pub treads: Vec<(Point, Point)>,
}

/// A shorter leg between two landings is part of them: it has no steps.
const SHORTEST_FLIGHT: f64 = 200.0;

fn unit(a: Point, b: Point) -> Point {
    (b - a).scale(1.0 / a.dist(b).max(1e-9))
}

/// A box from `a` to `b`, `half` to each side.
fn strip(a: Point, b: Point, half: f64) -> [Point; 4] {
    let u = unit(a, b);
    let n = pt(-u.y, u.x).scale(half);
    [a + n, b + n, b - n, a - n]
}

/// Shares `steps` out over flights by length, at least one each while
/// there are enough.
fn share(steps: u32, lengths: &[f64]) -> Vec<u32> {
    let mut out: Vec<u32> = lengths.iter().map(|_| 0).collect();
    for _ in 0..steps {
        // The flight whose steps are deepest now gets the next one.
        let next = (0..out.len()).max_by(|&a, &b| {
            let depth = |i: usize| match out[i] {
                0 => f64::INFINITY,
                n => lengths[i] / n as f64,
            };
            depth(a).total_cmp(&depth(b)).then(b.cmp(&a))
        });
        if let Some(i) = next {
            out[i] += 1;
        }
    }
    out
}

impl Stairs {
    pub fn shape(&self) -> StairShape {
        let half = self.width / 2.0;
        let mut out = StairShape::default();
        let last = self.path.len().saturating_sub(1);
        // The straight part of each leg, without the landings at its ends.
        let legs: Vec<Option<(Point, Point)>> = (0..last)
            .map(|i| {
                let (a, b) = (self.path[i], self.path[i + 1]);
                let from = if i > 0 { half } else { 0.0 };
                let to = a.dist(b) - if i + 1 < last { half } else { 0.0 };
                let u = unit(a, b);
                (to - from > 1.0).then(|| (a + u.scale(from), a + u.scale(to)))
            })
            .collect();
        let stepped = |a: Point, b: Point| a.dist(b) >= SHORTEST_FLIGHT || last == 1;
        let lengths: Vec<f64> = legs
            .iter()
            .flatten()
            .filter(|(a, b)| stepped(*a, *b))
            .map(|(a, b)| a.dist(*b))
            .collect();
        let mut steps = share(self.steps, &lengths).into_iter();
        for (i, leg) in legs.iter().enumerate() {
            if let Some((a, b)) = leg {
                out.parts.push(strip(*a, *b, half));
            }
            if let Some((a, b)) = leg.as_ref().filter(|(a, b)| stepped(*a, *b)) {
                let n = steps.next().unwrap_or(0);
                let u = unit(*a, *b);
                let side = pt(-u.y, u.x).scale(half);
                for k in 0..=n {
                    let q = a.lerp(*b, k as f64 / n.max(1) as f64);
                    out.treads.push((q + side, q - side));
                }
            }
            if i + 1 < last {
                let c = self.path[i + 1];
                let u = unit(self.path[i], c).scale(half);
                out.parts.push(strip(c - u, c + u, half));
            }
        }
        out
    }

    /// The path walking away from this floor.
    pub fn away(&self) -> Vec<Point> {
        let mut p = self.path.clone();
        if self.leads == Leads::Down {
            p.reverse();
        }
        p
    }

    pub fn holds(&self, p: Point) -> bool {
        self.shape().parts.iter().any(|q| contains(q, p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Id;

    fn stairs(path: &[(f64, f64)], steps: u32) -> Stairs {
        Stairs {
            id: Id(1),
            path: path.iter().map(|(x, y)| pt(*x, *y)).collect(),
            width: 1000.0,
            steps,
            leads: Leads::Up,
            to: None,
            confirmed: false,
        }
    }

    #[test]
    fn straight_stairs_have_one_flight() {
        let s = stairs(&[(0.0, 0.0), (3000.0, 0.0)], 12).shape();
        assert_eq!(s.parts.len(), 1);
        assert_eq!(s.treads.len(), 13);
        assert_eq!(s.treads[1], (pt(250.0, 500.0), pt(250.0, -500.0)));
    }

    #[test]
    fn turns_get_landings_and_steps_are_shared_by_length() {
        // Up to the left, round, and back above: 2000 and 1000 of steps.
        let u = stairs(
            &[(2500.0, 0.0), (0.0, 0.0), (0.0, 1000.0), (1500.0, 1000.0)],
            9,
        );
        let s = u.shape();
        // Flight, two landings side by side, flight.
        assert_eq!(s.parts.len(), 4);
        assert_eq!(s.treads.len(), 7 + 4);
        assert!(u.holds(pt(0.0, 500.0)) && !u.holds(pt(2000.0, 1000.0)));
        // Flights a little apart: still one landing, without steps.
        let mut apart = u.clone();
        apart.path[2].y += 100.0;
        apart.path[3].y += 100.0;
        assert_eq!(apart.shape().treads.len(), 7 + 4);
        assert!(apart.holds(pt(0.0, 550.0)));
        // Down, you start at the top.
        let down = Stairs {
            leads: Leads::Down,
            ..u.clone()
        };
        assert_eq!(down.away()[0], pt(1500.0, 1000.0));
        assert_eq!(u.away()[0], pt(2500.0, 0.0));
    }

    #[test]
    fn every_flight_gets_a_step_first() {
        assert_eq!(share(3, &[5000.0, 200.0]), vec![2, 1]);
        assert_eq!(share(1, &[200.0, 5000.0]), vec![1, 0]);
        assert_eq!(share(4, &[]), Vec::<u32>::new());
    }
}
