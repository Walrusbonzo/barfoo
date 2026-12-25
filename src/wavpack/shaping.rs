//! Dynamic noise shaping from WavPack 5.9.0, pack_dns.c.
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
//!
//! A lossy file's noise is moved to where the music is louder, above or below a sixth of the
//! sample rate, so that it is masked better.
use super::hybrid::Shape;

const FILTER: usize = 15;
const WINDOW: usize = 101;
/// How far from the end of the samples the values are not final.
const SETTLE: usize = WINDOW / 2 + FILTER / 2 + 1;
/// The fewest samples a block is cut to.
const SHORTEST: usize = 16;

/// The weight of the noise filter for each frame, from the beginning of the next block on.
#[derive(Default)]
pub(super) struct Profile(Vec<i16>, Work);
/// Memory for `values`, kept as new memory for every block costs time.
#[derive(Default)]
struct Work {
    whole: Vec<i32>,
    levels: Vec<[f32; 2]>,
    values: Vec<i16>,
}

impl Profile {
    fn least(bits: u32) -> i16 {
        if bits < 768 { (-768 - (768 - bits as i32) * 16 / 25).max(-896) as i16 } else { -768 }
    }
    /// Looks at a block's frames, those that were looked at before again where they weren't final.
    pub fn measure(&mut self, data: &[[i32; 2]], n: usize, rate: u32, bits: u32) {
        if data.len() <= self.0.len() {
            return;
        }
        let kept = self.0.len().saturating_sub(SETTLE);
        let skip = kept.saturating_sub(SETTLE);
        self.1.values(&data[skip..], n, rate, Self::least(bits));
        self.0.truncate(kept);
        self.0.extend_from_slice(&self.1.values[kept - skip..]);
    }
    /// The first frames' weights.
    pub fn weights(&self, frames: usize) -> &[i16] {
        &self.0[..frames]
    }
    /// For a correction file, which only holds a straight line for a block: sets `shape` to the one
    /// that fits best, and gives the frames it is for. These may be fewer than `frames` with
    /// `shorten`, where the line would be too far off; `average` is how long blocks have been.
    pub fn line(&self, frames: usize, bits: u32, average: u32, shorten: bool, shape: &mut Shape) -> usize {
        let allowed = (1_200_000 / average as i32).max(128) as i16;
        let mut frames = frames;
        let mut line = fit(&self.0[..frames]);
        if shorten && frames > SHORTEST && !within(&self.0[..frames], line, allowed as i32) {
            let (mut low, mut high) = (0, frames);
            loop {
                let trial = ((low + high) / 2).max(SHORTEST);
                let found = fit(&self.0[..trial]);
                if trial == SHORTEST || within(&self.0[..trial], found, allowed as i32 - 1) {
                    (low, line) = (trial, found);
                } else {
                    high = trial;
                }
                if low > 10000 || high as i64 - (low as i64) < 2 {
                    break;
                }
            }
            frames = low;
        }
        let Line { from, to, .. } = line;
        let [from, to] = [from, to].map(|y| y.clamp(Self::least(bits) as f64, 1024.0));
        let at = (from * 65536.0 + 0.5).floor() as i32;
        let delta = if frames > 1 { ((to - from) / (frames - 1) as f64 * 65536.0 + 0.5).floor() as i32 } else { 0 };
        (shape.at, shape.delta) = ([at - delta; 2], [delta; 2]);
        frames
    }
    /// The block is done.
    pub fn done(&mut self, frames: usize) {
        self.0.drain(..frames.min(self.0.len()));
    }
}

compiled! {
    /// The samples below a sixth of the rate, less the one before each, and those above it.
    fn split(s: &[i32], out: &mut [[f32; 2]]) as split_any
}
#[inline(always)]
fn split_any(s: &[i32], out: &mut [[f32; 2]]) {
    let n = out.len();
    let at = |i: usize| &s[i..][..n];
    let (a, b, c, d, e, f, g) = (at(0), at(2), at(3), at(5), at(6), at(7), at(8));
    let (h, k, l, m) = (at(9), at(11), at(12), at(14));
    for i in 0..n {
        let pair = |x: i32, y: i32, by: f64| x.wrapping_add(y) as f64 * by;
        let sum = pair(a[i], m[i], 0.00150031) + pair(b[i], l[i], -0.01703392) + pair(c[i], k[i], -0.03449186) + pair(d[i], h[i], 0.11776258)
            + pair(e[i], g[i], 0.26543272) + f[i] as f64 * 0.33366033;
        out[i] = [sum as f32, f[i] as f32 - sum as f32];
    }
    for i in (1..n).rev() {
        out[i][0] -= out[i - 1][0];
    }
    if n > 1 {
        out[0][0] = out[1][0];
    }
}

