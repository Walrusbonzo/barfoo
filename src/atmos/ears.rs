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
    /// The filters' length.
    taps: usize,
    /// For each speaker what it does on the way to the left and the right ear. None for the LFE, which
    /// goes to both as it is.
    ways: Vec<Option<[Vec<f32>; 2]>>,
    /// Each speaker's last samples, then the new ones.
    past: Vec<Vec<f32>>,
    quiet: Vec<bool>,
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

impl Ears {
    /// For speakers in these directions.
    pub fn new(rate: u32, directions: &[Option<[f64; 2]>]) -> Self {
        let rate = rate as f64;
        let taps = 2 * HALF + (rate * 0.0018) as usize;
        let ways = directions.iter().map(|d| d.map(|d| [way(rate, taps, d, -1.0), way(rate, taps, d, 1.0)])).collect();
        Ears { taps, ways, past: vec![vec![0.0; taps + MAX_UNIT]; directions.len()], quiet: vec![true; directions.len()] }
    }

    pub fn reset(&mut self) {
        self.past.iter_mut().for_each(|p| p.fill(0.0));
        self.quiet.fill(true);
    }

    /// Turn `unit` samples of each speaker into those for the ears, which take the first two places.
    pub fn listen(&mut self, speakers: &mut [[f32; MAX_UNIT]; SPEAKERS], unit: usize) {
        let mut ears = [[0.0f32; MAX_UNIT]; 2];
        for (n, way) in self.ways.iter().enumerate() {
            let new = &speakers[n][..unit];
            let silent = new.iter().all(|v| *v == 0.0);
            if silent && self.quiet[n] {
                continue;
            }
            let past = &mut self.past[n];
            past[self.taps..self.taps + unit].copy_from_slice(new);
            for (ear, out) in ears.iter_mut().enumerate() {
                match way {
                    None => {
                        let from = &past[self.taps - HALF..];
                        out[..unit].iter_mut().zip(from).for_each(|(o, v)| *o += v * std::f32::consts::FRAC_1_SQRT_2);
                    }
                    Some(way) => {
                        for (k, by) in way[ear].iter().enumerate() {
                            let from = &past[self.taps - k..][..unit];
                            out[..unit].iter_mut().zip(from).for_each(|(o, v)| *o += v * by);
                        }
                    }
                }
            }
            past.copy_within(unit..unit + self.taps, 0);
            self.quiet[n] = silent && past[..self.taps].iter().all(|v| *v == 0.0);
        }
        speakers[..2].copy_from_slice(&ears);
    }
}
