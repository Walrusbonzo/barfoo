// Ported from libFLAC (src/libFLAC/lpc.c, src/libFLAC/bitmath.c,
// src/libFLAC/include/private/bitmath.h,
// src/libFLAC/deduplication/lpc_compute_autocorrelation_intrin.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Linear prediction for the encoder: windowing, autocorrelation, the Levinson-Durbin
//! recursion, quantising the coefficients, computing the residual, and the estimates used to
//! choose a predictor order.
//!
//! The float code decides what the encoder writes, so it follows the C operator by operator:
//! `FLAC__real` is `f32`, the sums are `f64`, every implicit C conversion is written as a
//! cast, and nothing is reordered. Do not tidy the expressions.
//!
//! Buffer convention for the residual functions, as in C: a function gets the whole signal
//! buffer and the index `at` of the first sample to predict (C's `data` pointer), and reads
//! the `order` samples before it.

use std::f64::consts::LN_2;

pub const MAX_LPC_ORDER: usize = 32;
/// `FLAC__SUBFRAME_LPC_QLP_SHIFT_LEN`
const QLP_SHIFT_LEN: u32 = 5;

/// `private/bitmath.h` and `bitmath.c`.
pub mod bitmath {
    /// floor(log2(v)). The argument must not be 0.
    #[inline]
    pub fn ilog2(v: u32) -> u32 {
        debug_assert!(v > 0);
        v.leading_zeros() ^ 31
    }

    /// floor(log2(v)) for a 64-bit argument, which must not be 0.
    #[inline]
    pub fn ilog2_wide(v: u64) -> u32 {
        debug_assert!(v > 0);
        v.leading_zeros() ^ 63
    }

    /// The number of bits needed to hold `v` as a signed number, with silog2(0) = 0.
    ///
    /// silog2(-10) = 5, silog2(-8) = 4, silog2(-1) = 2, silog2(1) = 2, silog2(7) = 4,
    /// silog2(8) = 5.
    #[inline]
    pub fn silog2(v: i64) -> u32 {
        if v == 0 {
            return 0;
        }
        if v == -1 {
            return 2;
        }
        let v = if v < 0 { -(v + 1) } else { v };
        ilog2_wide(v as u64) + 2
    }
}

/// C's `lround` as glibc computes it on x86-64: round half away from zero, and `LONG_MIN` for
/// NaN and for values outside the range of `long`.
#[inline]
fn lround(x: f64) -> i64 {
    if x > -9_223_372_036_854_775_808.0f64 && x < 9_223_372_036_854_775_808.0f64 {
        x.round() as i64
    } else {
        i64::MIN
    }
}

/// The exponent C's `frexp` stores: `x` is `m * 2^e` with `m` in [0.5, 1). Zero, infinity and
/// NaN give 0, as in glibc.
fn frexp_exponent(x: f64) -> i32 {
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i32;
    if e == 0x7ff {
        return 0;
    }
    if e == 0 {
        let m = bits & ((1u64 << 52) - 1);
        if m == 0 {
            return 0;
        }
        // subnormal: the top set bit of the mantissa is at position 63 - leading_zeros
        return (63 - m.leading_zeros() as i32) - 1073;
    }
    e - 1022
}

/// `FLAC__lpc_window_data`: `out[i] = in[i] * window[i]`, the integer converted to float first.
///
/// The product is a `FLAC__real`, that is an `f32`, as in C. It is stored as the `f64` of the
/// same value, which is what the autocorrelation turns every sample into before it uses it.
pub fn window_data(input: &[i32], window: &[f32], out: &mut [f64], data_len: usize) {
    window_data_inline(input, window, out, data_len)
}

/// The body of [`window_data`], for the copies compiled for newer processors.
#[inline(always)]
pub fn window_data_inline(input: &[i32], window: &[f32], out: &mut [f64], data_len: usize) {
    let (input, window, out) = (&input[..data_len], &window[..data_len], &mut out[..data_len]);
    for ((o, &i), &w) in out.iter_mut().zip(input).zip(window) {
        *o = f64::from(i as f32 * w);
    }
}

/// `FLAC__lpc_window_data_wide`: [`window_data`] for 33-bit samples.
pub fn window_data_wide(input: &[i64], window: &[f32], out: &mut [f64], data_len: usize) {
    let (input, window, out) = (&input[..data_len], &window[..data_len], &mut out[..data_len]);
    for ((o, &i), &w) in out.iter_mut().zip(input).zip(window) {
        *o = f64::from(i as f32 * w);
    }
}

/// `FLAC__lpc_window_data_partial` and `FLAC__lpc_window_data_partial_wide`: windows
/// `2 * part_size` samples starting at `data_shift` with the first and the last `part_size`
/// values of the window, into the start of `out`, and puts one zero after them.
/// `window_data` is the routine for the sample type: [`window_data`], a faster version of
/// it, or [`window_data_wide`].
pub fn window_data_partial<T>(
    input: &[T],
    window: &[f32],
    out: &mut [f64],
    data_len: usize,
    part_size: usize,
    data_shift: usize,
    window_data: fn(&[T], &[f32], &mut [f64], usize),
) {
    if part_size + data_shift < data_len {
        // for(i = 0; i < part_size; i++) out[i] = in[data_shift+i] * window[i];
        window_data(&input[data_shift..], window, out, part_size);
        // i = flac_min(i,data_len - part_size - data_shift);
        let mut i = part_size.min(data_len - part_size - data_shift);
        // for(j = data_len - part_size; j < data_len; i++, j++) out[i] = in[data_shift+i] * window[j];
        window_data(&input[data_shift + i..], &window[data_len - part_size..data_len], &mut out[i..], part_size);
        i += part_size;
        if i < data_len {
            out[i] = 0.0;
        }
    }
}

/// `FLAC__lpc_compute_autocorrelation`, statement for statement: the reference the kernels the
/// encoder uses are checked against. `autoc[k]` becomes the sum over `i` of
/// `data[i] * data[i - k]`, for `k` below `lag`.
///
/// C has three bodies: a general one, and one each for a lag of at most 8, 12 and 16, which
/// write 8, 12 or 16 values whatever `lag` is. All of them add the same products in the same
/// order for a given lag, so they agree in the first `lag` values.
#[cfg(test)]
pub fn compute_autocorrelation(data: &[f32], lag: u32, autoc: &mut [f64]) {
    let data_len = data.len();
    let lag = lag as usize;
    if data_len < MAX_LPC_ORDER || lag > 16 {
        // this version tends to run faster because of better data locality
        // ('data_len' is usually much larger than 'lag')
        debug_assert!(lag > 0);
        debug_assert!(lag <= data_len);
        let limit = data_len - lag;
        for a in autoc[..lag].iter_mut() {
            *a = 0.0;
        }
        let mut sample = 0;
        while sample <= limit {
            let d = f64::from(data[sample]);
            for coeff in 0..lag {
                autoc[coeff] += d * f64::from(data[sample + coeff]);
            }
            sample += 1;
        }
        while sample < data_len {
            let d = f64::from(data[sample]);
            for coeff in 0..data_len - sample {
                autoc[coeff] += d * f64::from(data[sample + coeff]);
            }
            sample += 1;
        }
    } else {
        let max_lag = if lag <= 8 {
            8
        } else if lag <= 12 {
            12
        } else {
            16
        };
        // deduplication/lpc_compute_autocorrelation_intrin.c
        for a in autoc[..max_lag].iter_mut() {
            *a = 0.0;
        }
        for i in 0..max_lag {
            for j in 0..=i {
                autoc[j] += f64::from(data[i]) * f64::from(data[i - j]);
            }
        }
        for i in max_lag..data_len {
            for j in 0..max_lag {
                autoc[j] += f64::from(data[i]) * f64::from(data[i - j]);
            }
        }
    }
}