/// The squares around each frame added up, over as much of the window as there is.
struct Around {
    sum: [f64; 2],
    /// The next frame.
    at: usize,
}
impl Around {
    fn new(x: &[[f32; 2]]) -> Self {
        let mut a = Self { sum: [0.0; 2], at: 0 };
        x[..(WINDOW / 2).min(x.len())].iter().for_each(|v| a.come(*v));
        a
    }
    fn square(v: [f32; 2]) -> [f64; 2] {
        [(v[0] * v[0]) as f64, (v[1] * v[1]) as f64]
    }
    #[inline(always)]
    fn come(&mut self, v: [f32; 2]) {
        let v = Self::square(v);
        self.sum = [self.sum[0] + v[0], self.sum[1] + v[1]];
    }
    #[inline(always)]
    fn go(&mut self, v: [f32; 2]) {
        let v = Self::square(v);
        let left = [self.sum[0] - v[0], self.sum[1] - v[1]];
        // Rounding may leave a little less than nothing.
        self.sum = [if left[0] < 0.0 { 0.0 } else { left[0] }, if left[1] < 0.0 { 0.0 } else { left[1] }];
    }
    /// The sums for the next frames.
    #[inline(always)]
    fn next(&mut self, x: &[[f32; 2]], out: &mut [[f64; 2]]) {
        let half = WINDOW / 2;
        let (from, n) = (self.at, out.len());
        self.at += n;
        if from > half && self.at + half <= x.len() {
            for ((to, gone), come) in out.iter_mut().zip(&x[from - half - 1..]).zip(&x[from + half..]) {
                self.go(*gone);
                self.come(*come);
                *to = self.sum;
            }
            return;
        }
        for (i, to) in (from..).zip(out) {
            if i > half {
                self.go(x[i - half - 1]);
            }
            if i + half < x.len() {
                self.come(x[i + half]);
            }
            *to = self.sum;
        }
    }
}

/// What turns the levels below and above into weights.
#[derive(Clone, Copy)]
struct Scale {
    offset: f32,
    /// The least weight, and the ratios from which on it is the least or the most.
    least: f32,
    smallest: f32,
    largest: f32,
}
const PER_DB: f32 = 100.0;
/// How far off `Scale::near` can be, and more.
const ERROR: f32 = 1e-3;
impl Scale {
    fn new(rate: u32, least: i16) -> Self {
        let offset = match rate {
            44100.. => 0.0,
            22051.. => (rate as i32 - 44100) as f32 / 2534.0,
            _ => -8.7f32,
        };
        let ratio = |x: f32| 10f64.powf((x / PER_DB - offset) as f64 / 20.0) as f32;
        Self { offset, least: least as f32, smallest: ratio(least as f32), largest: ratio(1024.0) }
    }
    /// The weight, exactly as WavPack has it, from the squares of `count` frames.
    fn weight(self, sums: [f64; 2], count: usize) -> i16 {
        let [low, high] = sums.map(|sum| (sum / count as f64).sqrt() as f32);
        let softest = if high < low { high } else { low };
        // Less of it where it is all but silent.
        if softest <= 1.0 {
            return 0;
        }
        let mut x = if softest > 2.0 { 1.0 } else { (softest as f64 - 1.0) as f32 };
        let ratio = high / low;
        if ratio >= self.largest {
            x *= 1024.0;
        } else if ratio <= self.smallest {
            x *= self.least;
        } else {
            x *= (((ratio as f64).log10() * 20.0 + self.offset as f64) * PER_DB as f64) as f32;
        }
        (x as f64 + 0.5).floor() as i32 as i16
    }
    /// The same but for the rounding, for what isn't all but silent. With a sum of 0 it is any
    /// number that a weight can be.
    #[inline(always)]
    fn near(self, sums: [f64; 2]) -> f32 {
        // The logarithm of the ratio of two numbers from 1 to 2, by its series, and of a power of two.
        let [low, high] = sums.map(|sum| (sum as f32).to_bits());
        let part = |bits: u32| f32::from_bits(bits & 0x7f_ffff | 0x3f80_0000);
        let power = ((high >> 23) as i32 - (low >> 23) as i32) as f32;
        let (low, high) = (part(low), part(high));
        let s = (high - low) / (high + low);
        let q = s * s;
        let ln = 2.0 * s * (1.0 + q * (1.0 / 3.0 + q * (1.0 / 5.0 + q * (1.0 / 7.0 + q * (1.0 / 9.0 + q * (1.0 / 11.0))))));
        // A square's is twice as much.
        const LN: f32 = 10.0 * PER_DB * std::f32::consts::LOG10_E;
        const TWO: f32 = 10.0 * PER_DB * std::f32::consts::LOG10_2;
        let x = power * TWO + ln * LN + self.offset * PER_DB;
        let x = if x < 1024.0 { x } else { 1024.0 };
        if x > self.least { x } else { self.least }
    }
}

