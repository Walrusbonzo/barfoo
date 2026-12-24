//! How much of an object goes to which speaker: the Cartesian panner of ITU-R BS.2127-1, 7.3.10
//! and 7.3.11. The room is a cube, with the speakers in planes, rows and places in a row. An object
//! is shared out between the two planes, rows and places next to it, by the sines and cosines that
//! keep the power the same.

use super::{Gains, SPEAKERS};
use std::f32::consts::{FRAC_PI_2, LN_2, LOG2_10};

/// The places at which a large object is taken to sound, for each direction.
const GRID: usize = 40;

/// A speaker's share along one direction: it stands at `own`, its neighbours at `near`.
#[derive(Clone, Copy, PartialEq)]
struct Axis {
    own: f32,
    near: [Option<f32>; 2],
}

impl Axis {
    fn new(own: f32, all: impl Iterator<Item = f32> + Clone) -> Self {
        Axis { own, near: [all.clone().filter(|v| *v < own).reduce(f32::max), all.filter(|v| *v > own).reduce(f32::min)] }
    }

    fn gain(&self, at: f32) -> f32 {
        let near = self.near[(at > self.own) as usize];
        match near {
            _ if at == self.own => 1.0,
            None => 1.0,
            Some(n) => quarter((at - self.own) / (n - self.own)),
        }
    }
}

/// The cosine of a part of a quarter turn, 0 from a whole one on.
fn quarter(part: f32) -> f32 {
    if part >= 1.0 {
        return 0.0;
    }
    let x = part * part;
    1.0 + x * (-1.233_700_5 + x * (0.253_669_35 + x * (-0.020_862_743 + x * (0.000_917_771_66 - x * 0.000_023_838_678))))
}

/// Powers of two for exponents up to 0, all at once. What is too small to matter is 0.
fn powers(v: &mut [f32]) {
    for v in v {
        let x = v.max(-60.0);
        // The whole part and what is left, from 0 to 1.
        let whole = x as i32 - 1;
        let part = x - whole as f32;
        let y = 1.0 + part * (LN_2 + part * (0.240_230_12 + part * (0.055_481_38 + part * (0.009_683_567 + part * (0.001_239_133 + part * 0.000_218_808_55)))));
        *v = if x > -60.0 { y * f32::from_bits(((whole + 127) as u32) << 23) } else { 0.0 };
    }
}

/// An axis with the logarithms of its gains over the grid.
struct Table {
    axis: Axis,
    logs: [f32; GRID],
}

pub struct Panner {
    /// The kinds of shares there are along each direction.
    tables: [Vec<Table>; 3],
    /// Each speaker in use with its kinds.
    speakers: Vec<(usize, [f32; 3], [usize; 3])>,
    /// 1 for a row, 2 for a plane, 3 for more.
    dimensions: usize,
}

/// Where the grid's point `i` is. There are no speakers below the listener.
fn grid(direction: usize, i: usize) -> f32 {
    let part = i as f32 / (GRID - 1) as f32;
    if direction == 2 { part } else { part * 2.0 - 1.0 }
}

impl Panner {
    pub fn new(places: &[(usize, [f32; 3])]) -> Self {
        let mut panner = Panner { tables: Default::default(), speakers: vec![], dimensions: 1 };
        for &(n, p) in places {
            let axes = [
                Axis::new(p[0], places.iter().filter(|(_, o)| o[2] == p[2] && o[1] == p[1]).map(|(_, o)| o[0])),
                Axis::new(p[1], places.iter().filter(|(_, o)| o[2] == p[2]).map(|(_, o)| o[1])),
                Axis::new(p[2], places.iter().map(|(_, o)| o[2])),
            ];
            let mut kinds = [0; 3];
            for (d, axis) in axes.into_iter().enumerate() {
                let tables = &mut panner.tables[d];
                kinds[d] = tables.iter().position(|t| t.axis == axis).unwrap_or_else(|| {
                    let mut logs = [0.0; GRID];
                    for (i, v) in logs.iter_mut().enumerate() {
                        *v = axis.gain(grid(d, i)).max(1e-9).log2();
                    }
                    tables.push(Table { axis, logs });
                    tables.len() - 1
                });
                if d > 0 && axis.near != [None; 2] {
                    panner.dimensions = panner.dimensions.max(d + 1);
                }
            }
            panner.speakers.push((n, p, kinds));
        }
        panner
    }

    /// The gains for a place without size.
    pub fn point(&self, at: [f32; 3]) -> Gains {
        // There are fewer kinds of shares than speakers.
        let mut shares = [[0.0; SPEAKERS]; 3];
        for ((to, tables), at) in shares.iter_mut().zip(&self.tables).zip(at) {
            to.iter_mut().zip(tables).for_each(|(to, t)| *to = t.axis.gain(at));
        }
        let mut gains = [0.0; SPEAKERS];
        for (n, _, [x, y, z]) in &self.speakers {
            gains[*n] = shares[0][*x] * shares[1][*y] * shares[2][*z];
        }
        gains
    }

