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
                // 64-bit ARM does both in one instruction.
                *s = if cfg!(target_arch = "aarch64") { v.mul_add(*by, *s) } else { *s + v * by };
            }
        }
        out.iter_mut().zip(&sum).for_each(|(o, s)| *o += s);
    }
    let mut at = taps;
    #[cfg(target_arch = "x86_64")]
    let out = if super::fast::usable() {
        // SAFETY: the processor has what it takes.
        let done = unsafe { x86::convolve(out, filter, past, taps) };
        at += done;
        &mut out[done..]
    } else {
        out
    };
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    let out = {
        let done = arm::convolve(out, filter, past, taps);
        at += done;
        &mut out[done..]
    };
    let (many, rest) = out.as_chunks_mut::<32>();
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

super::fast::versions! {
    /// Whether all are 0, of either sign.
    zeros = plain_zeros(v: &[f32]) -> bool
}
#[inline(always)]
fn plain_zeros(v: &[f32]) -> bool {
    v.iter().fold(0, |all, v| all | v.to_bits() << 1) == 0
}

super::fast::versions! {
    /// The sums and the differences of two channels.
    both = plain_both(a: &[f32], b: &[f32], sum: &mut [f32], difference: &mut [f32])
}
#[inline(always)]
fn plain_both(a: &[f32], b: &[f32], sum: &mut [f32], difference: &mut [f32]) {
    for (((s, d), a), b) in sum.iter_mut().zip(difference).zip(a).zip(b) {
        (*s, *d) = (a + b, a - b);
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
            let silent = zeros(a) && zeros(b);
            if silent && w.quiet {
                continue;
            }
            let [sum, difference] = &mut w.past;
            if w.speakers[0] == w.speakers[1] {
                sum[taps..taps + unit].copy_from_slice(a);
            } else {
                both(a, b, &mut sum[taps..], &mut difference[taps..]);
                convolve(&mut apart[..unit], &w.filters[1], difference, taps);
                difference.copy_within(unit..unit + taps, 0);
            }
            if w.filters[0].is_empty() {
                alike[..unit].iter_mut().zip(&sum[taps - HALF..]).for_each(|(o, v)| *o += v * std::f32::consts::FRAC_1_SQRT_2);
            } else {
                convolve(&mut alike[..unit], &w.filters[0], sum, taps);
            }
            sum.copy_within(unit..unit + taps, 0);
            w.quiet = silent && zeros(&sum[..taps]) && zeros(&difference[..taps]);
        }
        let [left, right, ..] = speakers;
        both(&alike[..unit], &apart[..unit], left, right);
    }
}

