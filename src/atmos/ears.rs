//! Headphones: what each ear hears of speakers around the listener. The head is a ball, after Brown
//! and Duda's model ("A structural model for binaural sound synthesis", 1998): the sound comes later
//! and duller to the ear that is turned away. What comes from behind or above is coloured a little as
//! an outer ear does it. It is nobody's measured head, and there is no echo of a room.

use super::SPEAKERS;
use crate::mlp::MAX_UNIT;
use std::f64::consts::{FRAC_PI_2, PI};

/// From the middle of the head to an ear, in seconds: 8.75 cm.
const RADIUS: f64 = 0.0875 / 343.0;
/// Half the length of the filter that delays by a part of a sample.
const HALF: usize = 12;

pub struct Ears {
    /// The most taps a filter has.
    taps: usize,
    ways: Vec<Way>,
}

/// Speakers and their way to the ears. Those on either side of the head do the same to opposite ears.
/// So a pair goes through one filter with its sum, which both ears hear alike, and through one with its
/// difference, which they hear with opposite signs: two filters instead of four.
struct Way {
    speakers: [usize; 2],
    /// For the sum and the difference. Empty where there is nothing: the difference of a speaker in the
    /// middle, and both for the LFE, which goes to both ears as it is.
    filters: [Vec<f32>; 2],
    /// The last samples of the sum and the difference, then the new ones.
    past: [Vec<f32>; 2],
    /// Nothing but silence is in `past`.
    quiet: bool,
}

/// A filter of the second order: what it adds of the input and the output before.
type Biquad = [f64; 5];

/// Raise or lower what is around a frequency.
fn peak(rate: f64, frequency: f64, q: f64, db: f64) -> Biquad {
    let (sin, cos) = (2.0 * PI * frequency / rate).sin_cos();
    let (alpha, a) = (sin / (2.0 * q), 10f64.powf(db / 40.0));
    let all = 1.0 + alpha / a;
    [(1.0 + alpha * a) / all, -2.0 * cos / all, (1.0 - alpha * a) / all, -2.0 * cos / all, (1.0 - alpha / a) / all]
}

fn filter(h: &mut [f64], f: Biquad) {
    let (mut x, mut y) = ([0.0; 2], [0.0; 2]);
    for v in h {
        let new = f[0] * *v + f[1] * x[0] + f[2] * x[1] - f[3] * y[0] - f[4] * y[1];
        (x, y) = ([*v, x[0]], [new, y[0]]);
        *v = new;
    }
}

/// How much more or less treble there is at an ear for a sound from `angle` off its axis.
fn treble(angle: f64) -> f64 {
    1.05 + 0.95 * (angle / 150f64.to_radians() * PI).cos()
}

/// The way from a direction (azimuth to the right, elevation; degrees) to an ear (-1 left, 1 right).
fn way(rate: f64, taps: usize, [azimuth, elevation]: [f64; 2], ear: f64) -> Vec<f32> {
    let (a, e) = (azimuth.to_radians(), elevation.to_radians());
    let angle = (ear * a.sin() * e.cos()).clamp(-1.0, 1.0).acos();
    let late = RADIUS * (1.0 + if angle < FRAC_PI_2 { -angle.cos() } else { angle - FRAC_PI_2 });
    let at = HALF as f64 + late * rate;
    let mut h: Vec<f64> = (0..taps)
        .map(|i| {
            let t = i as f64 - at;
            if t.abs() >= HALF as f64 {
                return 0.0;
            }
            let window = 0.5 + 0.5 * (PI * t / HALF as f64).cos();
            if t == 0.0 { 1.0 } else { (PI * t).sin() / (PI * t) * window }
        })
        .collect();
    // The head's shadow, against that for a sound from the front, which so stays as it is.
    let corner = 2.0 / RADIUS / (2.0 * rate);
    let (high, front) = (treble(angle), treble(FRAC_PI_2));
    let all = front + corner;
    filter(&mut h, [(high + corner) / all, (corner - high) / all, 0.0, (corner - front) / all, 0.0]);
    let behind = (-a.cos() * e.cos()).max(0.0);
    if behind > 0.01 {
        filter(&mut h, peak(rate, 1000.0, 1.0, 2.0 * behind));
        filter(&mut h, peak(rate, 4000.0, 0.8, -5.0 * behind));
    }
    if elevation > 0.0 {
        filter(&mut h, peak(rate, 8000.0, 1.5, 5.0 * e.sin()));
        filter(&mut h, peak(rate, 4000.0, 1.0, -2.0 * e.sin()));
    }
    h.iter().map(|v| (v * std::f64::consts::FRAC_1_SQRT_2) as f32).collect()
}

