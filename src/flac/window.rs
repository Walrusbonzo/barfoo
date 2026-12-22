// Ported from libFLAC (src/libFLAC/window.c).
//
// Copyright (C) 2006-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The apodization windows the encoder multiplies a block by before linear prediction.
//!
//! The encoder's choices depend on the exact values, so every expression here is the C
//! expression with its implicit conversions written out: `FLAC__real` is `f32`, `M_PI` is a
//! double, an `int` next to a `float` becomes a `float`, a `float` next to a `double` becomes a
//! `double`, and `cosf` takes its argument narrowed to `f32`. The C expression is given above
//! each one. Do not simplify them.
//!
//! Each function fills the whole slice: its length is the C parameter `L`.

use std::f64::consts::PI;

/// A C cast from `float` to `FLAC__int32`: truncation, and `INT32_MIN` for NaN or a value
/// out of range (what the x86-64 conversion instruction gives).
#[inline]
pub fn f32_to_i32(x: f32) -> i32 {
    if x >= -2_147_483_648.0f32 && x < 2_147_483_648.0f32 {
        x as i32
    } else {
        i32::MIN
    }
}

/// A C cast from `double` to `FLAC__int32`, as [`f32_to_i32`].
#[inline]
pub fn f64_to_i32(x: f64) -> i32 {
    if x > -2_147_483_649.0f64 && x < 2_147_483_648.0f64 {
        x as i32
    } else {
        i32::MIN
    }
}

/// The argument of `cosf(k * M_PI * n / N)`, with `k` a float constant and `n`, `N` ints: it
/// is computed in double and narrowed to float for `cosf`.
#[inline]
fn k_pi_n_over(k: f32, n: i32, big_n: i32) -> f32 {
    (((f64::from(k) * PI) * f64::from(n)) / f64::from(big_n)) as f32
}

#[inline]
fn cosf(x: f32) -> f32 {
    x.cos()
}

pub fn bartlett(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    let mut n = 0i32;
    if l & 1 != 0 {
        while n <= n_ / 2 {
            // window[n] = 2.0f * n / (float)N;
            window[n as usize] = 2.0f32 * n as f32 / n_ as f32;
            n += 1;
        }
        while n <= n_ {
            // window[n] = 2.0f - 2.0f * n / (float)N;
            window[n as usize] = 2.0f32 - 2.0f32 * n as f32 / n_ as f32;
            n += 1;
        }
    } else {
        while n <= l / 2 - 1 {
            window[n as usize] = 2.0f32 * n as f32 / n_ as f32;
            n += 1;
        }
        while n <= n_ {
            window[n as usize] = 2.0f32 - 2.0f32 * n as f32 / n_ as f32;
            n += 1;
        }
    }
}

pub fn bartlett_hann(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..l {
        // window[n] = (FLAC__real)(0.62f - 0.48f * fabsf((float)n/(float)N-0.5f) - 0.38f * cosf(2.0f * M_PI * ((float)n/(float)N)));
        let ratio = n as f32 / n_ as f32;
        let arg = ((f64::from(2.0f32) * PI) * f64::from(ratio)) as f32;
        window[n as usize] = 0.62f32 - 0.48f32 * (ratio - 0.5f32).abs() - 0.38f32 * cosf(arg);
    }
}

pub fn blackman(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..l {
        // window[n] = (FLAC__real)(0.42f - 0.5f * cosf(2.0f * M_PI * n / N) + 0.08f * cosf(4.0f * M_PI * n / N));
        window[n as usize] = 0.42f32 - 0.5f32 * cosf(k_pi_n_over(2.0, n, n_))
            + 0.08f32 * cosf(k_pi_n_over(4.0, n, n_));
    }
}

/// 4-term -92dB side-lobe
pub fn blackman_harris_4term_92db_sidelobe(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..=n_ {
        // window[n] = (FLAC__real)(0.35875f - 0.48829f * cosf(2.0f * M_PI * n / N) + 0.14128f * cosf(4.0f * M_PI * n / N) - 0.01168f * cosf(6.0f * M_PI * n / N));
        window[n as usize] = 0.35875f32 - 0.48829f32 * cosf(k_pi_n_over(2.0, n, n_))
            + 0.14128f32 * cosf(k_pi_n_over(4.0, n, n_))
            - 0.01168f32 * cosf(k_pi_n_over(6.0, n, n_));
    }
}