/// How many frames `weigh` does at a time.
const PART: usize = 256;
compiled! {
    /// The weights for the levels of a whole block.
    fn weigh(levels: &[[f32; 2]], out: &mut [i16], scale: Scale) as weigh_any
}
#[inline(always)]
fn weigh_any(levels: &[[f32; 2]], out: &mut [i16], scale: Scale) {
    let mut around = Around::new(levels);
    for (k, out) in out.chunks_mut(PART).enumerate() {
        let mut sums = [[0f64; 2]; PART];
        let sums = &mut sums[..out.len()];
        around.next(levels, sums);
        let mut near = [0i32; PART];
        for (sums, near) in sums.iter().zip(&mut near) {
            let softest = if sums[0] < sums[1] { sums[0] } else { sums[1] } as f32;
            // Weights are above -1024.
            let x = scale.near(*sums) + (1024.0 + 0.5);
            // SAFETY: it is a number from 0 to 2049.
            let floor: i32 = unsafe { x.to_int_unchecked() };
            let rest = x - floor as f32;
            // Above 2, for any number of frames in the window.
            let sure = (softest > 4.1 * WINDOW as f32) & (rest > ERROR) & (rest < 1.0 - ERROR);
            *near = if sure { floor } else { -1 };
        }
        for (i, ((out, near), sums)) in (k * PART..).zip(out.iter_mut().zip(&near).zip(sums.iter())) {
            *out = if *near >= 0 {
                (*near - 1024) as i16
            } else {
                // Where it could be rounded the other way, or is quiet, it is done exactly.
                scale.weight(*sums, (i + WINDOW / 2 + 1).min(levels.len()) - i.saturating_sub(WINDOW / 2))
            };
        }
    }
}

impl Work {
    /// A weight for each frame: 1024 for all of the noise up, down to `least` for down.
    fn values(&mut self, data: &[[i32; 2]], n: usize, rate: u32, least: i16) {
        let Self { whole, levels, values } = self;
        values.clear();
        values.resize(data.len(), 0);
        if data.len() < FILTER {
            return;
        }
        let count = data.len() - FILTER + 1;
        whole.clear();
        whole.extend(data.iter().map(|v| if n == 2 { v[0].wrapping_add(v[1]) } else { v[0] }));
        levels.resize(count, [0.0; 2]);
        split(whole, levels);
        let (first, last) = (FILTER / 2, FILTER / 2 + count - 1);
        weigh(levels, &mut values[first..=last], Scale::new(rate, least));
        let ends = (values[first], values[last]);
        values[..first].fill(ends.0);
        values[last + 1..].fill(ends.1);
    }
}