/// Add what a filter gives to `out`. `past` has the samples from `taps` before the first on, the
/// newest at `taps`.
fn convolve(out: &mut [f32], filter: &[f32], past: &[f32], taps: usize) {
    // The sums of many samples stay in registers.
    fn some<const N: usize>(out: &mut [f32; N], filter: &[f32], past: &[f32]) {
        let mut sum = [0.0; N];
        // From the newest sample back.
        for (by, from) in filter.iter().zip(past.windows(N).rev()) {
            for (s, v) in sum.iter_mut().zip(from) {
                // ARM does both in one instruction.
                *s = if cfg!(target_arch = "aarch64") { v.mul_add(*by, *s) } else { *s + v * by };
            }
        }
        out.iter_mut().zip(&sum).for_each(|(o, s)| *o += s);
    }
    let (many, rest) = out.as_chunks_mut::<32>();
    let mut at = taps;
    for o in many {
        some(o, filter, &past[..at + 32]);
        at += 32;
    }
    let (eights, rest) = rest.as_chunks_mut::<8>();
    for o in eights {
        some(o, filter, &past[..at + 8]);
        at += 8;
    }
    for o in rest {
        some(std::array::from_mut(o), filter, &past[..at + 1]);
        at += 1;
    }
}

impl Ears {
    /// For speakers in these directions. Each on the right follows its counterpart on the left.
    pub fn new(rate: u32, directions: &[Option<[f64; 2]>]) -> Self {
        let rate = rate as f64;
        let taps = 2 * HALF + (rate * 0.0018) as usize;
        let mut ways = Vec::new();
        let mut n = 0;
        while n < directions.len() {
            let pair = directions[n].is_some_and(|d| d[0] != 0.0);
            let filters = match directions[n] {
                None => [vec![], vec![]],
                Some(d) => {
                    let (near, far) = (way(rate, taps, d, -1.0), way(rate, taps, d, 1.0));
                    let half = |sign: f32| {
                        let mut h: Vec<f32> = near.iter().zip(&far).map(|(a, b)| (a + sign * b) / 2.0).collect();
                        // The end that is more than 120 dB down.
                        h.truncate(h.iter().rposition(|v| v.abs() > 1e-6).map_or(0, |i| i + 1));
                        h
                    };
                    if pair {
                        debug_assert!(directions[n + 1] == Some([-d[0], d[1]]));
                    }
                    [half(1.0), if pair { half(-1.0) } else { vec![] }]
                }
            };
            let past = || vec![0.0; taps + MAX_UNIT];
            ways.push(Way { speakers: [n, n + pair as usize], filters, past: [past(), past()], quiet: true });
            n += 1 + pair as usize;
        }
        Ears { taps, ways }
    }

    pub fn reset(&mut self) {
        for w in &mut self.ways {
            w.past.iter_mut().for_each(|p| p.fill(0.0));
            w.quiet = true;
        }
    }

    /// Turn `unit` samples of each speaker into those for the ears, which take the first two places.
    pub fn listen(&mut self, speakers: &mut [[f32; MAX_UNIT]; SPEAKERS], unit: usize) {
        let taps = self.taps;
        // What the ears hear alike, and with opposite signs.
        let [mut alike, mut apart] = [[0.0f32; MAX_UNIT]; 2];
        for w in &mut self.ways {
            let [a, b] = w.speakers.map(|n| &speakers[n][..unit]);
            let silent = a.iter().chain(b).all(|v| *v == 0.0);
            if silent && w.quiet {
                continue;
            }
            let [sum, difference] = &mut w.past;
            if w.speakers[0] == w.speakers[1] {
                sum[taps..taps + unit].copy_from_slice(a);
            } else {
                for (((s, d), a), b) in sum[taps..].iter_mut().zip(&mut difference[taps..]).zip(a).zip(b) {
                    (*s, *d) = (a + b, a - b);
                }
                convolve(&mut apart[..unit], &w.filters[1], difference, taps);
                difference.copy_within(unit..unit + taps, 0);
            }
            if w.filters[0].is_empty() {
                alike[..unit].iter_mut().zip(&sum[taps - HALF..]).for_each(|(o, v)| *o += v * std::f32::consts::FRAC_1_SQRT_2);
            } else {
                convolve(&mut alike[..unit], &w.filters[0], sum, taps);
            }
            sum.copy_within(unit..unit + taps, 0);
            w.quiet = silent && [sum, difference].iter().all(|p| p[..taps].iter().all(|v| *v == 0.0));
        }
        for i in 0..unit {
            (speakers[0][i], speakers[1][i]) = (alike[i] + apart[i], alike[i] - apart[i]);
        }
    }
}