pub fn connes(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    // const double N2 = (double)N / 2.;
    let n2 = f64::from(n_) / 2.0f64;
    for n in 0..=n_ {
        // double k = ((double)n - N2) / N2;
        let mut k = (f64::from(n) - n2) / n2;
        // k = 1.0f - k * k;
        k = f64::from(1.0f32) - k * k;
        // window[n] = (FLAC__real)(k * k);
        window[n as usize] = (k * k) as f32;
    }
}

pub fn flattop(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..l {
        // window[n] = (FLAC__real)(0.21557895f - 0.41663158f * cosf(2.0f * M_PI * n / N) + 0.277263158f * cosf(4.0f * M_PI * n / N) - 0.083578947f * cosf(6.0f * M_PI * n / N) + 0.006947368f * cosf(8.0f * M_PI * n / N));
        window[n as usize] = 0.21557895f32 - 0.41663158f32 * cosf(k_pi_n_over(2.0, n, n_))
            + 0.277263158f32 * cosf(k_pi_n_over(4.0, n, n_))
            - 0.083578947f32 * cosf(k_pi_n_over(6.0, n, n_))
            + 0.006947368f32 * cosf(k_pi_n_over(8.0, n, n_));
    }
}

pub fn gauss(window: &mut [f32], stddev: f32) {
    let l = window.len() as i32;
    let n_ = l - 1;
    let n2 = f64::from(n_) / 2.0f64;

    if !(stddev > 0.0f32 && stddev <= 0.5f32) {
        // stddev is not between 0 and 0.5, might be NaN. Default to 0.5
        // (the C comment says 0.5; the code passes 0.25f)
        gauss(window, 0.25f32);
    } else {
        for n in 0..=n_ {
            // const double k = ((double)n - N2) / (stddev * N2);
            let k = (f64::from(n) - n2) / (f64::from(stddev) * n2);
            // window[n] = (FLAC__real)exp(-0.5f * k * k);
            window[n as usize] = (f64::from(-0.5f32) * k * k).exp() as f32;
        }
    }
}

pub fn hamming(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..l {
        // window[n] = (FLAC__real)(0.54f - 0.46f * cosf(2.0f * M_PI * n / N));
        window[n as usize] = 0.54f32 - 0.46f32 * cosf(k_pi_n_over(2.0, n, n_));
    }
}

pub fn hann(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..l {
        // window[n] = (FLAC__real)(0.5f - 0.5f * cosf(2.0f * M_PI * n / N));
        window[n as usize] = 0.5f32 - 0.5f32 * cosf(k_pi_n_over(2.0, n, n_));
    }
}

pub fn kaiser_bessel(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..l {
        // window[n] = (FLAC__real)(0.402f - 0.498f * cosf(2.0f * M_PI * n / N) + 0.098f * cosf(4.0f * M_PI * n / N) - 0.001f * cosf(6.0f * M_PI * n / N));
        window[n as usize] = 0.402f32 - 0.498f32 * cosf(k_pi_n_over(2.0, n, n_))
            + 0.098f32 * cosf(k_pi_n_over(4.0, n, n_))
            - 0.001f32 * cosf(k_pi_n_over(6.0, n, n_));
    }
}

pub fn nuttall(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    for n in 0..l {
        // window[n] = (FLAC__real)(0.3635819f - 0.4891775f*cosf(2.0f*M_PI*n/N) + 0.1365995f*cosf(4.0f*M_PI*n/N) - 0.0106411f*cosf(6.0f*M_PI*n/N));
        window[n as usize] = 0.3635819f32 - 0.4891775f32 * cosf(k_pi_n_over(2.0, n, n_))
            + 0.1365995f32 * cosf(k_pi_n_over(4.0, n, n_))
            - 0.0106411f32 * cosf(k_pi_n_over(6.0, n, n_));
    }
}

pub fn rectangle(window: &mut [f32]) {
    window.fill(1.0f32);
}