/// `sum + a * b`, for products that a double holds exactly. A fused multiply-add then gives the
/// same as the two operations, and where every processor of the target has one, it is used.
#[inline(always)]
fn add_exact_product(sum: f64, a: f64, b: f64) -> f64 {
    if cfg!(target_arch = "aarch64") {
        a.mul_add(b, sum)
    } else {
        sum + a * b
    }
}

/// The sums of the first `data.len().min(N - 1)` samples of an autocorrelation with `N`
/// running sums: `acc[k]` is the sum for lag `N - 1 - k`. What [`autocorrelation_lags`] and
/// the vector kernels start from, since a sample this early has fewer than `N - 1` before it.
#[inline(always)]
pub fn autocorrelation_head<const N: usize>(data: &[f64]) -> [f64; N] {
    let mut acc = [0.0f64; N];
    let head = data.len().min(N - 1);
    for i in 0..head {
        let d = data[i];
        for j in 0..=i {
            acc[N - 1 - j] = add_exact_product(acc[N - 1 - j], d, data[i - j]);
        }
    }
    acc
}

/// Autocorrelation with `N` running sums, one per lag, kept in registers. `data` is the
/// windowed signal: `f32` values held in `f64`, as [`window_data`] leaves them.
///
/// For each lag the products are added in the order C adds them (by increasing sample index),
/// and a product of two floats is exact in double, so the first `lag` results are bit for bit
/// those of [`compute_autocorrelation`]. Only `autoc[..lag]` is written. `lag` must not exceed
/// `N`. A signal shorter than the lag is handled (the sums for the lags it cannot reach are 0).
#[inline(always)]
fn autocorrelation_lags<const N: usize>(data: &[f64], lag: u32, autoc: &mut [f64]) {
    let lag = lag as usize;
    debug_assert!(lag <= N);
    // acc[k] is the sum for lag N-1-k, so that the inner loop reads the samples in order.
    let mut acc = autocorrelation_head::<N>(data);
    // The remaining samples i >= N-1 each use the N samples ending at i: one window of N.
    for w in data.windows(N) {
        let w: &[f64; N] = w.try_into().unwrap();
        let d = w[N - 1];
        for k in 0..N {
            acc[k] = add_exact_product(acc[k], d, w[k]);
        }
    }
    for (j, a) in autoc[..lag].iter_mut().enumerate() {
        *a = acc[N - 1 - j];
    }
}

macro_rules! autocorrelation_kernels {
    ($($name:ident = $n:literal;)*) => {
        $(
            fn $name(data: &[f64], lag: u32, autoc: &mut [f64]) {
                autocorrelation_lags::<$n>(data, lag, autoc)
            }
        )*
        /// The scalar autocorrelation kernel for an encoder whose largest lag is `max_lag`
        /// (at most 33).
        pub fn autocorrelation_kernel(max_lag: u32) -> AutocorrelationFn {
            $( if max_lag <= $n { return $name; } )*
            debug_assert!(false, "lag out of range");
            autocorrelation_lag_33
        }
    };
}

