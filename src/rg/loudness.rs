//! The K-weighting filters of ITU-R BS.1770 and the energy of what comes out of them, channel by channel, and the
//! peak. The filters take the samples as whole numbers: `SCALE` makes the energy that of samples up to 1.

/// Of samples of 32 bits, to square.
const SCALE: f64 = 1.0 / (1u64 << 62) as f64;

/// A filter's memory below this counts as silence. It would otherwise fade into numbers too small for the processor
/// to be quick with, and is far below what a sum of squares can hold.
const SILENT: f64 = 1e-200;

/// Channels in a vector.
const LANES: usize = 4;
type Lanes = [f64; LANES];

/// The two stages for a sample rate, re-derived for any: a shelf, and a high pass whose upper terms are 1, -2 and 1.
#[derive(Clone, Copy)]
struct Weighting {
    shelf: [f64; 3],
    shelf_back: [f64; 2],
    high_back: [f64; 2],
}

impl Weighting {
    fn new(rate: f64) -> Self {
        let pi = std::f64::consts::PI;
        let (f0, g, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
        let k = (pi * f0 / rate).tan();
        let vh = 10f64.powf(g / 20.0);
        let vb = vh.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        let shelf = [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0];
        let shelf_back = [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0];
        let (f0, q) = (38.13547087602444, 0.5003270373238773);
        let k = (pi * f0 / rate).tan();
        let a0 = 1.0 + k / q + k * k;
        Weighting { shelf, shelf_back, high_back: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0] }
    }
}

/// The filters of up to four channels, and their energy so far.
#[derive(Clone, Copy, Default)]
struct Group {
    /// The last two samples, what the shelf made of them, and the high pass of that, each the last one first.
    x: [Lanes; 2],
    s: [Lanes; 2],
    y: [Lanes; 2],
    sum: Lanes,
}

pub struct Loudness {
    weighting: Weighting,
    /// Of each channel; one of 0 isn't listened to.
    weights: Vec<f64>,
    groups: Vec<Group>,
    peak: u32,
    #[cfg(target_arch = "x86_64")]
    wide: bool,
}

impl Loudness {
    pub fn new(rate: u32, weights: Vec<f64>) -> Self {
        let groups = vec![Group::default(); weights.len().div_ceil(LANES)];
        Loudness {
            weighting: Weighting::new(rate as f64),
            weights,
            groups,
            peak: 0,
            #[cfg(target_arch = "x86_64")]
            wide: is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma"),
        }
    }

    /// Whole frames.
    pub fn add(&mut self, data: &[i32]) {
        let ch = self.weights.len();
        #[cfg(target_arch = "x86_64")]
        if self.wide {
            // SAFETY: `new` looked for what they need.
            unsafe {
                self.peak = self.peak.max(x86::peak(data));
                for (i, group) in self.groups.iter_mut().enumerate() {
                    x86::filter(&self.weighting, group, data, ch, i * LANES);
                }
            }
            return self.settle();
        }
        self.peak = data.iter().fold(self.peak, |p, v| p.max(v.unsigned_abs()));
        for c in (0..ch).filter(|c| self.weights[*c] != 0.0) {
            filter(&self.weighting, &mut self.groups[c / LANES], data, ch, c);
        }
        self.settle();
    }

    fn settle(&mut self) {
        for v in self.groups.iter_mut().flat_map(|g| [&mut g.x, &mut g.s, &mut g.y]).flatten().flatten() {
            if v.abs() < SILENT {
                *v = 0.0;
            }
        }
    }

    /// The channels' energy together, by their weights, since the last time.
    pub fn take(&mut self) -> f64 {
        let sums = self.groups.iter_mut().flat_map(|g| std::mem::take(&mut g.sum));
        sums.zip(&self.weights).map(|(sum, w)| sum * w).sum::<f64>() * SCALE
    }

    /// The largest sample, 1.0 = full scale.
    pub fn peak(&self) -> f64 {
        self.peak as f64 / 2147483648.0
    }
}