pub fn triangle(window: &mut [f32]) {
    let l = window.len() as i32;
    let mut n = 1i32;
    // The two branches of the C code differ only in where the rising half ends.
    let half = if l & 1 != 0 { (l + 1) / 2 } else { l / 2 };
    while n <= half {
        // window[n-1] = 2.0f * n / ((float)L + 1.0f);
        window[(n - 1) as usize] = 2.0f32 * n as f32 / (l as f32 + 1.0f32);
        n += 1;
    }
    while n <= l {
        // window[n-1] = (float)(2 * (L - n + 1)) / ((float)L + 1.0f);
        window[(n - 1) as usize] = (2 * (l - n + 1)) as f32 / (l as f32 + 1.0f32);
        n += 1;
    }
}

pub fn tukey(window: &mut [f32], p: f32) {
    let l = window.len() as i32;
    if f64::from(p) <= 0.0f64 {
        rectangle(window);
    } else if f64::from(p) >= 1.0f64 {
        hann(window);
    } else if !(p > 0.0f32 && p < 1.0f32) {
        // p is not between 0 and 1, probably NaN. Default to 0.5
        tukey(window, 0.5f32);
    } else {
        // const FLAC__int32 Np = (FLAC__int32)(p / 2.0f * L) - 1;
        let np = f32_to_i32(p / 2.0f32 * l as f32).wrapping_sub(1);
        // start with rectangle...
        rectangle(window);
        // ...replace ends with hann
        if np > 0 {
            for n in 0..=np {
                // window[n] = (FLAC__real)(0.5f - 0.5f * cosf(M_PI * n / Np));
                window[n as usize] = 0.5f32 - 0.5f32 * cosf(((PI * f64::from(n)) / f64::from(np)) as f32);
                // window[L-Np-1+n] = (FLAC__real)(0.5f - 0.5f * cosf(M_PI * (n+Np) / Np));
                window[(l - np - 1 + n) as usize] =
                    0.5f32 - 0.5f32 * cosf(((PI * f64::from(n + np)) / f64::from(np)) as f32);
            }
        }
    }
}

/// `0.5f - 0.5f * cosf(M_PI * i / Np)`
#[inline]
fn hann_edge(i: i32, np: i32) -> f32 {
    0.5f32 - 0.5f32 * cosf(((PI * f64::from(i)) / f64::from(np)) as f32)
}

pub fn partial_tukey(window: &mut [f32], p: f32, start: f32, end: f32) {
    let l = window.len() as i32;
    // const FLAC__int32 start_n = (FLAC__int32)(start * L);
    let start_n = f32_to_i32(start * l as f32);
    let end_n = f32_to_i32(end * l as f32);
    let n_ = end_n.wrapping_sub(start_n);

    if p <= 0.0f32 {
        partial_tukey(window, 0.05f32, start, end);
    } else if p >= 1.0f32 {
        partial_tukey(window, 0.95f32, start, end);
    } else if !(p > 0.0f32 && p < 1.0f32) {
        // p is not between 0 and 1, probably NaN. Default to 0.5
        partial_tukey(window, 0.5f32, start, end);
    } else {
        // Np = (FLAC__int32)(p / 2.0f * N);
        let np = f32_to_i32(p / 2.0f32 * n_ as f32);
        let mut n = 0i32;
        while n < start_n && n < l {
            window[n as usize] = 0.0f32;
            n += 1;
        }
        let mut i = 1i32;
        while n < start_n.wrapping_add(np) && n < l {
            window[n as usize] = hann_edge(i, np);
            n += 1;
            i += 1;
        }
        while n < end_n.wrapping_sub(np) && n < l {
            window[n as usize] = 1.0f32;
            n += 1;
        }
        i = np;
        while n < end_n && n < l {
            window[n as usize] = hann_edge(i, np);
            n += 1;
            i -= 1;
        }
        while n < l {
            window[n as usize] = 0.0f32;
            n += 1;
        }
    }
}