/// `(data, lag, autoc)`: fills `autoc[..lag]`. May leave the rest of `autoc` alone or not.
pub type AutocorrelationFn = fn(&[f64], u32, &mut [f64]);
/// `(a, b, lag, autoc_a, autoc_b, md5)`: two autocorrelations at once, each as an
/// [`AutocorrelationFn`] would compute it from the signal of its [`Windowed`]. The signals
/// need not have the same length.
///
/// An autocorrelation is a chain of additions each of which has to wait for the one before,
/// so a processor has time to spare while it computes one; two interleaved take less time
/// than one after the other.
///
/// The same goes for the MD5 of the audio, which is a chain of another kind (integer
/// registers, where these are floating-point ones). If `md5` holds bytes waiting to be
/// hashed, the routine may hash some of their blocks between its own steps; what it leaves
/// is for the caller. This changes neither result.
pub type AutocorrelationPairFn =
    fn(&Windowed, &Windowed, u32, &mut [f64], &mut [f64], Option<&mut super::md5::Deferred<'_>>);

/// Four signals of the same length and what to window them with, for an
/// [`AutocorrelationFourFn`].
pub struct Four<'a> {
    /// Each at least as long as the two pieces of the window together.
    pub signals: [&'a [i32]; 4],
    /// Only the first two are wanted. A kernel may do all four anyway.
    pub two: bool,
    /// The window: the first piece, and the second right after it (for a part of a block,
    /// see [`window_data_partial`]; empty for a whole one).
    pub window: [&'a [f32]; 2],
}

/// `(four, autoc, ahead, md5)`: windows four signals and computes their autocorrelations
/// side by side, each as an [`AutocorrelationFn`] would from the windowed signal. `ahead` is the
/// number of samples of this call and those to follow it, over which `md5` (as in
/// [`AutocorrelationPairFn`]) is spread.
pub type AutocorrelationFourFn =
    fn(&Four<'_>, &mut [[f64; MAX_LPC_ORDER + 1]; 4], usize, Option<&mut super::md5::Deferred<'_>>);

/// A windowed signal where the autocorrelation kernels want it in memory.
///
/// A vector kernel loads four consecutive samples at a time from every position, and a load
/// that straddles two 64-byte cache lines is slow: three in eight would. So the signal can be
/// kept twice, the first copy starting at a multiple of 64 bytes and the second ("twin") 32
/// bytes off one, and then any four samples lie within a line in one of the two. A kernel
/// that does not care reads the first copy.
pub struct Windowed {
    buffer: Vec<f64>,
    /// Where the first copy and the twin start in `buffer`.
    first: usize,
    twin: usize,
    /// The samples each copy has room for.
    capacity: usize,
    /// The samples of the signal now held.
    len: usize,
    /// The twin holds the signal too.
    twinned: bool,
}

impl Windowed {
    /// Samples to a cache line.
    const LINE: usize = 8;

    /// Room for a signal of up to `capacity` samples.
    pub fn new(capacity: usize) -> Windowed {
        let buffer = vec![0.0f64; 2 * capacity + 4 * Self::LINE];
        // The buffer is aligned for f64, so its address is a whole number of samples.
        let address = buffer.as_ptr() as usize / std::mem::size_of::<f64>();
        let first = (Self::LINE - address % Self::LINE) % Self::LINE;
        let twin = first + capacity.next_multiple_of(Self::LINE) + Self::LINE / 2;
        debug_assert!(twin + capacity <= buffer.len());
        Windowed { buffer, first, twin, capacity, len: 0, twinned: false }
    }

    /// Replaces the signal: `window` is given room for [`capacity`](Self::new) samples, puts
    /// the signal at the start of it and returns its length. With `twin` the second copy is
    /// made as well.
    pub fn fill(&mut self, twin: bool, window: impl FnOnce(&mut [f64]) -> usize) {
        let len = window(&mut self.buffer[self.first..self.first + self.capacity]);
        assert!(len <= self.capacity);
        self.len = len;
        self.twinned = twin;
        if twin {
            self.buffer.copy_within(self.first..self.first + len, self.twin);
        }
    }

    /// The signal.
    pub fn signal(&self) -> &[f64] {
        &self.buffer[self.first..self.first + self.len]
    }

    /// The same samples again, 32 bytes off a cache line where [`signal`](Self::signal) is
    /// on one, if [`fill`](Self::fill) was asked for them.
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    pub fn twin(&self) -> Option<&[f64]> {
        self.twinned.then(|| &self.buffer[self.twin..self.twin + self.len])
    }
}

autocorrelation_kernels! {
    autocorrelation_lag_4 = 4;
    autocorrelation_lag_8 = 8;
    autocorrelation_lag_10 = 10;
    autocorrelation_lag_12 = 12;
    autocorrelation_lag_14 = 14;
    autocorrelation_lag_16 = 16;
    autocorrelation_lag_20 = 20;
    autocorrelation_lag_24 = 24;
    autocorrelation_lag_28 = 28;
    autocorrelation_lag_33 = 33;
}

/// `FLAC__lpc_compute_lp_coefficients`: the Levinson-Durbin recursion. From `autoc[0..=max_order]`
/// it computes the predictor coefficients of every order from 1 to `max_order` (row `i` of
/// `lp_coeff` holds order `i + 1`) and the prediction error of each. If the error reaches zero,
/// `max_order` is lowered to the order where it did.
pub fn compute_lp_coefficients(
    autoc: &[f64],
    max_order: &mut u32,
    lp_coeff: &mut [[f32; MAX_LPC_ORDER]],
    error: &mut [f64; MAX_LPC_ORDER],
) {
    let mut lpc = [0.0f64; MAX_LPC_ORDER];
    debug_assert!(0 < *max_order);
    debug_assert!(*max_order as usize <= MAX_LPC_ORDER);
    debug_assert!(autoc[0] != 0.0);

    let mut err = autoc[0];

    for i in 0..*max_order as usize {
        // Sum up this iteration's reflection coefficient.
        let mut r = -autoc[i + 1];
        for j in 0..i {
            r -= lpc[j] * autoc[i - j];
        }
        r /= err;

        // Update LPC coefficients and total error.
        lpc[i] = r;
        let mut j = 0;
        while j < (i >> 1) {
            let tmp = lpc[j];
            lpc[j] += r * lpc[i - 1 - j];
            lpc[i - 1 - j] += r * tmp;
            j += 1;
        }
        if i & 1 != 0 {
            lpc[j] += lpc[j] * r;
        }

        err *= 1.0 - r * r;

        // save this order
        for j in 0..=i {
            lp_coeff[i][j] = (-lpc[j]) as f32; // negate FIR filter coeff to get predictor coeff
        }
        error[i] = err;

        // see SF bug https://sourceforge.net/p/flac/bugs/234/
        if err == 0.0 {
            *max_order = i as u32 + 1;
            return;
        }
    }
}

/// `(autoc, max_order, lpc, error)`: see [`compute_lp_coefficients_of_four`].
pub type CoefficientsFourFn =
    fn(&[[f64; MAX_LPC_ORDER + 1]; 4], usize, &mut [[[f64; 4]; MAX_LPC_ORDER]; MAX_LPC_ORDER], &mut [[f64; 4]; MAX_LPC_ORDER]) -> bool;

/// [`compute_lp_coefficients`] for four signals side by side: a vector takes the place of each
/// number, and every operation is the same. Row `i` of `lpc` is left as the filter of order
/// `i + 1`, before C negates it and makes it a float. False if one of the four would have
/// stopped early (or not have started): those are for the plain routine.
#[inline(always)]
pub fn compute_lp_coefficients_of_four(
    autoc: &[[f64; MAX_LPC_ORDER + 1]; 4],
    max_order: usize,
    lpc: &mut [[[f64; 4]; MAX_LPC_ORDER]; MAX_LPC_ORDER],
    error: &mut [[f64; 4]; MAX_LPC_ORDER],
) -> bool {
    // `$x` for each of the four, as one vector operation. (A macro, not a closure: see CLAUDE.md.)
    macro_rules! four {
        ($l:ident => $x:expr) => {
            [{ let $l = 0; $x }, { let $l = 1; $x }, { let $l = 2; $x }, { let $l = 3; $x }]
        };
    }
    let max_order = max_order.min(MAX_LPC_ORDER);
    let mut sums = [[0.0f64; 4]; MAX_LPC_ORDER + 1];
    for (k, sum) in sums[..=max_order].iter_mut().enumerate() {
        *sum = four!(l => autoc[l][k]);
    }
    let mut err = sums[0];
    let mut now = [[0.0f64; 4]; MAX_LPC_ORDER];
    let mut ok = err.iter().all(|&e| e != 0.0);
    for i in 0..max_order {
        let next = sums[i + 1];
        let mut r = four!(l => -next[l]);
        for (a, b) in now[..i].iter().zip(sums[1..=i].iter().rev()) {
            r = four!(l => r[l] - a[l] * b[l]);
        }
        r = four!(l => r[l] / err[l]);
        now[i] = r;
        let half = i >> 1;
        for j in 0..half {
            let (a, b) = (now[j], now[i - 1 - j]);
            now[j] = four!(l => a[l] + r[l] * b[l]);
            now[i - 1 - j] = four!(l => b[l] + r[l] * a[l]);
        }
        if i & 1 != 0 {
            let a = now[half];
            now[half] = four!(l => a[l] + a[l] * r[l]);
        }
        err = four!(l => err[l] * (1.0 - r[l] * r[l]));
        for (kept, x) in lpc[i][..=i].iter_mut().zip(&now) {
            *kept = *x;
        }
        error[i] = err;
        ok &= err[0] != 0.0 && err[1] != 0.0 && err[2] != 0.0 && err[3] != 0.0;
    }
    ok
}

/// `FLAC__lpc_quantize_coefficients`: turns the float coefficients of one order into integers
/// of `precision` bits and the shift that goes with them. Returns 0 on success, 1 when the
/// coefficients are too large to represent, 2 when they are all zero.
pub fn quantize_coefficients(
    lp_coeff: &[f32; MAX_LPC_ORDER],
    order: u32,
    mut precision: u32,
    qlp_coeff: &mut [i32; MAX_LPC_ORDER],
    shift: &mut i32,
) -> i32 {
    let order = order as usize;
    debug_assert!(precision > 0);

    // drop one bit for the sign; from here on out we consider only |lp_coeff[i]|
    precision -= 1;
    let mut qmax: i32 = 1 << precision;
    let qmin: i32 = -qmax;
    qmax -= 1;

    // calc cmax = max( |lp_coeff[i]| )
    let mut cmax = 0.0f64;
    for &c in &lp_coeff[..order] {
        let d = f64::from(c).abs();
        if d > cmax {
            cmax = d;
        }
    }

    if cmax <= 0.0 {
        // => coefficients are all 0, which means our constant-detect didn't work
        return 2;
    } else {
        let max_shiftlimit: i32 = (1 << (QLP_SHIFT_LEN - 1)) - 1;
        let min_shiftlimit: i32 = -max_shiftlimit - 1;

        let mut log2cmax = frexp_exponent(cmax);
        log2cmax -= 1;
        *shift = precision as i32 - log2cmax - 1;

        if *shift > max_shiftlimit {
            *shift = max_shiftlimit;
        } else if *shift < min_shiftlimit {
            return 1;
        }
    }

    if *shift >= 0 {
        let mut error = 0.0f64;
        for i in 0..order {
            // error += lp_coeff[i] * (1 << *shift);    (a float product, added in double)
            error += f64::from(lp_coeff[i] * (1i32 << *shift) as f32);
            // q = lround(error);                       (long narrowed to FLAC__int32)
            let mut q = lround(error) as i32;
            if q > qmax {
                q = qmax;
            } else if q < qmin {
                q = qmin;
            }
            error -= f64::from(q);
            qlp_coeff[i] = q;
        }
    } else {
        // negative shift is very rare but due to design flaw, negative shift is
        // not allowed in the decoder, so it must be handled specially by scaling
        // down coeffs
        let nshift = -*shift;
        let mut error = 0.0f64;
        for i in 0..order {
            // error += lp_coeff[i] / (1 << nshift);
            error += f64::from(lp_coeff[i] / (1i32 << nshift) as f32);
            let mut q = lround(error) as i32;
            if q > qmax {
                q = qmax;
            } else if q < qmin {
                q = qmin;
            }
            error -= f64::from(q);
            qlp_coeff[i] = q;
        }
        *shift = 0;
    }

    0
}

/// `(signal, at, data_len, qlp_coeff, order, lp_quantization, residual, forms)`: see
/// [`compute_residual_from_qlp_coefficients`].
pub type ResidualFn = fn(&[i32], usize, u32, &[i32; MAX_LPC_ORDER], u32, i32, &mut [i32], &mut SignalForms);
/// As [`ResidualFn`], for [`compute_residual_from_qlp_coefficients_limit_residual`]: false if
/// a residual does not fit.
pub type LimitResidualFn =
    fn(&[i32], usize, u32, &[i32; MAX_LPC_ORDER], u32, i32, &mut [i32], &mut SignalForms) -> bool;

/// Whether one of the [`SignalForms`] has been made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub enum FormState {
    /// Not asked for yet.
    #[default]
    NotMade,
    Made,
    /// The samples do not allow it.
    Impossible,
}

/// Other layouts of a channel's samples, which the vector residual kernels read instead of the
/// samples themselves. The encoder tries several predictors on the same samples, so a layout
/// is made once, when a kernel first wants it, and kept until the encoder moves on to other
/// samples and calls [`reset`](SignalForms::reset). The portable kernels use none of this.
///
/// A "pair" is two neighbouring samples, each cut to 16 bits, in one `i32`: sample `m` in the
/// low half and sample `m + 1` in the high half.
#[derive(Default)]
#[allow(dead_code)] // each processor uses its own
pub struct SignalForms {
    /// How many samples, from the start of the signal buffer, the layouts cover.
    pub len: usize,
    /// State of `pairs`: possible when every sample fits in 16 bits.
    pub narrow: FormState,
    /// State of `pairs_high` and `pairs_low`.
    pub split: FormState,
    /// With `split` made: every sample `v` has `v ^ (v >> 31)` below 2 to this power.
    pub magnitude_bits: u32,
    /// Pairs of the samples.
    pub pairs: Vec<i32>,
    /// The samples themselves in 16 bits: what NEON takes, with the state of `pairs`.
    pub halves: Vec<i16>,
    /// Pairs of the samples shifted right by [`SPLIT_BITS`](Self::SPLIT_BITS).
    pub pairs_high: Vec<i32>,
    /// Pairs of the low [`SPLIT_BITS`](Self::SPLIT_BITS) bits of the samples.
    pub pairs_low: Vec<i32>,
}

impl SignalForms {
    /// Where a sample is cut in two for `pairs_high` and `pairs_low`.
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    pub const SPLIT_BITS: u32 = 12;

    /// Forgets the layouts: the samples have changed. The buffers keep their size.
    pub fn reset(&mut self) {
        self.len = 0;
        self.narrow = FormState::NotMade;
        self.split = FormState::NotMade;
    }
}

#[inline(always)]
fn residual_order<const ORDER: usize>(data: &[i32], qlp_coeff: &[i32; MAX_LPC_ORDER], shift: u32, residual: &mut [i32]) {
    let c: [i32; ORDER] = qlp_coeff[..ORDER].try_into().unwrap();
    for (r, w) in residual.iter_mut().zip(data.windows(ORDER + 1)) {
        let mut sum = 0i32;
        for j in 0..ORDER {
            // sum += qlp_coeff[j] * data[i-j-1];
            sum = sum.wrapping_add(c[j].wrapping_mul(w[ORDER - 1 - j]));
        }
        // residual[i] = data[i] - (sum >> lp_quantization);
        *r = w[ORDER].wrapping_sub(sum >> shift);
    }
}

/// Samples predicted at a time by the 64-bit residual functions.
const WIDE_CHUNK: usize = 256;

/// 1.5 * 2^52. Adding it to a double of magnitude below 2^51 gives a number between 2^52 and
/// 2^53, where doubles are exactly the integers: the sum is the value rounded to an integer,
/// and the low bits of its representation are that integer in two's complement.
const ROUND_MAGIC: f64 = 6_755_399_441_055_744.0;

/// True if the residual for these coefficients can be computed exactly in double precision
/// whatever the 32-bit samples are: the sum of |coefficient| * 2^31 stays below 2^50, so every
/// product, partial sum and intermediate value in [`residual_in_double`] is exact and below
/// 2^51 in magnitude. Quantised coefficients have at most 15 bits, so this holds for the
/// encoder's predictors (short of an order 32 predictor with every coefficient at its limit).
#[inline(always)]
fn exact_in_double<const ORDER: usize>(c: &[i32; ORDER]) -> bool {
    c.iter().map(|&q| u64::from(q.unsigned_abs())).sum::<u64>() < (1u64 << 19)
}

/// `data[i] - (sum(qlp_coeff[j] * data[i-j-1]) >> lp_quantization)` as an exact integer in a
/// double. `window` is the `ORDER` samples before sample `i`, oldest first, then sample `i`;
/// `scale` is 2^-lp_quantization.
///
/// This is integer arithmetic carried out in doubles, on values doubles hold exactly (see
/// [`exact_in_double`]), so the result does not depend on the order of the additions or on how
/// the processor rounds. Doubles are used because processors multiply them two or more at a
/// time, which most cannot do with 64-bit integers.
#[inline(always)]
fn residual_in_double<const ORDER: usize>(c: &[f64; ORDER], window: &[f64], scale: f64) -> f64 {
    let (mut even, mut odd) = (0.0f64, 0.0f64);
    let mut j = 0;
    while j + 1 < ORDER {
        even = add_exact_product(even, c[j], window[ORDER - 1 - j]);
        odd = add_exact_product(odd, c[j + 1], window[ORDER - 2 - j]);
        j += 2;
    }
    if j < ORDER {
        even = add_exact_product(even, c[j], window[ORDER - 1 - j]);
    }
    // sum >> lp_quantization is floor(sum / 2^lp_quantization): scale (exact), round to an
    // integer, and step down if that rounded up.
    let scaled = (even + odd) * scale;
    let rounded = (scaled + ROUND_MAGIC) - ROUND_MAGIC;
    let floor = if rounded > scaled { rounded - 1.0 } else { rounded };
    window[ORDER] - floor
}

/// An integer held in a double, of magnitude below 2^51, as C's cast to `FLAC__int32` gives it:
/// its low 32 bits.
#[inline(always)]
fn double_to_i32_wrapping(v: f64) -> i32 {
    (v + ROUND_MAGIC).to_bits() as u32 as i32
}

#[inline(always)]
fn residual_order_wide<const ORDER: usize>(
    data: &[i32],
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    shift: u32,
    residual: &mut [i32],
) {
    let c: [i32; ORDER] = qlp_coeff[..ORDER].try_into().unwrap();
    if exact_in_double(&c) {
        let c = c.map(f64::from);
        let scale = 1.0 / (1u64 << shift) as f64;
        let mut wide = [0.0f64; WIDE_CHUNK + MAX_LPC_ORDER];
        let mut start = 0;
        for chunk in residual.chunks_mut(WIDE_CHUNK) {
            let wide = &mut wide[..chunk.len() + ORDER];
            for (w, &x) in wide.iter_mut().zip(&data[start..]) {
                *w = f64::from(x);
            }
            for (r, w) in chunk.iter_mut().zip(wide.windows(ORDER + 1)) {
                // residual[i] = data[i] - (sum >> lp_quantization);    (in 64 bits, then truncated)
                *r = double_to_i32_wrapping(residual_in_double(&c, w, scale));
            }
            start += chunk.len();
        }
    } else {
        for (r, w) in residual.iter_mut().zip(data.windows(ORDER + 1)) {
            let mut sum = 0i64;
            for j in 0..ORDER {
                // sum += qlp_coeff[j] * (FLAC__int64)data[i-j-1];
                sum = sum.wrapping_add(i64::from(c[j]).wrapping_mul(i64::from(w[ORDER - 1 - j])));
            }
            *r = i64::from(w[ORDER]).wrapping_sub(sum >> shift) as i32;
        }
    }
}

/// Calls `$f::<ORDER>` for the run-time `$order`; `$otherwise` is the value for an order out
/// of range, which the callers never pass.
macro_rules! by_order {
    ($f:ident, $order:expr, $otherwise:expr, $($arg:expr),*) => {
        match $order {
            1 => $f::<1>($($arg),*),
            2 => $f::<2>($($arg),*),
            3 => $f::<3>($($arg),*),
            4 => $f::<4>($($arg),*),
            5 => $f::<5>($($arg),*),
            6 => $f::<6>($($arg),*),
            7 => $f::<7>($($arg),*),
            8 => $f::<8>($($arg),*),
            9 => $f::<9>($($arg),*),
            10 => $f::<10>($($arg),*),
            11 => $f::<11>($($arg),*),
            12 => $f::<12>($($arg),*),
            13 => $f::<13>($($arg),*),
            14 => $f::<14>($($arg),*),
            15 => $f::<15>($($arg),*),
            16 => $f::<16>($($arg),*),
            17 => $f::<17>($($arg),*),
            18 => $f::<18>($($arg),*),
            19 => $f::<19>($($arg),*),
            20 => $f::<20>($($arg),*),
            21 => $f::<21>($($arg),*),
            22 => $f::<22>($($arg),*),
            23 => $f::<23>($($arg),*),
            24 => $f::<24>($($arg),*),
            25 => $f::<25>($($arg),*),
            26 => $f::<26>($($arg),*),
            27 => $f::<27>($($arg),*),
            28 => $f::<28>($($arg),*),
            29 => $f::<29>($($arg),*),
            30 => $f::<30>($($arg),*),
            31 => $f::<31>($($arg),*),
            32 => $f::<32>($($arg),*),
            _ => {
                debug_assert!(false, "LPC order out of range");
                $otherwise
            }
        }
    };
}

/// `FLAC__lpc_compute_residual_from_qlp_coefficients`: the residual of the predictor
/// `qlp_coeff[..order]` over `signal[at..at + data_len]`, with the prediction summed in
/// wrapping 32-bit arithmetic. For when the sum is known to fit.
pub fn compute_residual_from_qlp_coefficients(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    _forms: &mut SignalForms,
) {
    compute_residual_from_qlp_coefficients_inline(signal, at, data_len, qlp_coeff, order, lp_quantization, residual)
}

/// The body of [`compute_residual_from_qlp_coefficients`], for the copies compiled for newer
/// processors.
#[inline(always)]
pub fn compute_residual_from_qlp_coefficients_inline(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
) {
    let order = order as usize;
    let n = data_len as usize;
    let data = &signal[at - order..at + n];
    let residual = &mut residual[..n];
    let shift = lp_quantization as u32;
    by_order!(residual_order, order, (), data, qlp_coeff, shift, residual)
}

/// `FLAC__lpc_compute_residual_from_qlp_coefficients_wide`: as
/// [`compute_residual_from_qlp_coefficients`] with the prediction summed in 64 bits.
pub fn compute_residual_from_qlp_coefficients_wide(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    _forms: &mut SignalForms,
) {
    compute_residual_from_qlp_coefficients_wide_inline(signal, at, data_len, qlp_coeff, order, lp_quantization, residual)
}

/// The body of [`compute_residual_from_qlp_coefficients_wide`], for the copies compiled for
/// newer processors.
#[inline(always)]
pub fn compute_residual_from_qlp_coefficients_wide_inline(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
) {
    let order = order as usize;
    let n = data_len as usize;
    let data = &signal[at - order..at + n];
    let residual = &mut residual[..n];
    let shift = lp_quantization as u32;
    by_order!(residual_order_wide, order, (), data, qlp_coeff, shift, residual)
}

/// The body of [`compute_residual_from_qlp_coefficients_limit_residual`] for one order.
///
/// C tests each residual as it is made and returns at the first that does not fit. Here a run
/// of residuals is computed without a branch and tested together, which is much faster; the
/// answer is the same, and what is left in `residual` after a failure is not used by anyone.
#[inline(always)]
fn residual_order_limit<const ORDER: usize>(
    data: &[i32],
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    shift: u32,
    residual: &mut [i32],
) -> bool {
    let c: [i32; ORDER] = qlp_coeff[..ORDER].try_into().unwrap();
    let in_double = exact_in_double(&c);
    let cd = c.map(f64::from);
    let scale = 1.0 / (1u64 << shift) as f64;
    let mut wide = [0.0f64; WIDE_CHUNK + MAX_LPC_ORDER];
    let mut start = 0;
    for chunk in residual.chunks_mut(WIDE_CHUNK) {
        let history = &data[start..start + chunk.len() + ORDER];
        let mut out_of_range = false;
        // residual_to_check = data[i] - (sum >> lp_quantization);
        // residual must not be INT32_MIN because abs(INT32_MIN) is undefined
        // if(residual_to_check <= INT32_MIN || residual_to_check > INT32_MAX) return false;
        if in_double {
            let wide = &mut wide[..history.len()];
            for (w, &x) in wide.iter_mut().zip(history) {
                *w = f64::from(x);
            }
            for (r, w) in chunk.iter_mut().zip(wide.windows(ORDER + 1)) {
                let residual_to_check = residual_in_double(&cd, w, scale);
                out_of_range |= residual_to_check <= -2_147_483_648.0 || residual_to_check > 2_147_483_647.0;
                *r = double_to_i32_wrapping(residual_to_check);
            }
        } else {
            for (r, w) in chunk.iter_mut().zip(history.windows(ORDER + 1)) {
                let mut sum = 0i64;
                for j in 0..ORDER {
                    // sum += qlp_coeff[j] * (FLAC__int64)data[i-j-1];
                    sum = sum.wrapping_add(i64::from(c[j]).wrapping_mul(i64::from(w[ORDER - 1 - j])));
                }
                let residual_to_check = i64::from(w[ORDER]).wrapping_sub(sum >> shift);
                let narrow = residual_to_check as i32;
                out_of_range |= i64::from(narrow) != residual_to_check || narrow == i32::MIN;
                *r = narrow;
            }
        }
        if out_of_range {
            return false;
        }
        start += chunk.len();
    }
    true
}

/// `FLAC__lpc_compute_residual_from_qlp_coefficients_limit_residual`: for when a residual may
/// not fit in 32 bits. Returns false if one does not (or is `INT32_MIN`).
pub fn compute_residual_from_qlp_coefficients_limit_residual(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    _forms: &mut SignalForms,
) -> bool {
    compute_residual_from_qlp_coefficients_limit_residual_inline(
        signal,
        at,
        data_len,
        qlp_coeff,
        order,
        lp_quantization,
        residual,
    )
}

/// The body of [`compute_residual_from_qlp_coefficients_limit_residual`], for the copies
/// compiled for newer processors.
#[inline(always)]
pub fn compute_residual_from_qlp_coefficients_limit_residual_inline(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
) -> bool {
    let order = order as usize;
    let n = data_len as usize;
    let data = &signal[at - order..at + n];
    let residual = &mut residual[..n];
    let shift = lp_quantization as u32;
    by_order!(residual_order_limit, order, false, data, qlp_coeff, shift, residual)
}

/// `FLAC__lpc_compute_residual_from_qlp_coefficients_limit_residual_33bit`: as
/// [`compute_residual_from_qlp_coefficients_limit_residual`] for 33-bit samples.
pub fn compute_residual_from_qlp_coefficients_limit_residual_33bit(
    signal: &[i64],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
) -> bool {
    let order = order as usize;
    let n = data_len as usize;
    let data = &signal[at - order..at + n];
    let c = &qlp_coeff[..order];
    let shift = lp_quantization as u32;
    for (r, w) in residual[..n].iter_mut().zip(data.windows(order + 1)) {
        let mut sum = 0i64;
        for (j, &q) in c.iter().enumerate() {
            sum = sum.wrapping_add(i64::from(q).wrapping_mul(w[order - 1 - j]));
        }
        let residual_to_check = w[order].wrapping_sub(sum >> shift);
        if residual_to_check <= i64::from(i32::MIN) || residual_to_check > i64::from(i32::MAX) {
            return false;
        }
        *r = residual_to_check as i32;
    }
    true
}

/// `FLAC__lpc_max_prediction_value_before_shift`
pub fn max_prediction_value_before_shift(subframe_bps: u32, qlp_coeff: &[i32; MAX_LPC_ORDER], order: u32) -> u64 {
    let max_abs_sample_value = 1u64 << (subframe_bps - 1);
    let mut abs_sum_of_qlp_coeff = 0u32;
    for &q in &qlp_coeff[..order as usize] {
        abs_sum_of_qlp_coeff = abs_sum_of_qlp_coeff.wrapping_add(q.wrapping_abs() as u32);
    }
    max_abs_sample_value.wrapping_mul(u64::from(abs_sum_of_qlp_coeff))
}

/// `FLAC__lpc_max_prediction_before_shift_bps`: the bits needed for the prediction sum of this
/// predictor on samples of `subframe_bps` bits.
pub fn max_prediction_before_shift_bps(subframe_bps: u32, qlp_coeff: &[i32; MAX_LPC_ORDER], order: u32) -> u32 {
    // This used to be subframe_bps + qlp_coeff_precision + FLAC__bitmath_ilog2(order)
    // but that treats both the samples as well as the predictor as unknown. The
    // predictor is known however, so taking the log2 of the sum of the absolute values
    // of all coefficients is a more accurate representation of the predictor
    bitmath::silog2(max_prediction_value_before_shift(subframe_bps, qlp_coeff, order) as i64)
}

/// `FLAC__lpc_max_residual_bps`: the bits needed for the residual of this predictor.
pub fn max_residual_bps(subframe_bps: u32, qlp_coeff: &[i32; MAX_LPC_ORDER], order: u32, lp_quantization: i32) -> u32 {
    let max_abs_sample_value = 1u64 << (subframe_bps - 1);
    // -1 * ((-1 * (FLAC__int64)FLAC__lpc_max_prediction_value_before_shift(...)) >> lp_quantization)
    let before = max_prediction_value_before_shift(subframe_bps, qlp_coeff, order) as i64;
    let max_prediction_value_after_shift = (before.wrapping_neg() >> lp_quantization).wrapping_neg() as u64;
    let max_residual_value = max_abs_sample_value.wrapping_add(max_prediction_value_after_shift);
    bitmath::silog2(max_residual_value as i64)
}

/// `FLAC__lpc_compute_expected_bits_per_residual_sample`
pub fn compute_expected_bits_per_residual_sample(lpc_error: f64, total_samples: u32) -> f64 {
    debug_assert!(total_samples > 0);
    let error_scale = 0.5 / f64::from(total_samples);
    compute_expected_bits_per_residual_sample_with_error_scale(lpc_error, error_scale)
}

/// `FLAC__lpc_compute_expected_bits_per_residual_sample_with_error_scale`
pub fn compute_expected_bits_per_residual_sample_with_error_scale(lpc_error: f64, error_scale: f64) -> f64 {
    if lpc_error > 0.0 {
        // double bps = (double)0.5 * log(error_scale * lpc_error) / M_LN2;
        let bps = 0.5f64 * (error_scale * lpc_error).ln() / LN_2;
        if bps >= 0.0 {
            bps
        } else {
            0.0
        }
    } else if lpc_error < 0.0 {
        // error should not be negative but can happen due to inadequate floating-point resolution
        1e32
    } else {
        0.0
    }
}

/// `FLAC__lpc_compute_best_order`: the order whose estimated size, residual plus the
/// `overhead_bits_per_order` each order costs in the subframe header, is smallest. The first
/// of equals wins.
pub fn compute_best_order(
    lpc_error: &[f64; MAX_LPC_ORDER],
    max_order: u32,
    total_samples: u32,
    overhead_bits_per_order: u32,
) -> u32 {
    debug_assert!(max_order > 0);
    debug_assert!(total_samples > 0);

    let error_scale = 0.5 / f64::from(total_samples);

    let mut best_index = 0u32;
    // best_bits = (uint32_t)(-1);
    let mut best_bits = f64::from(u32::MAX);

    let mut order = 1u32;
    for indx in 0..max_order {
        // bits = ...with_error_scale(lpc_error[indx], error_scale) * (double)(total_samples - order) + (double)(order * overhead_bits_per_order);
        let bits = compute_expected_bits_per_residual_sample_with_error_scale(lpc_error[indx as usize], error_scale)
            * f64::from(total_samples.wrapping_sub(order))
            + f64::from(order.wrapping_mul(overhead_bits_per_order));
        if bits < best_bits {
            best_index = indx;
            best_bits = bits;
        }
        order += 1;
    }

    best_index + 1 // +1 since indx of lpc_error[] is order-1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    fn noise(n: usize, bits: u32, seed: u64) -> Vec<i32> {
        let mut s = seed | 1;
        (0..n).map(|_| (rng(&mut s) as i32) >> (32 - bits)).collect()
    }

    #[test]
    fn bitmath_examples() {
        use bitmath::*;
        assert_eq!([ilog2(1), ilog2(2), ilog2(3), ilog2(4), ilog2(7), ilog2(8), ilog2(18)], [0, 1, 1, 2, 2, 3, 4]);
        assert_eq!(ilog2(u32::MAX), 31);
        assert_eq!(ilog2_wide(1 << 40), 40);
        let cases = [(-10, 5), (-9, 5), (-8, 4), (-5, 4), (-4, 3), (-3, 3), (-2, 2), (-1, 2), (0, 0), (1, 2), (2, 3), (3, 3), (4, 4), (7, 4), (8, 5), (10, 5)];
        for (v, want) in cases {
            assert_eq!(silog2(v), want, "silog2({v})");
        }
        assert_eq!(silog2(i64::MIN), 64);
        assert_eq!(silog2(i64::MAX), 64);
    }

    #[test]
    fn c_math_helpers() {
        assert_eq!(lround(0.5), 1);
        assert_eq!(lround(-0.5), -1);
        assert_eq!(lround(1.4999), 1);
        assert_eq!(lround(2.5), 3);
        assert_eq!(lround(-2.5), -3);
        assert_eq!(lround(0.49999999999999994), 0);
        assert_eq!(lround(f64::NAN), i64::MIN);
        assert_eq!(lround(f64::INFINITY), i64::MIN);
        assert_eq!(lround(1e30), i64::MIN);
        assert_eq!(lround(-9_223_372_036_854_775_808.0), i64::MIN);
        // narrowed to FLAC__int32 as the C code does
        assert_eq!(lround(f64::NAN) as i32, 0);
        assert_eq!(lround(4_294_967_297.0) as i32, 1);

        assert_eq!(frexp_exponent(1.0), 1);
        assert_eq!(frexp_exponent(0.5), 0);
        assert_eq!(frexp_exponent(0.75), 0);
        assert_eq!(frexp_exponent(8.0), 4);
        assert_eq!(frexp_exponent(7.999), 3);
        assert_eq!(frexp_exponent(0.0), 0);
        assert_eq!(frexp_exponent(f64::INFINITY), 0);
        assert_eq!(frexp_exponent(f64::NAN), 0);
        assert_eq!(frexp_exponent(f64::MIN_POSITIVE), -1021);
        assert_eq!(frexp_exponent(f64::from_bits(1)), -1073);
        assert_eq!(frexp_exponent(f64::MAX), 1024);
    }

    /// Windowed test data: noise under a raised cosine, as `f32` and as the same values in `f64`.
    fn windowed(len: usize, seed: &mut u64) -> (Vec<f32>, Vec<f64>) {
        let data: Vec<f32> = (0..len)
            .map(|i| {
                let s = (rng(seed) as i32 >> 14) as f32;
                s * (0.5 - 0.5 * (i as f32 * 0.01).cos())
            })
            .collect();
        let wide = data.iter().map(|&v| f64::from(v)).collect();
        (data, wide)
    }

    #[test]
    fn autocorrelation_kernels_match_the_c_shapes() {
        let mut seed = 77u64;
        for &len in &[1usize, 2, 5, 16, 31, 32, 33, 40, 100, 1000, 4097] {
            let (data, wide) = windowed(len, &mut seed);
            for lag in 1..=33u32.min(len as u32) {
                let mut want = [f64::NAN; 33];
                compute_autocorrelation(&data, lag, &mut want);
                for max_lag in [lag, 8, 12, 16, 33] {
                    if max_lag < lag {
                        continue;
                    }
                    let kernel = autocorrelation_kernel(max_lag);
                    let mut got = [f64::NAN; 33];
                    kernel(&wide, lag, &mut got);
                    for k in 0..lag as usize {
                        assert_eq!(got[k].to_bits(), want[k].to_bits(), "len {len} lag {lag} kernel for {max_lag} at {k}");
                    }
                }
            }
        }
    }

    #[test]
    fn autocorrelation_of_a_known_signal() {
        let data = [1.0f32, 2.0, 3.0, 4.0];
        let mut autoc = [0.0f64; 4];
        compute_autocorrelation(&data, 4, &mut autoc);
        assert_eq!(autoc, [30.0, 20.0, 11.0, 4.0]);
        autocorrelation_kernel(4)(&[1.0, 2.0, 3.0, 4.0], 4, &mut autoc);
        assert_eq!(autoc, [30.0, 20.0, 11.0, 4.0]);
        // a signal shorter than the kernel's lags
        let mut autoc = [f64::NAN; 33];
        autocorrelation_kernel(33)(&[1.0, 2.0, 3.0, 4.0], 4, &mut autoc);
        assert_eq!(autoc[..4], [30.0, 20.0, 11.0, 4.0]);
    }

    #[test]
    fn windowed_signals_are_where_they_should_be() {
        for capacity in [0usize, 1, 7, 8, 9, 100, 4096, 4097] {
            let mut windowed = Windowed::new(capacity);
            for (len, twin) in [(capacity, true), (capacity / 2, true), (capacity, false), (0, true)] {
                windowed.fill(twin, |out| {
                    assert_eq!(out.len(), capacity);
                    for (i, o) in out[..len].iter_mut().enumerate() {
                        *o = (i + len) as f64;
                    }
                    len
                });
                let signal = windowed.signal();
                assert_eq!(signal.len(), len);
                assert!(signal.iter().enumerate().all(|(i, &v)| v == (i + len) as f64));
                assert_eq!(signal.as_ptr() as usize % 64, 0, "capacity {capacity}");
                match windowed.twin() {
                    Some(copy) => {
                        assert!(twin);
                        assert_eq!(copy, signal);
                        assert_eq!(copy.as_ptr() as usize % 64, 32, "capacity {capacity}");
                    }
                    None => assert!(!twin),
                }
            }
        }
    }

    #[test]
    fn windowing_is_a_float_product() {
        // the product is rounded to f32 before it is widened: 16777217 * 1 is not representable
        let input = [16_777_217, -3, i32::MIN, i32::MAX];
        let window = [1.0f32, 0.1, 0.999_999_94, 0.5];
        let mut out = [0.0f64; 4];
        window_data(&input, &window, &mut out, 4);
        for i in 0..4 {
            assert_eq!(out[i].to_bits(), f64::from(input[i] as f32 * window[i]).to_bits(), "{i}");
        }
        assert_eq!(out[0], 16_777_216.0);
        let input64: Vec<i64> = input.iter().map(|&v| i64::from(v)).collect();
        let mut out64 = [0.0f64; 4];
        window_data_wide(&input64, &window, &mut out64, 4);
        assert_eq!(out, out64);
    }

    #[test]
    fn partial_window() {
        let input: Vec<i32> = (1..=20).collect();
        let window: Vec<f32> = (0..20).map(|i| i as f32 * 0.5).collect();
        let mut out = vec![-1.0f64; 20];
        // blocksize 20, parts of 10 samples (two halves of 5), second part
        window_data_partial(&input, &window, &mut out, 20, 5, 10, window_data);
        let want: Vec<f64> = (0..5)
            .map(|i| f64::from(input[10 + i] as f32 * window[i]))
            .chain((0..5).map(|i| f64::from(input[15 + i] as f32 * window[15 + i])))
            .collect();
        assert_eq!(&out[..10], &want[..]);
        assert_eq!(out[10], 0.0);
        assert_eq!(out[11], -1.0);

        let input64: Vec<i64> = input.iter().map(|&v| i64::from(v)).collect();
        let mut out64 = vec![-1.0f64; 20];
        window_data_partial(&input64, &window, &mut out64, 20, 5, 10, window_data_wide);
        assert_eq!(out64, out);

        // nothing is written when the part does not fit
        let mut untouched = vec![-1.0f64; 20];
        window_data_partial(&input, &window, &mut untouched, 20, 10, 10, window_data);
        assert!(untouched.iter().all(|&v| v == -1.0));
    }

    #[test]
    fn levinson_durbin_solves_a_first_order_process() {
        // autoc of x[n] = 0.5 x[n-1] + e[n]: r[k] = 0.5^k
        let autoc = [1.0f64, 0.5, 0.25, 0.125, 0.0625];
        let mut lp = vec![[0f32; MAX_LPC_ORDER]; MAX_LPC_ORDER];
        let mut error = [0f64; MAX_LPC_ORDER];
        let mut max_order = 4u32;
        compute_lp_coefficients(&autoc, &mut max_order, &mut lp, &mut error);
        assert_eq!(max_order, 4);
        assert_eq!(lp[0][0], 0.5);
        assert_eq!(&lp[3][..4], &[0.5, 0.0, 0.0, 0.0]);
        assert_eq!(error[0], 0.75);
        assert_eq!(compute_best_order(&error, 4, 4096, 16 + 12), 1);

        // a perfectly predictable signal stops the recursion
        let autoc = [1.0f64, 1.0, 1.0, 1.0];
        let mut max_order = 3u32;
        compute_lp_coefficients(&autoc, &mut max_order, &mut lp, &mut error);
        assert_eq!(max_order, 1);
        assert_eq!(error[0], 0.0);
    }

    #[test]
    fn quantisation() {
        let mut lp = [0f32; MAX_LPC_ORDER];
        let mut q = [0i32; MAX_LPC_ORDER];
        let mut shift = 0i32;
        assert_eq!(quantize_coefficients(&lp, 4, 12, &mut q, &mut shift), 2);

        lp[..4].copy_from_slice(&[1.5, -0.75, 0.25, -0.0625]);
        assert_eq!(quantize_coefficients(&lp, 4, 12, &mut q, &mut shift), 0);
        // cmax = 1.5 = 0.75 * 2^1: log2cmax = 0, shift = 11 - 0 - 1 = 10
        assert_eq!(shift, 10);
        assert_eq!(&q[..4], &[1536, -768, 256, -64]);

        // the largest coefficient is clamped to qmax and the error carried to the next
        lp[..2].copy_from_slice(&[1.999_999_9, 0.0]);
        assert_eq!(quantize_coefficients(&lp, 2, 5, &mut q, &mut shift), 0);
        assert_eq!(shift, 3);
        assert_eq!(&q[..2], &[15, 1]);

        // coefficients too large for any shift
        lp[0] = 1.0e9;
        assert_eq!(quantize_coefficients(&lp, 1, 5, &mut q, &mut shift), 1);
        // small coefficients: the shift is capped at 15
        lp[0] = 1.0e-3;
        assert_eq!(quantize_coefficients(&lp, 1, 15, &mut q, &mut shift), 0);
        assert_eq!(shift, 15);
        assert_eq!(q[0], 33);
    }

    /// The decoder's side: rebuilds the signal from a residual.
    fn restore(residual: &[i32], qlp: &[i32], shift: u32, warmup: &[i64]) -> Vec<i64> {
        let order = qlp.len();
        let mut data = warmup.to_vec();
        for &r in residual {
            let i = data.len();
            let sum: i64 = (0..order).map(|j| i64::from(qlp[j]) * data[i - j - 1]).sum();
            data.push(i64::from(r) + (sum >> shift));
        }
        data
    }

    #[test]
    fn residual_functions_agree_and_restore() {
        let mut seed = 5u64;
        for order in 1..=32usize {
            let signal = noise(400, 16, 1000 + order as u64);
            let mut qlp = [0i32; MAX_LPC_ORDER];
            for q in qlp[..order].iter_mut() {
                *q = (rng(&mut seed) as i32) >> 21; // 11-bit coefficients
            }
            let shift = 9;
            let n = (signal.len() - order) as u32;
            let mut a = vec![0i32; n as usize];
            let mut b = vec![0i32; n as usize];
            let mut c = vec![0i32; n as usize];
            let mut d = vec![0i32; n as usize];
            compute_residual_from_qlp_coefficients_inline(&signal, order, n, &qlp, order as u32, shift, &mut a);
            compute_residual_from_qlp_coefficients_wide_inline(&signal, order, n, &qlp, order as u32, shift, &mut b);
            assert!(compute_residual_from_qlp_coefficients_limit_residual_inline(&signal, order, n, &qlp, order as u32, shift, &mut c));
            let signal64: Vec<i64> = signal.iter().map(|&v| i64::from(v)).collect();
            assert!(compute_residual_from_qlp_coefficients_limit_residual_33bit(
                &signal64, order, n, &qlp, order as u32, shift, &mut d
            ));
            assert_eq!(a, b, "order {order}");
            assert_eq!(a, c, "order {order}");
            assert_eq!(a, d, "order {order}");
            let restored = restore(&a, &qlp[..order], shift as u32, &signal64[..order]);
            assert_eq!(restored, signal64, "order {order}");
        }
    }

    /// The 64-bit residual in plain integer arithmetic, as C computes it.
    fn plain_wide_residual(signal: &[i32], order: usize, qlp: &[i32; MAX_LPC_ORDER], shift: u32) -> Vec<i64> {
        (order..signal.len())
            .map(|i| {
                let sum: i64 = (0..order).map(|j| i64::from(qlp[j]) * i64::from(signal[i - j - 1])).sum();
                i64::from(signal[i]) - (sum >> shift)
            })
            .collect()
    }

    #[test]
    fn wide_residuals_are_exact_at_the_extremes() {
        let mut seed = 99u64;
        for order in [1usize, 2, 3, 7, 8, 12, 13, 31, 32] {
            for shift in [0u32, 1, 7, 14, 15] {
                for kind in 0..4 {
                    // full-scale 32-bit samples of several kinds, and coefficients at the
                    // limits of 15 bits (kind 3: beyond what doubles are used for)
                    let signal: Vec<i32> = (0..700)
                        .map(|i| match kind {
                            0 => rng(&mut seed) as i32,
                            1 => {
                                if i % 2 == 0 {
                                    i32::MAX
                                } else {
                                    i32::MIN
                                }
                            }
                            2 => [i32::MIN, i32::MIN, i32::MAX, -1, 0, 1][(rng(&mut seed) % 6) as usize],
                            _ => (rng(&mut seed) as i32) >> 3,
                        })
                        .collect();
                    let mut qlp = [0i32; MAX_LPC_ORDER];
                    for (j, q) in qlp[..order].iter_mut().enumerate() {
                        *q = match kind {
                            0 => (rng(&mut seed) as i32) >> 17,
                            1 => {
                                if j % 2 == 0 {
                                    -16384
                                } else {
                                    16383
                                }
                            }
                            2 => [16383, -16384, 1, -1, 0][(rng(&mut seed) % 5) as usize],
                            _ => (rng(&mut seed) as i32) >> 8,
                        };
                    }
                    let want = plain_wide_residual(&signal, order, &qlp, shift);
                    let n = want.len() as u32;
                    let mut got = vec![0i32; want.len()];
                    compute_residual_from_qlp_coefficients_wide_inline(&signal, order, n, &qlp, order as u32, shift as i32, &mut got);
                    let wrapped: Vec<i32> = want.iter().map(|&v| v as i32).collect();
                    assert_eq!(got, wrapped, "order {order} shift {shift} kind {kind}");

                    let fits = want.iter().all(|&v| v > i64::from(i32::MIN) && v <= i64::from(i32::MAX));
                    let ok = compute_residual_from_qlp_coefficients_limit_residual_inline(
                        &signal, order, n, &qlp, order as u32, shift as i32, &mut got,
                    );
                    assert_eq!(ok, fits, "order {order} shift {shift} kind {kind}");
                    if ok {
                        assert_eq!(got, wrapped, "order {order} shift {shift} kind {kind}");
                    }
                }
            }
        }
        // a residual of exactly INT32_MIN is refused, one above it is not
        let mut qlp = [0i32; MAX_LPC_ORDER];
        qlp[0] = 1;
        let mut got = [0i32; 1];
        assert!(!compute_residual_from_qlp_coefficients_limit_residual_inline(&[0, i32::MIN], 1, 1, &qlp, 1, 0, &mut got));
        assert!(compute_residual_from_qlp_coefficients_limit_residual_inline(&[0, i32::MIN + 1], 1, 1, &qlp, 1, 0, &mut got));
        assert_eq!(got[0], i32::MIN + 1);
        assert!(compute_residual_from_qlp_coefficients_limit_residual_inline(&[-1, i32::MAX - 1], 1, 1, &qlp, 1, 0, &mut got));
        assert_eq!(got[0], i32::MAX);
        assert!(!compute_residual_from_qlp_coefficients_limit_residual_inline(&[-2, i32::MAX - 1], 1, 1, &qlp, 1, 0, &mut got));
    }

    #[test]
    fn limit_residual_reports_overflow() {
        let signal: Vec<i32> = (0..64).map(|i| if i % 2 == 0 { i32::MAX } else { i32::MIN }).collect();
        let mut qlp = [0i32; MAX_LPC_ORDER];
        qlp[0] = -1024;
        let mut residual = vec![0i32; 63];
        // predicts the opposite extreme each time, so the residual is about twice full scale
        qlp[0] = 1024;
        assert!(!compute_residual_from_qlp_coefficients_limit_residual_inline(&signal, 1, 63, &qlp, 1, 10, &mut residual));
        qlp[0] = -1024;
        assert!(compute_residual_from_qlp_coefficients_limit_residual_inline(&signal, 1, 63, &qlp, 1, 10, &mut residual));
    }

    #[test]
    fn bit_width_estimates() {
        let mut qlp = [0i32; MAX_LPC_ORDER];
        qlp[..2].copy_from_slice(&[2047, -1024]);
        // 2^15 * 3071 needs 27 bits plus sign
        assert_eq!(max_prediction_value_before_shift(16, &qlp, 2), (1 << 15) * 3071);
        assert_eq!(max_prediction_before_shift_bps(16, &qlp, 2), 28);
        // after a shift of 10: ceil(2^15 * 3071 / 1024) = 98272, plus 32768
        assert_eq!(max_residual_bps(16, &qlp, 2, 10), bitmath::silog2(98272 + 32768));
        // 33-bit samples: 2^32 + 3071 * 2^22 = 4095 * 2^22, just under 2^34
        assert_eq!(max_residual_bps(33, &qlp, 2, 10), 35);
    }

    #[test]
    fn expected_bits() {
        assert_eq!(compute_expected_bits_per_residual_sample(0.0, 4096), 0.0);
        assert_eq!(compute_expected_bits_per_residual_sample(-1.0, 4096), 1e32);
        assert_eq!(compute_expected_bits_per_residual_sample(1.0, 4096), 0.0);
        let bits = compute_expected_bits_per_residual_sample(8192.0 * 4.0f64.powi(10), 4096);
        assert!((bits - 10.0).abs() < 1e-12);
        assert_eq!(compute_expected_bits_per_residual_sample(f64::NAN, 4096), 0.0);
    }
}
