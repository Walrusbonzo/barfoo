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
pub(super) struct Profile(Vec<i16>);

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
        let values = values(&data[skip..], n, rate, Self::least(bits));
        self.0.truncate(kept);
        self.0.extend_from_slice(&values[kept - skip..]);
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
        let (mut line, error) = fit(&self.0[..frames]);
        if shorten && error > allowed && frames > SHORTEST {
            let (mut low, mut high) = (0, frames);
            loop {
                let trial = ((low + high) / 2).max(SHORTEST);
                let (found, error) = fit(&self.0[..trial]);
                if trial == SHORTEST || error < allowed {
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
        let [from, to] = line.map(|y| y.clamp(Self::least(bits) as f64, 1024.0));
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

/// The root of the mean square around each value, over as much of the window as there is.
fn average(x: &mut [f32]) {
    let half = WINDOW / 2;
    let (mut sum, mut from, mut to) = (0f64, 0, 0);
    let out: Vec<f32> = (0..x.len())
        .map(|i| {
            while from < i.saturating_sub(half) {
                sum = (sum - (x[from] * x[from]) as f64).max(0.0);
                from += 1;
            }
            while to < (i + half + 1).min(x.len()) {
                sum += (x[to] * x[to]) as f64;
                to += 1;
            }
            (sum / (to - from) as f64).sqrt() as f32
        })
        .collect();
    x.copy_from_slice(&out);
}

/// A weight for each frame: 1024 for all of the noise up, down to `least` for down.
fn values(data: &[[i32; 2]], n: usize, rate: u32, least: i16) -> Vec<i16> {
    let mut values = vec![0i16; data.len()];
    if data.len() < FILTER {
        return values;
    }
    let count = data.len() - FILTER + 1;
    let whole: Vec<i32> = data.iter().map(|v| if n == 2 { v[0].wrapping_add(v[1]) } else { v[0] }).collect();
    let mut low = Vec::with_capacity(count);
    let mut high = Vec::with_capacity(count);
    for s in whole.windows(FILTER) {
        let pair = |i: usize| s[i].wrapping_add(s[FILTER - 1 - i]) as f64;
        let sum = (pair(0) * 0.00150031 + pair(2) * -0.01703392 + pair(3) * -0.03449186 + pair(5) * 0.11776258 + pair(6) * 0.26543272
            + s[7] as f64 * 0.33366033) as f32;
        high.push(s[7] as f32 - sum);
        low.push(sum);
    }
    for i in (1..count).rev() {
        low[i] -= low[i - 1];
    }
    if count > 1 {
        low[0] = low[1];
    }
    average(&mut low);
    average(&mut high);
    let offset = match rate {
        44100.. => 0.0,
        22051.. => (rate as i32 - 44100) as f32 / 2534.0,
        _ => -8.7f32,
    };
    let scale = 100f32;
    let ratio = |x: f32| 10f64.powf((x / scale - offset) as f64 / 20.0) as f32;
    let (largest, smallest) = (ratio(1024.0), ratio(least as f32));
    for ((&low, &high), value) in low.iter().zip(&high).zip(&mut values[FILTER / 2..]) {
        let softest = if high < low { high } else { low };
        // Less of it where it is all but silent.
        if softest > 1.0 {
            let mut x = if softest > 2.0 { 1.0 } else { (softest as f64 - 1.0) as f32 };
            let ratio = high / low;
            if ratio >= largest {
                x *= 1024.0;
            } else if ratio <= smallest {
                x *= least as f32;
            } else {
                x *= (((ratio as f64).log10() * 20.0 + offset as f64) * scale as f64) as f32;
            }
            *value = (x as f64 + 0.5).floor() as i32 as i16;
        }
    }
    let (first, last) = (values[FILTER / 2], values[FILTER / 2 + count - 1]);
    values[..FILTER / 2].fill(first);
    values[FILTER / 2 + count..].fill(last);
    values
}

/// The straight line nearest to the values: its first and last, and how far off it is at most.
fn fit(values: &[i16]) -> ([f64; 2], i16) {
    let n = values.len();
    let half = n / 2;
    let sum = |v: &[i16]| v.iter().map(|&v| v as i64).sum::<i64>() as f64;
    let (mut left, mut right) = (sum(&values[..half]), sum(&values[n - half..]));
    if n % 2 == 1 {
        left += values[half] as f64 * 0.5;
        right += values[half] as f64 * 0.5;
    }
    let middle = (n as f64 - 1.0) / 2.0;
    let y = (right + left) / n as f64;
    let slope = (right - left) / (n as f64 * n as f64) * 4.0;
    let error = values.iter().enumerate().fold(0f64, |most, (i, &v)| most.max((v as f64 - (y + (i as f64 - middle) * slope)).abs()));
    ([y - slope * middle, y + slope * middle], (error + 0.5).floor() as i16)
}