pub fn punchout_tukey(window: &mut [f32], p: f32, start: f32, end: f32) {
    let l = window.len() as i32;
    let start_n = f32_to_i32(start * l as f32);
    let end_n = f32_to_i32(end * l as f32);

    if p <= 0.0f32 {
        punchout_tukey(window, 0.05f32, start, end);
    } else if p >= 1.0f32 {
        punchout_tukey(window, 0.95f32, start, end);
    } else if !(p > 0.0f32 && p < 1.0f32) {
        // p is not between 0 and 1, probably NaN. Default to 0.5
        punchout_tukey(window, 0.5f32, start, end);
    } else {
        // Ns = (FLAC__int32)(p / 2.0f * start_n);
        let ns = f32_to_i32(p / 2.0f32 * start_n as f32);
        // Ne = (FLAC__int32)(p / 2.0f * (L - end_n));
        let ne = f32_to_i32(p / 2.0f32 * l.wrapping_sub(end_n) as f32);

        let mut n = 0i32;
        let mut i = 1i32;
        while n < ns && n < l {
            window[n as usize] = hann_edge(i, ns);
            n += 1;
            i += 1;
        }
        while n < start_n.wrapping_sub(ns) && n < l {
            window[n as usize] = 1.0f32;
            n += 1;
        }
        i = ns;
        while n < start_n && n < l {
            window[n as usize] = hann_edge(i, ns);
            n += 1;
            i -= 1;
        }
        while n < end_n && n < l {
            window[n as usize] = 0.0f32;
            n += 1;
        }
        i = 1;
        while n < end_n.wrapping_add(ne) && n < l {
            window[n as usize] = hann_edge(i, ne);
            n += 1;
            i += 1;
        }
        while n < l.wrapping_sub(ne) && n < l {
            window[n as usize] = 1.0f32;
            n += 1;
        }
        i = ne;
        while n < l {
            window[n as usize] = hann_edge(i, ne);
            n += 1;
            i -= 1;
        }
    }
}