#[cfg(test)]
#[test]
fn filters_as_one_by_one() {
    let noise = |n: usize| ((n * n * 7919 + n * 104_729) % 65_537) as f32 / 32_768.0 - 1.0;
    let taps = 180;
    let past: Vec<f32> = (0..taps + 160).map(noise).collect();
    for len in [1, 8, 31, 32, 33, 63, 64, 97, 128, 150, taps + 1] {
        let filter: Vec<f32> = (0..len).map(|n| noise(n + 1000)).collect();
        for count in [1, 7, 8, 31, 40, 47, 80, 113, 160] {
            let mut out: Vec<f32> = (0..count).map(|n| noise(n + 2000)).collect();
            let expected: Vec<f64> = (0..count).map(|n| out[n] as f64 + (0..len).map(|k| filter[k] as f64 * past[taps + n - k] as f64).sum::<f64>()).collect();
            convolve(&mut out, &filter, &past[..taps + count], taps);
            for (n, (a, b)) in out.iter().zip(&expected).enumerate() {
                assert!((*a as f64 - b).abs() < 2e-5, "{len} taps, sample {n} of {count}: {a} {b}");
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    /// `convolve` for forty samples at a time, as many as an access unit has at 48 kHz. Gives how many that
    /// made. There are two sums for each sample, so that one tap needn't wait for the last.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn convolve(out: &mut [f32], filter: &[f32], past: &[f32], taps: usize) -> usize {
        let count = out.len() / 40 * 40;
        assert!(past.len() >= taps + count && filter.len() <= taps + 1);
        let (pairs, last) = filter.as_chunks::<2>();
        for at in (0..count).step_by(40) {
            let mut sums = [_mm256_setzero_ps(); 5];
            let mut others = sums;
            let mut from = past.as_ptr().add(taps + at);
            for [a, b] in pairs {
                let (a, b) = (_mm256_set1_ps(*a), _mm256_set1_ps(*b));
                for i in 0..5 {
                    sums[i] = _mm256_fmadd_ps(a, _mm256_loadu_ps(from.add(8 * i)), sums[i]);
                    others[i] = _mm256_fmadd_ps(b, _mm256_loadu_ps(from.sub(1).add(8 * i)), others[i]);
                }
                from = from.sub(2);
            }
            if let [a] = last {
                for (i, sum) in sums.iter_mut().enumerate() {
                    *sum = _mm256_fmadd_ps(_mm256_set1_ps(*a), _mm256_loadu_ps(from.add(8 * i)), *sum);
                }
            }
            for i in 0..5 {
                let to = out.as_mut_ptr().add(at + 8 * i);
                _mm256_storeu_ps(to, _mm256_add_ps(_mm256_loadu_ps(to), _mm256_add_ps(sums[i], others[i])));
            }
        }
        count
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
mod arm {
    use crate::flac::neon::*;

    /// Samples worked out at a time, as many as an access unit has at 48 kHz, and taps.
    const ROWS: usize = 40;
    const TAPS: usize = if cfg!(target_arch = "aarch64") { 32 } else { 8 };

    /// `convolve` for `ROWS` samples at a time. Gives how many that made.
    pub fn convolve(out: &mut [f32], filter: &[f32], past: &[f32], taps: usize) -> usize {
        let count = out.len() / ROWS * ROWS;
        assert!(past.len() >= taps + count && filter.len() <= taps + 1);
        let (many, rest) = filter.as_chunks::<TAPS>();
        for at in (0..count).step_by(ROWS) {
            // SAFETY: `past` reaches from `filter.len() - 1` samples before the first one to the last.
            unsafe {
                let mut from = past.as_ptr().add(taps + at);
                let mut sums = [vdupq_n_f32(0.0); ROWS / 4];
                for by in many {
                    add(&mut sums, by, from);
                    from = from.sub(TAPS);
                }
                for by in rest {
                    for (i, sum) in sums.iter_mut().enumerate() {
                        *sum = vfmaq_n_f32(*sum, vld1q_f32(from.add(4 * i)), *by);
                    }
                    from = from.sub(1);
                }
                for (i, sum) in sums.iter().enumerate() {
                    let to = out.as_mut_ptr().add(at + 4 * i);
                    vst1q_f32(to, vaddq_f32(vld1q_f32(to), *sum));
                }
            }
        }
        count
    }

    /// Add what `TAPS` taps give. `from` is where the first sample is for the first tap.
    ///
    /// Four samples from any place on are the ones that several sums want, each for another tap. So they
    /// are loaded once, and added to all of those: a small core spends a cycle on each load. They are
    /// loaded two steps ahead.
    #[cfg(target_arch = "aarch64")]
    #[inline]
    unsafe fn add(sums: &mut [float32x4_t; ROWS / 4], by: &[f32; TAPS], from: *const f32) {
        std::arch::asm!("
            ldp q10, q11, [{by}]
            ldp q12, q13, [{by}, #32]
            ldp q14, q15, [{by}, #64]
            ldp q16, q17, [{by}, #96]
            ldr q29, [{from}], #4
            ldr q30, [{from}], #4
            // Seventeen times four steps: from 31 samples before the first to 36 after it.
            .irp four, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16
            .irp lane, 3,2,1,0
            // Which of the three registers has this step's samples, and which is free.
            .irp now, 0,1,2
            .if (4 * \\four + 3 - \\lane) % 3 == \\now
            .if 4 * \\four + 3 - \\lane < 66
            .if \\now == 0
            ldr q31, [{from}], #4
            .elseif \\now == 1
            ldr q29, [{from}], #4
            .else
            ldr q30, [{from}], #4
            .endif
            .endif
            .irp sum, 0,1,2,3,4,5,6,7,8,9
            .irp tap, 0,1,2,3,4,5,6,7
            .if \\sum + 7 - \\tap == \\four
            .if \\now == 0
            fmla.4s v\\sum, v29, v1\\tap[\\lane]
            .elseif \\now == 1
            fmla.4s v\\sum, v30, v1\\tap[\\lane]
            .else
            fmla.4s v\\sum, v31, v1\\tap[\\lane]
            .endif
            .endif
            .endr
            .endr
            .endif
            .endr
            .endr
            .endr",
            by = in(reg) by,
            from = inout(reg) from.sub(TAPS - 1) => _,
            inout("v0") sums[0], inout("v1") sums[1], inout("v2") sums[2], inout("v3") sums[3], inout("v4") sums[4],
            inout("v5") sums[5], inout("v6") sums[6], inout("v7") sums[7], inout("v8") sums[8], inout("v9") sums[9],
            out("v10") _, out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _, out("v16") _, out("v17") _,
            out("v29") _, out("v30") _, out("v31") _,
            options(nostack, readonly),
        );
    }

    /// The same for 32-bit ARM, whose registers hold eight taps: `d0[0]` is the first one, and q6 to q15 are the
    /// sums. The samples that the first tap has for the first sum come in the eighth place.
    #[cfg(target_arch = "arm")]
    #[inline]
    unsafe fn add(sums: &mut [float32x4_t; ROWS / 4], by: &[f32; TAPS], from: *const f32) {
        std::arch::asm!("
            vld1.32 {{d0, d1, d2, d3}}, [{by}]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q6, q2, d3[1]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q6, q3, d3[0]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q6, q4, d2[1]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q6, q2, d2[0]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q6, q3, d1[1]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q7, q3, d3[1]
            vmla.f32 q6, q4, d1[0]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q7, q4, d3[0]
            vmla.f32 q6, q2, d0[1]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q7, q2, d2[1]
            vmla.f32 q6, q3, d0[0]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q7, q3, d2[0]
            vmla.f32 q7, q4, d1[1]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q8, q4, d3[1]
            vmla.f32 q7, q2, d1[0]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q8, q2, d3[0]
            vmla.f32 q7, q3, d0[1]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q8, q3, d2[1]
            vmla.f32 q7, q4, d0[0]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q8, q4, d2[0]
            vmla.f32 q8, q2, d1[1]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q9, q2, d3[1]
            vmla.f32 q8, q3, d1[0]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q9, q3, d3[0]
            vmla.f32 q8, q4, d0[1]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q9, q4, d2[1]
            vmla.f32 q8, q2, d0[0]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q9, q2, d2[0]
            vmla.f32 q9, q3, d1[1]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q10, q3, d3[1]
            vmla.f32 q9, q4, d1[0]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q10, q4, d3[0]
            vmla.f32 q9, q2, d0[1]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q10, q2, d2[1]
            vmla.f32 q9, q3, d0[0]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q10, q3, d2[0]
            vmla.f32 q10, q4, d1[1]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q11, q4, d3[1]
            vmla.f32 q10, q2, d1[0]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q11, q2, d3[0]
            vmla.f32 q10, q3, d0[1]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q11, q3, d2[1]
            vmla.f32 q10, q4, d0[0]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q11, q4, d2[0]
            vmla.f32 q11, q2, d1[1]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q12, q2, d3[1]
            vmla.f32 q11, q3, d1[0]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q12, q3, d3[0]
            vmla.f32 q11, q4, d0[1]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q12, q4, d2[1]
            vmla.f32 q11, q2, d0[0]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q12, q2, d2[0]
            vmla.f32 q12, q3, d1[1]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q13, q3, d3[1]
            vmla.f32 q12, q4, d1[0]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q13, q4, d3[0]
            vmla.f32 q12, q2, d0[1]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q13, q2, d2[1]
            vmla.f32 q12, q3, d0[0]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q13, q3, d2[0]
            vmla.f32 q13, q4, d1[1]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q14, q4, d3[1]
            vmla.f32 q13, q2, d1[0]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q14, q2, d3[0]
            vmla.f32 q13, q3, d0[1]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q14, q3, d2[1]
            vmla.f32 q13, q4, d0[0]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q14, q4, d2[0]
            vmla.f32 q14, q2, d1[1]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q15, q2, d3[1]
            vmla.f32 q14, q3, d1[0]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q15, q3, d3[0]
            vmla.f32 q14, q4, d0[1]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q15, q4, d2[1]
            vmla.f32 q14, q2, d0[0]
            vld1.32 {{d8, d9}}, [{from}], {step}
            vmla.f32 q15, q2, d2[0]
            vmla.f32 q15, q3, d1[1]
            vld1.32 {{d4, d5}}, [{from}], {step}
            vmla.f32 q15, q4, d1[0]
            vld1.32 {{d6, d7}}, [{from}], {step}
            vmla.f32 q15, q2, d0[1]
            vmla.f32 q15, q3, d0[0]",
            by = in(reg) by,
            step = in(reg) 4,
            from = inout(reg) from.sub(TAPS - 1) => _,
            inout("q6") sums[0], inout("q7") sums[1], inout("q8") sums[2], inout("q9") sums[3], inout("q10") sums[4],
            inout("q11") sums[5], inout("q12") sums[6], inout("q13") sums[7], inout("q14") sums[8], inout("q15") sums[9],
            out("q0") _, out("q1") _, out("q2") _, out("q3") _, out("q4") _,
            options(nostack, readonly),
        );
    }
}
