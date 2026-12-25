//! The renderer's loops over samples, made twice on x86-64: for any processor, and for those with AVX2 and FMA.
//! Both give the same bits. On ARM vectors are always there, and fused multiplications round a little
//! differently.

use super::{Gains, SPEAKERS};
use crate::mlp::MAX_UNIT;

/// Whether to use AVX2. `BARFOO_RENDER=plain` forces the portable code, for testing.
#[cfg(target_arch = "x86_64")]
pub fn usable() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| {
        std::env::var_os("BARFOO_RENDER").is_none_or(|v| v != "plain") && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma")
    })
}

/// Makes a function that runs `$plain`, a function that is always put in place, compiled for what the
/// processor has.
macro_rules! versions {
    ($(#[$doc:meta])* $name:ident = $plain:ident($($arg:ident: $type:ty),*) $(-> $result:ty)?) => {
        $(#[$doc])*
        #[inline]
        pub fn $name($($arg: $type),*) $(-> $result)? {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2,fma")]
                fn wide($($arg: $type),*) $(-> $result)? {
                    $plain($($arg),*)
                }
                if $crate::atmos::fast::usable() {
                    // SAFETY: the processor has what it takes.
                    return unsafe { wide($($arg),*) };
                }
            }
            $plain($($arg),*)
        }
    };
}
pub(super) use versions;

pub type Buses = [[f32; MAX_UNIT]; SPEAKERS];

versions! {
    /// Make floating point numbers of samples. Says whether all are 0.
    floats = plain_floats(samples: &[i32], to: &mut [f32; MAX_UNIT]) -> bool
}
#[inline(always)]
fn plain_floats(samples: &[i32], to: &mut [f32; MAX_UNIT]) -> bool {
    let mut all = 0;
    for (p, v) in to.iter_mut().zip(samples) {
        *p = *v as f32;
        all |= v;
    }
    all == 0
}

versions! {
    /// Add samples to the speakers from place `at` on.
    mix = plain_mix(buses: &mut Buses, at: usize, samples: &[f32], gains: &Gains)
}
#[inline(always)]
fn plain_mix(buses: &mut Buses, at: usize, samples: &[f32], gains: &Gains) {
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    let (at, samples) = {
        let done = arm::mix(buses, at, samples, gains);
        (at + done, &samples[done..])
    };
    for (bus, gain) in buses.iter_mut().zip(gains).filter(|(_, g)| **g != 0.0) {
        bus[at..at + samples.len()].iter_mut().zip(samples).for_each(|(b, v)| *b += *v * gain);
    }
}

/// Most samples of a `ramp`.
pub const STEP: usize = 32;
const COUNT: [f32; STEP] = {
    let (mut count, mut i) = ([0.0; STEP], 0);
    while i < STEP {
        count[i] = (i + 1) as f32;
        i += 1;
    }
    count
};

versions! {
    /// The same with gains that go from one set to another in a straight line.
    ramp = plain_ramp(buses: &mut Buses, at: usize, samples: &[f32], from: &Gains, to: &Gains)
}
#[inline(always)]
fn plain_ramp(buses: &mut Buses, at: usize, samples: &[f32], from: &Gains, to: &Gains) {
    let step = 1.0 / samples.len() as f32;
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    if samples.len() % 8 == 0 {
        return arm::ramp(buses, at, samples, from, to, step);
    }
    for ((bus, a), b) in buses.iter_mut().zip(from).zip(to).filter(|((_, a), b)| **a != 0.0 || **b != 0.0) {
        let by = (b - a) * step;
        for ((o, v), i) in bus[at..at + samples.len()].iter_mut().zip(samples).zip(&COUNT) {
            *o += v * (a + by * i);
        }
    }
}

/// A sample as `Renderer::render` gives it. What is cut off is far below the last bit that is kept.
#[inline(always)]
fn quarter_level(v: f32) -> i32 {
    // The greatest number below the limit.
    const MOST: f32 = 2_147_483_520.0;
    let v = v * 64.0;
    let v = if v > -MOST { v } else { -MOST };
    let v = if v < MOST { v } else { MOST };
    // SAFETY: it is within the limits, and a NaN has become one of them.
    unsafe { v.to_int_unchecked() }
}

/// Put `channels` speakers side by side, for as many samples as `out` has room for.
pub fn output(buses: &Buses, channels: usize, out: &mut [i32]) {
    let count = out.len() / channels;
    assert!(count <= MAX_UNIT && channels <= SPEAKERS);
    // SAFETY: the processor has what it takes, and there is room.
    #[cfg(target_arch = "x86_64")]
    let done = if usable() { unsafe { x86::output(buses, channels, out) } } else { 0 };
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    let done = arm::output(buses, channels, out);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
    let done = 0;
    for (c, bus) in buses[..channels].iter().enumerate() {
        for (row, v) in out[done * channels..].chunks_exact_mut(channels).zip(&bus[done..]) {
            row[c] = quarter_level(*v);
        }
    }
}

versions! {
    /// Whether nothing `Renderer::render` gave goes beyond full scale once it is back at its level.
    quiet = plain_quiet(data: &[i32]) -> bool
}
#[inline(always)]
fn plain_quiet(data: &[i32]) -> bool {
    data.iter().fold(0, |all, v| all | (v ^ v >> 31)) < 1 << 29
}

versions! {
    /// Bring what isn't too loud back to its level.
    whole = plain_whole(data: &mut [i32])
}
#[inline(always)]
fn plain_whole(data: &mut [i32]) {
    data.iter_mut().for_each(|v| *v = ((*v + 32) >> 6).min((1 << 23) - 1) << 8);
}

versions! {
    /// The same with a gain.
    turned_down = plain_turned_down(row: &mut [i32], gain: f32)
}
#[inline(always)]
fn plain_turned_down(row: &mut [i32], gain: f32) {
    const MOST: f32 = ((1 << 23) - 1) as f32;
    for v in row {
        let x = *v as f32 * gain / 64.0;
        let x = x + 0.5f32.copysign(x);
        let x = if x > -MOST { x } else { -MOST };
        let x = if x < MOST { x } else { MOST };
        // SAFETY: it is within the limits.
        *v = unsafe { x.to_int_unchecked::<i32>() } << 8;
    }
}

versions! {
    /// Each row's highest peak.
    peaks = plain_peaks(data: &[i32], channels: usize, to: &mut Vec<f32>)
}
#[inline(always)]
fn plain_peaks(data: &[i32], channels: usize, to: &mut Vec<f32>) {
    to.extend(data.chunks_exact(channels).map(|row| row.iter().fold(0, |m, v| m.max(v.unsigned_abs())) as f32));
}

/// What vectors make is what single samples do.
#[cfg(test)]
#[test]
fn vectors_as_one_by_one() {
    let noise = |n: usize| ((n * n * 7919 + n * 104_729) % 65_537) as f32 / 32_768.0 - 1.0;
    for round in 0..500 {
        let at = round * 7 % 60;
        let len = 1 + round * 11 % 100;
        let samples: Vec<f32> = (0..len).map(|n| noise(n + round) * 8_388_608.0).collect();
        let from: Gains = std::array::from_fn(|i| if i % 3 == round % 3 { 0.0 } else { noise(i + round).abs() });
        let to: Gains = std::array::from_fn(|i| if i % 4 > 1 { 0.0 } else { noise(i + round + 50).abs() });
        let start: Box<Buses> = Box::new(std::array::from_fn(|c| std::array::from_fn(|i| noise(c * 200 + i) * 8_388_608.0)));
        let same = |a: &Buses, expected: &dyn Fn(usize, usize) -> f64, what: &str| {
            for (c, i) in (0..SPEAKERS).flat_map(|c| (0..MAX_UNIT).map(move |i| (c, i))) {
                let b = start[c][i] as f64 + if (at..at + len).contains(&i) { expected(c, i - at) } else { 0.0 };
                assert!((a[c][i] as f64 - b).abs() < 4.0, "{what}, round {round}, {c} {i}: {} {b}", a[c][i]);
            }
        };
        let mut buses = start.clone();
        mix(&mut buses, at, &samples, &from);
        same(&buses, &|c, i| samples[i] as f64 * from[c] as f64, "mix");
        if len <= STEP {
            let mut buses = start.clone();
            ramp(&mut buses, at, &samples, &from, &to);
            same(&buses, &|c, i| samples[i] as f64 * (from[c] as f64 + (to[c] - from[c]) as f64 * (i + 1) as f64 / len as f64), "ramp");
        }
        let channels = 1 + round % SPEAKERS;
        // Some of them out of range.
        buses.iter_mut().flatten().for_each(|v| *v *= 5.0);
        let mut out = vec![0; channels * len];
        output(&buses, channels, &mut out);
        for (n, v) in out.iter().enumerate() {
            let b = quarter_level(buses[n % channels][n / channels]);
            // The lowest number is another one on ARM.
            assert!((*v as i64 - b as i64).abs() <= if b < -2_147_483_000 { 128 } else { 0 }, "output {n}: {v} {b}");
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    /// `output` for eight rows at a time. Gives how many that made.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn output(buses: &Buses, channels: usize, out: &mut [i32]) -> usize {
        let count = out.len() / channels / 8 * 8;
        let up = _mm256_set1_ps(64.0);
        let (least, most) = (_mm256_set1_ps(-2_147_483_520.0), _mm256_set1_ps(2_147_483_520.0));
        for row in (0..count).step_by(8) {
            let to = out.as_mut_ptr().add(row * channels);
            let load = |c: usize| {
                let v = _mm256_mul_ps(_mm256_loadu_ps(buses[c][row..].as_ptr()), up);
                _mm256_cvttps_epi32(_mm256_min_ps(_mm256_max_ps(v, least), most))
            };
            let mut c = 0;
            while c + 2 <= channels {
                let (v0, v1) = (load(c), load(c + 1));
                let (a, b) = (_mm256_unpacklo_epi32(v0, v1), _mm256_unpackhi_epi32(v0, v1));
                if c + 4 <= channels {
                    let (v2, v3) = (load(c + 2), load(c + 3));
                    let (e, f) = (_mm256_unpacklo_epi32(v2, v3), _mm256_unpackhi_epi32(v2, v3));
                    let rows = [_mm256_unpacklo_epi64(a, e), _mm256_unpackhi_epi64(a, e), _mm256_unpacklo_epi64(b, f), _mm256_unpackhi_epi64(b, f)];
                    for (i, r) in rows.into_iter().enumerate() {
                        _mm_storeu_si128(to.add(i * channels + c).cast(), _mm256_castsi256_si128(r));
                        _mm_storeu_si128(to.add((i + 4) * channels + c).cast(), _mm256_extracti128_si256::<1>(r));
                    }
                    c += 4;
                } else {
                    for (i, r) in [a, _mm256_unpackhi_epi64(a, a), b, _mm256_unpackhi_epi64(b, b)].into_iter().enumerate() {
                        _mm_storel_epi64(to.add(i * channels + c).cast(), _mm256_castsi256_si128(r));
                        _mm_storel_epi64(to.add((i + 4) * channels + c).cast(), _mm256_extracti128_si256::<1>(r));
                    }
                    c += 2;
                }
            }
            // No layout has an odd number.
            if c < channels {
                for (i, v) in buses[c][row..row + 8].iter().enumerate() {
                    *to.add(i * channels + c) = quarter_level(*v);
                }
            }
        }
        count
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
mod arm {
    use super::*;
    use crate::flac::neon::*;

    /// The speakers whose gains, one of several, aren't 0.
    #[inline(always)]
    fn heard(silent: impl Fn(usize) -> bool) -> ([usize; SPEAKERS], usize) {
        let (mut list, mut count) = ([0; SPEAKERS], 0);
        for i in 0..SPEAKERS {
            if !silent(i) {
                list[count] = i;
                count += 1;
            }
        }
        (list, count)
    }

    /// `mix` for sixteen samples at a time, which stay in registers for all speakers. Gives how many
    /// that made.
    pub fn mix(buses: &mut Buses, at: usize, samples: &[f32], gains: &Gains) -> usize {
        let (list, count) = heard(|i| gains[i] == 0.0);
        let many = samples.as_chunks::<16>().0;
        assert!(at + samples.len() <= MAX_UNIT);
        for (n, samples) in many.iter().enumerate() {
            // SAFETY: the samples from `at` on are within a bus.
            unsafe {
                let v = vld1q_f32_x4(samples.as_ptr());
                for i in &list[..count] {
                    let to = buses[*i].as_mut_ptr().add(at + 16 * n);
                    let (a, b) = (vfmaq_n_f32(vld1q_f32(to), v.0, gains[*i]), vfmaq_n_f32(vld1q_f32(to.add(4)), v.1, gains[*i]));
                    let (c, d) = (vfmaq_n_f32(vld1q_f32(to.add(8)), v.2, gains[*i]), vfmaq_n_f32(vld1q_f32(to.add(12)), v.3, gains[*i]));
                    vst1q_f32(to, a);
                    vst1q_f32(to.add(4), b);
                    vst1q_f32(to.add(8), c);
                    vst1q_f32(to.add(12), d);
                }
            }
        }
        16 * many.len()
    }

    /// `ramp` for a multiple of eight samples. What a gain changes by goes with the samples times
    /// their number, which are the same for all speakers.
    pub fn ramp(buses: &mut Buses, at: usize, samples: &[f32], from: &Gains, to: &Gains, step: f32) {
        let (list, count) = heard(|i| from[i] == 0.0 && to[i] == 0.0);
        assert!(at + samples.len() <= MAX_UNIT);
        for (n, (samples, number)) in samples.as_chunks::<8>().0.iter().zip(COUNT.as_chunks::<8>().0).enumerate() {
            // SAFETY: the samples from `at` on are within a bus.
            unsafe {
                let (v, w) = (vld1q_f32(samples.as_ptr()), vld1q_f32(samples.as_ptr().add(4)));
                let x = vmulq_f32(v, vmulq_n_f32(vld1q_f32(number.as_ptr()), step));
                let y = vmulq_f32(w, vmulq_n_f32(vld1q_f32(number.as_ptr().add(4)), step));
                for i in &list[..count] {
                    let bus = buses[*i].as_mut_ptr().add(at + 8 * n);
                    let (a, by) = (vdupq_n_f32(from[*i]), vdupq_n_f32(to[*i] - from[*i]));
                    let (p, q) = (vfmaq_f32(vld1q_f32(bus), v, a), vfmaq_f32(vld1q_f32(bus.add(4)), w, a));
                    let (p, q) = (vfmaq_f32(p, x, by), vfmaq_f32(q, y, by));
                    vst1q_f32(bus, p);
                    vst1q_f32(bus.add(4), q);
                }
            }
        }
    }

    /// `output` for four rows at a time. Gives how many that made.
    pub fn output(buses: &Buses, channels: usize, out: &mut [i32]) -> usize {
        let count = if channels % 2 == 0 { out.len() / channels / 4 * 4 } else { 0 };
        // The conversion itself keeps to the limits, but the highest is one that `quarter_level` doesn't give.
        // SAFETY: the rows are within `out`, as `count` is.
        unsafe {
            let most = vdupq_n_f32(2_147_483_520.0);
            for row in (0..count).step_by(4) {
                let to = out.as_mut_ptr().add(row * channels);
                let load = |c: usize| vcvtq_s32_f32(vminq_f32(vmulq_n_f32(vld1q_f32(buses[c].as_ptr().add(row)), 64.0), most));
                let mut c = 0;
                while c + 4 <= channels {
                    let (v0, v1, v2, v3) = (load(c), load(c + 1), load(c + 2), load(c + 3));
                    let (e, f) = (vreinterpretq_s64_s32(vtrn1q_s32(v0, v1)), vreinterpretq_s64_s32(vtrn2q_s32(v0, v1)));
                    let (g, h) = (vreinterpretq_s64_s32(vtrn1q_s32(v2, v3)), vreinterpretq_s64_s32(vtrn2q_s32(v2, v3)));
                    let to = to.add(c);
                    vst1q_s64(to.cast(), vtrn1q_s64(e, g));
                    vst1q_s64(to.add(channels).cast(), vtrn1q_s64(f, h));
                    vst1q_s64(to.add(2 * channels).cast(), vtrn2q_s64(e, g));
                    vst1q_s64(to.add(3 * channels).cast(), vtrn2q_s64(f, h));
                    c += 4;
                }
                if c < channels {
                    let (a, b) = (load(c), load(c + 1));
                    let (e, f) = (vzip1q_s32(a, b), vzip2q_s32(a, b));
                    let to = to.add(c);
                    vst1_s32(to, vget_low_s32(e));
                    vst1_s32(to.add(channels), vget_high_s32(e));
                    vst1_s32(to.add(2 * channels), vget_low_s32(f));
                    vst1_s32(to.add(3 * channels), vget_high_s32(f));
                }
            }
        }
        count
    }
}