/// A straight line, by its first and last value, and by its middle and how steep it is.
#[derive(Clone, Copy)]
struct Line {
    from: f64,
    to: f64,
    middle: f64,
    at_middle: f64,
    slope: f64,
}
/// The straight line nearest to the values.
fn fit(values: &[i16]) -> Line {
    let n = values.len();
    let half = n / 2;
    // They fit in 32 bits: no block has 2^21 frames.
    let sum = |v: &[i16]| v.iter().map(|&v| v as i32).sum::<i32>() as f64;
    let (mut left, mut right) = (sum(&values[..half]), sum(&values[n - half..]));
    if n % 2 == 1 {
        left += values[half] as f64 * 0.5;
        right += values[half] as f64 * 0.5;
    }
    let middle = (n as f64 - 1.0) / 2.0;
    let at_middle = (right + left) / n as f64;
    let slope = (right - left) / (n as f64 * n as f64) * 4.0;
    Line { from: at_middle - slope * middle, to: at_middle + slope * middle, middle, at_middle, slope }
}
compiled! {
    /// Whether no value is further than `most` from the line, rounded.
    fn within(values: &[i16], line: Line, most: i32) -> bool as within_any
}
#[inline(always)]
fn within_any(values: &[i16], line: Line, most: i32) -> bool {
    // `floor (error + 0.5)` is above `most` from here on.
    let limit = most as f64 + 1.0;
    const PART: usize = 64;
    for (k, part) in values.chunks(PART).enumerate() {
        let mut off = 0;
        for (i, &v) in part.iter().enumerate() {
            let x = (k * PART) as i32 + i as i32;
            let error = (v as f64 - (line.at_middle + (x as f64 - line.middle) * line.slope)).abs();
            off |= (error + 0.5 >= limit) as i32;
        }
        if off != 0 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quick way gives the weights that the exact one does, from silence to the loudest, and
    /// for tones on either side of where the noise turns.
    #[test]
    fn weights_as_the_exact_ones() {
        let mut x = 5u32;
        let mut next = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x >> 8
        };
        for round in 0..200 {
            let frames = [1, 14, 15, 16, 60, 115, 116, 117, 400, 3000][round % 10];
            let (size, step) = (1 + next() % 23, 1 + next() % 40);
            let mut at = 0i32;
            let data: Vec<[i32; 2]> = (0..frames)
                .map(|i| {
                    let noise = (next() >> (24 - size)) as i32 - (1 << size >> 1);
                    at = if i / 300 % 2 == 0 { at - at / step as i32 + noise } else { noise };
                    if i / 500 % 3 == 2 { [0, (i % 90 == 0) as i32 * 9] } else { [at, noise / 2] }
                })
                .collect();
            let n = 1 + round % 2;
            let (rate, least) = ([22050, 32000, 44100][round % 3], [-896, -768][round % 2]);
            let mut work = Work::default();
            work.values(&data, n, rate, least);
            let scale = Scale::new(rate, least);
            if frames < FILTER {
                assert!(work.values == vec![0; frames]);
                continue;
            }
            let count = work.levels.len();
            for (i, &value) in work.values[FILTER / 2..][..count].iter().enumerate() {
                let (from, to) = (i.saturating_sub(WINDOW / 2), (i + WINDOW / 2 + 1).min(count));
                // Added up as WavPack does, from the start.
                let mut around = Around::new(&work.levels);
                if i % 97 == 0 || i + 60 > count {
                    let mut sums = vec![[0.0; 2]; i + 1];
                    for s in &mut sums {
                        around.next(&work.levels, std::slice::from_mut(s));
                    }
                    assert_eq!(value, scale.weight(sums[i], to - from), "round {round}, frame {i} of {count}");
                }
            }
        }
    }

    #[test]
    fn lines_are_judged_as_by_their_largest_error() {
        let values: Vec<i16> = (0..1000i32).map(|i| (i * i % 777 - 300) as i16).collect();
        for n in [16, 17, 63, 64, 65, 500, 1000] {
            let line = fit(&values[..n]);
            let error = values[..n].iter().enumerate().map(|(i, &v)| (v as f64 - (line.at_middle + (i as f64 - line.middle) * line.slope)).abs()).fold(0.0, f64::max);
            let error = (error + 0.5).floor() as i32;
            assert!(within(&values[..n], line, error) && !within(&values[..n], line, error - 1), "{n}");
        }
    }
}
