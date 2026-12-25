//! How much of an object goes to which speaker: the Cartesian panner of ITU-R BS.2127-1, 7.3.10
//! and 7.3.11. The room is a cube, with the speakers in planes, rows and places in a row. An object
//! is shared out between the two planes, rows and places next to it, by the sines and cosines that
//! keep the power the same.

use super::fast::versions;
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

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "arm"))))]
/// Powers of two for exponents up to 0, all at once. What is too small to matter is 0.
#[inline(always)]
fn powers(v: &mut [f32; 8]) {
    for v in v {
        let x = v.max(-60.0);
        // The whole part and what is left, from 0 to 1.
        let whole = x as i32 - 1;
        let part = x - whole as f32;
        let y = 1.0 + part * (LN_2 + part * (0.240_230_12 + part * (0.055_481_38 + part * (0.009_683_567 + part * (0.001_239_133 + part * 0.000_218_808_55)))));
        *v = if x > -60.0 { y * f32::from_bits(((whole + 127) as u32) << 23) } else { 0.0 };
    }
}

/// Numbers that aren't negative to the power `by`, all at once. Those too small to matter give 0.
#[inline(always)]
fn raised(v: &mut Gains, by: f32) {
    for v in v {
        // Its exponent, and the rest from the root of 1/2 to that of 2.
        const HALF: i32 = 0x3f35_04f3;
        let bits = v.to_bits() as i32 - HALF;
        let exponent = bits >> 23;
        let rest = f32::from_bits(((bits & 0x7f_ffff) + HALF) as u32);
        let s = (rest - 1.0) / (rest + 1.0);
        let t = s * s;
        let log = exponent as f32 + s * (2.885_39 + t * (0.961_796_7 + t * (0.577_078 + t * (0.412_198_6 + t * 0.320_598_9))));
        let x = log * by;
        // The nearest whole number, as `x` is far from the limits.
        let whole = (x + 128.5) as i32 - 128;
        let part = (x - whole as f32) * LN_2;
        let y = 1.0 + part * (1.0 + part * (0.5 + part * (0.166_666_67 + part * (0.041_666_67 + part * (0.008_333_334 + part * 0.001_388_889)))));
        let y = y * f32::from_bits(((whole.clamp(-126, 127) + 127) as u32) << 23);
        *v = if *v > 1e-30 { y } else { 0.0 };
    }
}

/// For each table: the sum over a stretch of the grid that begins at the eight points `first`, and its
/// two ends.
fn sums_of(tables: &[Table], grid: &[[f32; 8]], first: usize, at: f32, reach: f32, power: f32, to: &mut [[f32; 3]; SPEAKERS]) {
    #[cfg(target_arch = "x86_64")]
    if super::fast::usable() {
        // SAFETY: the processor has what it takes.
        return unsafe { x86::sums(tables, grid, first, at, reach, power, to) };
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    // SAFETY: vectors are always there.
    return unsafe { arm::sums(tables, grid, first, at, reach, power, to) };
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
    plain_sums(tables, grid, first, at, reach, power, to)
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "arm"))))]
fn plain_sums(tables: &[Table], grid: &[[f32; 8]], first: usize, at: f32, reach: f32, power: f32, to: &mut [[f32; 3]; SPEAKERS]) {
    let mut weights = Eights([[0.0; 8]; GRID / 8]);
    for (to, grid) in weights.0.iter_mut().zip(grid) {
        for (w, v) in to.iter_mut().zip(grid) {
            let far = (v - at) * reach;
            let far = far * far * far * far;
            *w = if far < 6.5 { far } else { 6.5 } * -LOG2_10;
        }
    }
    for (table, to) in tables.iter().zip(to) {
        let mut sum = [0.0; 8];
        let mut ends = [0.0; 2];
        for (n, (weights, logs)) in weights.0.iter().zip(&table.logs.0[first..first + grid.len()]).enumerate() {
            let mut each = [0.0; 8];
            for ((to, w), g) in each.iter_mut().zip(weights).zip(logs) {
                *to = power * (w + g);
            }
            powers(&mut each);
            sum.iter_mut().zip(&each).for_each(|(s, v)| *s += v);
            if first + n == 0 {
                ends[0] = each[0];
            }
            if first + n == GRID / 8 - 1 {
                ends[1] = each[7];
            }
        }
        *to = [sum.iter().sum(), ends[0], ends[1]];
    }
}

/// Numbers for the grid's points, for vectors.
#[repr(align(32))]
struct Eights([[f32; 8]; GRID / 8]);

/// The points across and along the room, and those from its floor to its ceiling: there are no speakers
/// below the listener.
static GRIDS: [Eights; 2] = {
    let (mut all, mut i) = ([Eights([[0.0; 8]; GRID / 8]), Eights([[0.0; 8]; GRID / 8])], 0);
    while i < GRID {
        let part = i as f32 / (GRID - 1) as f32;
        all[0].0[i / 8][i % 8] = part * 2.0 - 1.0;
        all[1].0[i / 8][i % 8] = part;
        i += 1;
    }
    all
};

versions! {
    raise = raised(v: &mut Gains, by: f32)
}