    /// All to the nearest speaker. A difference in height counts most.
    pub fn nearest(&self, at: [f32; 3]) -> Gains {
        let distance = |p: &[f32; 3]| (0..3).map(|d| [1.0 / 16.0, 4.0, 32.0][d] * (p[d] - at[d]).powi(2)).sum::<f32>();
        let mut gains = [0.0; SPEAKERS];
        if let Some((n, ..)) = self.speakers.iter().min_by(|a, b| distance(&a.1).total_cmp(&distance(&b.1))) {
            gains[*n] = 1.0;
        }
        gains
    }

    /// The gains for an object of some size: those of many points in it, and more smoothly the larger
    /// it is.
    pub fn extended(&self, at: [f32; 3], size: [f32; 3]) -> Gains {
        let size = size.map(scaled);
        let mut order = size;
        order[self.dimensions..].fill(0.0);
        order.sort_by(|a, b| b.total_cmp(a));
        let whole = match self.dimensions {
            1 => order[0],
            2 => 0.75 * order[0] + 0.25 * order[1],
            _ => (6.0 * order[0] + 2.0 * order[1] + order[2]) / 9.0,
        };
        if whole <= 0.0 {
            return self.point(at);
        }
        let power = if whole <= 0.5 { 6.0 } else { 6.0 - 4.0 * (whole - 0.5) / 2.3 };
        // For each kind of share: the sum over all points, and the points on either wall.
        let mut sums = [[[1.0f32, 0.0, 0.0]; SPEAKERS]; 3];
        for d in 0..self.dimensions {
            let least = 2.0 / (GRID - 1) as f32;
            let reach = 1.5 / size[d].max(least) / if d == 2 { 1.0 } else { 2.0 };
            // Further away a point counts for less than a millionth.
            let far = 1.6 / reach;
            let place = |v: f32| (if d == 2 { v } else { (v + 1.0) / 2.0 }) * (GRID - 1) as f32;
            let (first, end) = (place(at[d] - far).max(0.0) as usize, (place(at[d] + far).max(0.0) as usize + 1).min(GRID));
            let mut weights = [0.0; GRID];
            for (i, w) in weights.iter_mut().enumerate().take(end).skip(first) {
                let far = (grid(d, i) - at[d]) * reach;
                *w = -(far * far * far * far).min(6.5) * LOG2_10;
            }
            for (table, sums) in self.tables[d].iter().zip(&mut sums[d]) {
                let mut each = [0.0; GRID];
                for ((to, w), g) in each[first..end].iter_mut().zip(&weights[first..end]).zip(&table.logs[first..end]) {
                    *to = power * (w + g);
                }
                powers(&mut each[first..end]);
                // The floor is no wall: the speakers around the listener stand there.
                *sums = [each[first..end].iter().sum(), if d == 2 { 0.0 } else { each[0] }, each[GRID - 1]];
            }
        }
        let (mut inside, mut walls) = ([0.0; SPEAKERS], [0.0; SPEAKERS]);
        for (n, _, kinds) in &self.speakers {
            let [x, y, z] = [0, 1, 2].map(|d| sums[d][kinds[d]]);
            inside[*n] = x[0] * y[0] * z[0];
            walls[*n] = (x[1] + x[2]) * y[0] * z[0] + x[0] * (y[1] + y[2]) * z[0] + x[0] * y[0] * (z[1] + z[2]);
        }
        // At a wall only the points on walls count, so that the other side stays silent. The standard
        // first brings both to the same level. Then walls far off are heard, now one, now another.
        let room = at[..self.dimensions].iter().map(|v| 1.0 - v.abs()).fold(1.0, f32::min);
        let within = (room / 0.4).clamp(0.0, 1.0).powf(power);
        let mut spread = [0.0; SPEAKERS];
        for (to, (wall, inside)) in spread.iter_mut().zip(walls.iter().zip(&inside)) {
            *to = (wall + within * inside).powf(1.0 / power);
        }
        let spread = level(spread);
        if whole >= 0.2 {
            return spread;
        }
        let (b, a) = (whole / 0.2 * FRAC_PI_2).sin_cos();
        let mut gains = self.point(at);
        gains.iter_mut().zip(&spread).for_each(|(g, s)| *g = a * *g + b * s);
        level(gains)
    }
}

/// Bring gains to a power of 1.
fn level(gains: Gains) -> Gains {
    let power = gains.iter().map(|g| g * g).sum::<f32>().sqrt();
    if power > 1e-5 { gains.map(|g| g / power) } else { gains }
}

/// The size that is calculated with for one from 0 to 1.
fn scaled(size: f32) -> f32 {
    const POINTS: [(f32, f32); 5] = [(0.0, 0.0), (0.2, 0.3), (0.5, 1.0), (0.75, 1.8), (1.0, 2.8)];
    let size = size.clamp(0.0, 1.0);
    let i = POINTS[1..4].iter().filter(|p| size > p.0).count();
    let ((a, b), (c, d)) = (POINTS[i], POINTS[i + 1]);
    b + (size - a) / (c - a) * (d - b)
}