/// Channel `c` of `ch`.
fn filter(w: &Weighting, group: &mut Group, data: &[i32], ch: usize, c: usize) {
    let lane = c % LANES;
    let (b, a, h) = (w.shelf, w.shelf_back, w.high_back);
    let ([mut x1, mut x2], [mut s1, mut s2], [mut y1, mut y2]) = (group.x.map(|v| v[lane]), group.s.map(|v| v[lane]), group.y.map(|v| v[lane]));
    let mut sum = group.sum[lane];
    for &v in data.iter().skip(c).step_by(ch) {
        let x = v as f64;
        let s = b[0] * x + b[1] * x1 + b[2] * x2 - a[1] * s2 - a[0] * s1;
        let y = s - 2.0 * s1 + s2 - h[1] * y2 - h[0] * y1;
        sum += y * y;
        (x2, x1, s2, s1, y2, y1) = (x1, x, s1, s, y1, y);
    }
    for (to, from) in group.x.iter_mut().zip([x1, x2]).chain(group.s.iter_mut().zip([s1, s2])).chain(group.y.iter_mut().zip([y1, y2])) {
        to[lane] = from;
    }
    group.sum[lane] = sum;
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{Group, Weighting, LANES};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    pub fn peak(data: &[i32]) -> u32 {
        let mut chunks = data.chunks_exact(16);
        let (mut a, mut b) = (_mm256_setzero_si256(), _mm256_setzero_si256());
        for c in &mut chunks {
            // SAFETY: sixteen samples.
            let (l, h) = unsafe { (_mm256_loadu_si256(c.as_ptr().cast()), _mm256_loadu_si256(c.as_ptr().add(8).cast())) };
            a = _mm256_max_epu32(a, _mm256_abs_epi32(l));
            b = _mm256_max_epu32(b, _mm256_abs_epi32(h));
        }
        let mut most = [0u32; 8];
        // SAFETY: as long as a vector.
        unsafe { _mm256_storeu_si256(most.as_mut_ptr().cast(), _mm256_max_epu32(a, b)) };
        chunks.remainder().iter().map(|v| v.unsigned_abs()).chain(most).max().unwrap_or(0)
    }

    /// The channels from `first` on, up to four. Where there are fewer the other lanes filter whatever follows, of which
    /// nothing is used. The chain that bounds it is one `vfnmadd` a frame, for all channels.
    #[target_feature(enable = "avx2,fma")]
    pub fn filter(w: &Weighting, group: &mut Group, data: &[i32], ch: usize, first: usize) {
        let frames = data.len() / ch;
        let all = |v: f64| _mm256_set1_pd(v);
        let (b, a, h, two) = (w.shelf.map(all), w.shelf_back.map(all), w.high_back.map(all), all(2.0));
        // SAFETY: arrays of four.
        let get = |v: &[f64; LANES]| unsafe { _mm256_loadu_pd(v.as_ptr()) };
        let (mut x1, mut x2) = (get(&group.x[0]), get(&group.x[1]));
        let (mut s1, mut s2) = (get(&group.s[0]), get(&group.s[1]));
        let (mut y1, mut y2) = (get(&group.y[0]), get(&group.y[1]));
        let mut sum = get(&group.sum);
        macro_rules! frame {
            ($four:expr) => {
                let x = _mm256_cvtepi32_pd($four);
                let s = _mm256_fmadd_pd(b[2], x2, _mm256_fmadd_pd(b[1], x1, _mm256_mul_pd(b[0], x)));
                let s = _mm256_fnmadd_pd(a[0], s1, _mm256_fnmadd_pd(a[1], s2, s));
                let y = _mm256_add_pd(_mm256_fnmadd_pd(two, s1, s), _mm256_fnmadd_pd(h[1], y2, s2));
                let y = _mm256_fnmadd_pd(h[0], y1, y);
                sum = _mm256_fmadd_pd(y, y, sum);
                (x2, x1, s2, s1, y2, y1) = (x1, x, s1, s, y1, y);
            };
        }
        // Four samples can be loaded for so many frames.
        let whole = data.len().checked_sub(first + LANES).map_or(0, |last| last / ch + 1).min(frames);
        for f in 0..whole {
            // SAFETY: see `whole`.
            let four = unsafe { _mm_loadu_si128(data.as_ptr().add(f * ch + first).cast()) };
            frame!(four);
        }
        for f in whole..frames {
            let mut four = [0i32; LANES];
            four.iter_mut().zip(&data[f * ch + first..]).for_each(|(to, v)| *to = *v);
            // SAFETY: four samples.
            let four = unsafe { _mm_loadu_si128(four.as_ptr().cast()) };
            frame!(four);
        }
        // SAFETY: arrays of four.
        let put = |to: &mut [f64; LANES], v: __m256d| unsafe { _mm256_storeu_pd(to.as_mut_ptr(), v) };
        for (to, v) in group.x.iter_mut().zip([x1, x2]).chain(group.s.iter_mut().zip([s1, s2])).chain(group.y.iter_mut().zip([y1, y2])) {
            put(to, v);
        }
        put(&mut group.sum, sum);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors and plain code differ by rounding only, whatever the channels and however the frames are cut.
    #[test]
    fn all_ways_agree() {
        for ch in 1..=9 {
            let mut seed = 1u32;
            let mut data: Vec<i32> = (0..ch * 20_000)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    seed as i32 >> (seed >> 13 & 7)
                })
                .collect();
            // Silence long enough to be more than quiet, and the lowest sample.
            data[ch * 9000..ch * 16_000].fill(0);
            data[ch * 17_000 + ch - 1] = i32::MIN;
            let weights: Vec<f64> = (0..ch).map(|c| if c == 3 { 0.0 } else { 1.0 + c as f64 / 8.0 }).collect();
            let run = |wide: bool, cuts: &[usize]| {
                let mut l = Loudness::new(8000, weights.clone());
                #[cfg(target_arch = "x86_64")]
                {
                    l.wide &= wide;
                }
                #[cfg(not(target_arch = "x86_64"))]
                let _ = wide;
                let (mut at, mut sums) = (0, Vec::new());
                for n in cuts.iter().cycle() {
                    let end = (at + n * ch).min(data.len());
                    l.add(&data[at..end]);
                    at = end;
                    sums.push((at, l.take()));
                    if at == data.len() {
                        break;
                    }
                }
                assert!(l.groups.iter().flat_map(|g| [g.x, g.s, g.y]).flatten().flatten().all(|v| v == 0.0 || v.is_normal()));
                (sums, l.peak())
            };
            for cuts in [vec![20_000], vec![800], vec![1, 2, 3, 0, 5, 977]] {
                let (plain, fast) = (run(false, &cuts), run(true, &cuts));
                assert_eq!((plain.1, fast.1), (1.0, 1.0));
                for (a, b) in plain.0.iter().zip(&fast.0) {
                    assert!(a.0 == b.0 && (a.1 - b.1).abs() <= 1e-12 * a.1 + 1e-25, "{ch} channels: {a:?}, {b:?}");
                }
            }
        }
    }
}