/// An axis with the logarithms of its gains over the grid.
struct Table {
    axis: Axis,
    logs: Eights,
}

pub struct Panner {
    /// The kinds of shares there are along each direction.
    tables: [Vec<Table>; 3],
    /// Each speaker in use with its kinds.
    speakers: Vec<(usize, [f32; 3], [usize; 3])>,
    /// 1 for a row, 2 for a plane, 3 for more.
    dimensions: usize,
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
                    let mut logs = Eights([[0.0; 8]; GRID / 8]);
                    for (to, at) in logs.0.as_flattened_mut().iter_mut().zip(GRIDS[(d == 2) as usize].0.as_flattened()) {
                        *to = axis.gain(*at).max(1e-9).log2();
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
            // Further away a point counts for less than a millionth. Whole vectors, for speed.
            let far = 1.6 / reach;
            let place = |v: f32| (if d == 2 { v } else { (v + 1.0) / 2.0 }) * (GRID - 1) as f32;
            let (first, end) = (place(at[d] - far).clamp(0.0, 39.0) as usize / 8, place(at[d] + far).clamp(0.0, 39.0) as usize / 8 + 1);
            sums_of(&self.tables[d], &GRIDS[(d == 2) as usize].0[first..end], first, at[d], reach, power, &mut sums[d]);
        }
        // The floor is no wall: the speakers around the listener stand there.
        sums[2].iter_mut().for_each(|s| s[1] = 0.0);
        let (mut inside, mut walls) = ([0.0; SPEAKERS], [0.0; SPEAKERS]);
        for (n, _, kinds) in &self.speakers {
            let (x, y, z) = (sums[0][kinds[0]], sums[1][kinds[1]], sums[2][kinds[2]]);
            inside[*n] = x[0] * y[0] * z[0];
            walls[*n] = (x[1] + x[2]) * y[0] * z[0] + x[0] * (y[1] + y[2]) * z[0] + x[0] * y[0] * (z[1] + z[2]);
        }
        // At a wall only the points on walls count, so that the other side stays silent. The standard
        // first brings both to the same level. Then walls far off are heard, now one, now another.
        let room = at[..self.dimensions].iter().map(|v| 1.0 - v.abs()).fold(1.0, f32::min);
        let within = (room / 0.4).clamp(0.0, 1.0).powf(power);
        let mut spread = [0.0; SPEAKERS];
        for (to, (wall, inside)) in spread.iter_mut().zip(walls.iter().zip(&inside)) {
            *to = wall + within * inside;
        }
        raise(&mut spread, 1.0 / power);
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

#[cfg(test)]
#[test]
fn sums_as_the_plain_ones() {
    let places = [[-1.0, 1.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0], [-1.0, -1.0, 0.0], [1.0, -1.0, 0.0], [-1.0, 0.3, 1.0], [1.0, 0.3, 1.0]];
    let panner = Panner::new(&places.into_iter().enumerate().collect::<Vec<_>>());
    for round in 0..3000 {
        let of = |by: usize| (round * by % 997) as f32 / 996.0;
        let (at, reach, power) = (of(17) * 2.0 - 1.0, 0.4 + 4.0 * of(31), 1.0 + of(101));
        let first = round % (GRID / 8);
        let grid = &GRIDS[round % 2].0[first..first + 1 + round / 7 % (GRID / 8 - first)];
        for tables in &panner.tables {
            let (mut a, mut b) = ([[0.0; 3]; SPEAKERS], [[0.0; 3]; SPEAKERS]);
            sums_of(tables, grid, first, at, reach, power, &mut a);
            plain_sums(tables, grid, first, at, reach, power, &mut b);
            for (a, b) in a.as_flattened().iter().zip(b.as_flattened()) {
                assert!((a - b).abs() <= 3e-5 * b + 1e-12, "round {round}: {a} {b}");
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    /// `powers`.
    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn powers(x: __m256) -> __m256 {
        let c = _mm256_set1_ps;
        let whole = _mm256_floor_ps(x);
        let part = _mm256_sub_ps(x, whole);
        let y = _mm256_fmadd_ps(part, c(0.000_218_808_55), c(0.001_239_133));
        let y = _mm256_fmadd_ps(y, part, c(0.009_683_567));
        let y = _mm256_fmadd_ps(y, part, c(0.055_481_38));
        let y = _mm256_fmadd_ps(y, part, c(0.240_230_12));
        let y = _mm256_fmadd_ps(y, part, c(LN_2));
        let y = _mm256_fmadd_ps(y, part, c(1.0));
        let scale = _mm256_slli_epi32::<23>(_mm256_add_epi32(_mm256_cvtps_epi32(whole), _mm256_set1_epi32(127)));
        _mm256_and_ps(_mm256_mul_ps(y, _mm256_castsi256_ps(scale)), _mm256_cmp_ps::<_CMP_GT_OQ>(x, c(-60.0)))
    }

    /// `sums_of`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn sums(tables: &[Table], grid: &[[f32; 8]], first: usize, at: f32, reach: f32, power: f32, to: &mut [[f32; 3]; SPEAKERS]) {
        let c = _mm256_set1_ps;
        let mut weights = [_mm256_setzero_ps(); GRID / 8];
        for (w, points) in weights.iter_mut().zip(grid) {
            let far = _mm256_mul_ps(_mm256_sub_ps(_mm256_loadu_ps(points.as_ptr()), c(at)), c(reach));
            let far = _mm256_mul_ps(far, far);
            *w = _mm256_mul_ps(_mm256_min_ps(_mm256_mul_ps(far, far), c(6.5)), c(-LOG2_10));
        }
        let power = c(power);
        for (table, to) in tables.iter().zip(to) {
            let mut sum = _mm256_setzero_ps();
            *to = [0.0; 3];
            for (n, (w, logs)) in weights.iter().zip(&table.logs.0[first..first + grid.len()]).enumerate() {
                let each = powers(_mm256_mul_ps(power, _mm256_add_ps(*w, _mm256_loadu_ps(logs.as_ptr()))));
                sum = _mm256_add_ps(sum, each);
                if first + n == 0 {
                    to[1] = _mm256_cvtss_f32(each);
                }
                if first + n == GRID / 8 - 1 {
                    to[2] = _mm256_cvtss_f32(_mm256_permutevar8x32_ps(each, _mm256_set1_epi32(7)));
                }
            }
            let sum = _mm_add_ps(_mm256_castps256_ps128(sum), _mm256_extractf128_ps::<1>(sum));
            let sum = _mm_add_ps(sum, _mm_movehl_ps(sum, sum));
            to[0] = _mm_cvtss_f32(_mm_add_ss(sum, _mm_movehdup_ps(sum)));
        }
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
mod arm {
    use super::*;
    use crate::flac::neon::*;

    /// `powers`.
    #[inline]
    unsafe fn powers<const N: usize>(x: [float32x4_t; N]) -> [float32x4_t; N] {
        let c = |v: f32| vdupq_n_f32(v);
        let mut whole = x;
        let mut part = x;
        let mut y = [c(0.001_239_133); N];
        for i in 0..N {
            whole[i] = vrndmq_f32(x[i]);
            part[i] = vsubq_f32(x[i], whole[i]);
            y[i] = vfmaq_f32(y[i], part[i], c(0.000_218_808_55));
        }
        for by in [0.009_683_567, 0.055_481_38, 0.240_230_12, LN_2, 1.0] {
            for i in 0..N {
                y[i] = vfmaq_f32(c(by), y[i], part[i]);
            }
        }
        for i in 0..N {
            // The number has its power of two in the upper bits.
            let scaled = vaddq_s32(vreinterpretq_s32_f32(y[i]), vshlq_n_s32::<23>(vcvtq_s32_f32(whole[i])));
            y[i] = vreinterpretq_f32_u32(vandq_u32(vreinterpretq_u32_s32(scaled), vcgtq_f32(x[i], c(-60.0))));
        }
        y
    }

    /// `sums_of`.
    pub unsafe fn sums(tables: &[Table], grid: &[[f32; 8]], first: usize, at: f32, reach: f32, power: f32, to: &mut [[f32; 3]; SPEAKERS]) {
        let mut weights = [[vdupq_n_f32(0.0); 2]; GRID / 8];
        for (w, points) in weights.iter_mut().zip(grid) {
            for (w, points) in w.iter_mut().zip(points.as_chunks::<4>().0) {
                let far = vmulq_n_f32(vsubq_f32(vld1q_f32(points.as_ptr()), vdupq_n_f32(at)), reach);
                let far = vmulq_f32(far, far);
                *w = vmulq_n_f32(vminq_f32(vmulq_f32(far, far), vdupq_n_f32(6.5)), -LOG2_10);
            }
        }
        let weights = weights[..grid.len()].as_flattened();
        for (table, to) in tables.iter().zip(to) {
            let logs = table.logs.0[first..first + grid.len()].as_flattened().as_chunks::<4>().0;
            let each = |i: usize| vmulq_n_f32(vaddq_f32(weights[i], vld1q_f32(logs[i].as_ptr())), power);
            let mut sum = vdupq_n_f32(0.0);
            *to = [0.0; 3];
            let mut ends = |i: usize, v: float32x4_t| {
                if 2 * first + i == 0 {
                    to[1] = vgetq_lane_f32::<0>(v);
                }
                if 2 * first + i == GRID / 4 - 1 {
                    to[2] = vgetq_lane_f32::<3>(v);
                }
            };
            let mut i = 0;
            while i < weights.len() {
                if i + 4 <= weights.len() {
                    let v = powers([each(i), each(i + 1), each(i + 2), each(i + 3)]);
                    ends(i, v[0]);
                    ends(i + 3, v[3]);
                    sum = vaddq_f32(sum, vaddq_f32(vaddq_f32(v[0], v[1]), vaddq_f32(v[2], v[3])));
                    i += 4;
                } else {
                    let v = powers([each(i), each(i + 1)]);
                    ends(i, v[0]);
                    ends(i + 1, v[1]);
                    sum = vaddq_f32(sum, vaddq_f32(v[0], v[1]));
                    i += 2;
                }
            }
            to[0] = vaddvq_f32(sum);
        }
    }
}