pub fn welch(window: &mut [f32]) {
    let l = window.len() as i32;
    let n_ = l - 1;
    let n2 = f64::from(n_) / 2.0f64;
    for n in 0..=n_ {
        // const double k = ((double)n - N2) / N2;
        let k = (f64::from(n) - n2) / n2;
        // window[n] = (FLAC__real)(1.0f - k * k);
        window[n as usize] = (f64::from(1.0f32) - k * k) as f32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fnv(values: &[f32]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for v in values {
            for b in v.to_bits().to_le_bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        h
    }

    #[test]
    fn casts_follow_x86() {
        assert_eq!(f32_to_i32(1.9), 1);
        assert_eq!(f32_to_i32(-1.9), -1);
        assert_eq!(f32_to_i32(f32::NAN), i32::MIN);
        assert_eq!(f32_to_i32(3.0e9), i32::MIN);
        assert_eq!(f32_to_i32(-2_147_483_648.0), i32::MIN);
        assert_eq!(f64_to_i32(2_147_483_647.9), i32::MAX);
        assert_eq!(f64_to_i32(-2_147_483_648.9), i32::MIN);
        assert_eq!(f64_to_i32(2_147_483_648.0), i32::MIN);
        assert_eq!(f64_to_i32(f64::INFINITY), i32::MIN);
        assert_eq!(f64_to_i32(f64::NAN), i32::MIN);
        assert_eq!(f64_to_i32(-0.5), 0);
    }

    #[test]
    fn shapes() {
        let mut w = vec![0f32; 4096];
        tukey(&mut w, 0.5);
        assert_eq!(w[0], 0.0);
        assert_eq!(w[2048], 1.0);
        assert!(w[4095].abs() < 1e-6);
        // Np = (int)(0.25 * 4096) - 1 = 1023: the taper covers samples 0..=1023 at each end
        assert!(w[1022] < 1.0 && w[1023] == 1.0 && w[1024] == 1.0);
        assert!(w[4096 - 1024] == 1.0 && w[4096 - 1023] < 1.0);

        rectangle(&mut w);
        assert!(w.iter().all(|&x| x == 1.0));

        hann(&mut w);
        assert_eq!(w[0], 0.0);
        assert!((w[2048] - 1.0).abs() < 1e-5);

        let mut t = vec![0f32; 5];
        triangle(&mut t);
        assert_eq!(t, [2.0 / 6.0, 4.0 / 6.0, 1.0, 4.0 / 6.0, 2.0 / 6.0]);
        let mut b = vec![0f32; 5];
        bartlett(&mut b);
        assert_eq!(b, [0.0, 0.5, 1.0, 0.5, 0.0]);

        let mut pt = vec![0f32; 1000];
        partial_tukey(&mut pt, 0.2, 0.0, 0.5);
        assert!(pt[250] == 1.0 && pt[500] == 0.0 && pt[999] == 0.0);
        punchout_tukey(&mut pt, 0.2, 0.25, 0.5);
        assert!(pt[100] == 1.0 && pt[300] == 0.0 && pt[700] == 1.0);
    }

    #[test]
    fn nan_and_out_of_range_parameters_fall_back() {
        let mut a = vec![0f32; 64];
        let mut b = vec![0f32; 64];
        tukey(&mut a, f32::NAN);
        tukey(&mut b, 0.5);
        assert_eq!(a, b);
        gauss(&mut a, f32::NAN);
        gauss(&mut b, 0.25);
        assert_eq!(a, b);
        partial_tukey(&mut a, 0.0, 0.0, 0.5);
        partial_tukey(&mut b, 0.05, 0.0, 0.5);
        assert_eq!(a, b);
        punchout_tukey(&mut a, 2.0, 0.2, 0.6);
        punchout_tukey(&mut b, 0.95, 0.2, 0.6);
        assert_eq!(a, b);
    }

    #[test]
    fn small_lengths_do_not_panic() {
        for l in 2..40 {
            let mut w = vec![0f32; l];
            bartlett(&mut w);
            bartlett_hann(&mut w);
            blackman(&mut w);
            blackman_harris_4term_92db_sidelobe(&mut w);
            connes(&mut w);
            flattop(&mut w);
            gauss(&mut w, 0.3);
            hamming(&mut w);
            hann(&mut w);
            kaiser_bessel(&mut w);
            nuttall(&mut w);
            rectangle(&mut w);
            triangle(&mut w);
            for p in [0.0f32, 0.01, 0.3, 0.5, 0.99, 1.0] {
                tukey(&mut w, p);
                partial_tukey(&mut w, p, 0.0, 0.4);
                partial_tukey(&mut w, p, 0.3, 1.0);
                punchout_tukey(&mut w, p, 0.3, 0.6);
                punchout_tukey(&mut w, p, 0.0, 1.0);
            }
            welch(&mut w);
        }
    }

    /// The hash was taken from these functions when the encoder's output was byte identical to
    /// the C reference build, so a change here means a window no longer matches C, or that the
    /// C library's `cosf` or `exp` gives other results than on the machine the reference was
    /// built on (x86-64, glibc), which is why other platforms only print it.
    #[test]
    fn hashes_are_stable() {
        let mut all = Vec::new();
        for l in [16usize, 111, 1152, 4096, 4608] {
            let mut w = vec![0f32; l];
            let mut push = |w: &[f32]| all.push(fnv(w));
            bartlett(&mut w);
            push(&w);
            bartlett_hann(&mut w);
            push(&w);
            blackman(&mut w);
            push(&w);
            blackman_harris_4term_92db_sidelobe(&mut w);
            push(&w);
            connes(&mut w);
            push(&w);
            flattop(&mut w);
            push(&w);
            gauss(&mut w, 0.2);
            push(&w);
            hamming(&mut w);
            push(&w);
            hann(&mut w);
            push(&w);
            kaiser_bessel(&mut w);
            push(&w);
            nuttall(&mut w);
            push(&w);
            triangle(&mut w);
            push(&w);
            tukey(&mut w, 0.5);
            push(&w);
            partial_tukey(&mut w, 0.2, 0.25, 0.75);
            push(&w);
            punchout_tukey(&mut w, 0.2, 0.25, 0.75);
            push(&w);
            welch(&mut w);
            push(&w);
        }
        let combined = all.iter().fold(0u64, |a, &h| a.rotate_left(5) ^ h);
        // Printed so that a mismatch can be told apart from a changed list of windows.
        println!("window hash: {combined:#018x}");
        assert_eq!(all.len(), 80);
        if cfg!(all(target_arch = "x86_64", target_os = "linux", target_env = "gnu")) {
            assert_eq!(combined, EXPECTED_WINDOW_HASH, "the windows differ from those of the reference host");
        }
    }

    const EXPECTED_WINDOW_HASH: u64 = 0x998e_94b1_e362_2cdf;
}
