// Ported from libFLAC (src/libFLAC/fixed.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The fixed predictors (orders 0 to 4): choosing the best order for a block and computing
//! its residual.
//!
//! Buffer convention, as in C: a function is given the whole signal buffer and the index `at`
//! of the first sample to predict (C's `data` pointer), and reads up to four samples before
//! it (C's `data[-1]` to `data[-4]`).

use std::f64::consts::LN_2;

pub const MAX_FIXED_ORDER: usize = 4;

/// `local_abs`: `(uint32_t)((x)<0? -(x) : (x))`
#[inline(always)]
fn local_abs(x: i32) -> u32 {
    x.wrapping_abs() as u32
}

/// `local_abs64`: `(uint64_t)((x)<0? -(x) : (x))`
#[inline(always)]
fn local_abs64(x: i64) -> u64 {
    x.wrapping_abs() as u64
}

/// The estimate of bits per residual sample for a total absolute error:
/// `(float)((total_error > 0) ? log(M_LN2 * (double)total_error / (double)data_len) / M_LN2 : 0.0)`
#[inline]
fn residual_bits(total_error: u64, data_len: u32) -> f32 {
    if total_error > 0 {
        ((LN_2 * total_error as f64 / f64::from(data_len)).ln() / LN_2) as f32
    } else {
        0.0f64 as f32
    }
}

/// The order with the smallest total error, preferring the lower order on a tie.
#[inline]
fn best_order(e: [u64; 5]) -> u32 {
    // prefer lower order
    if e[0] <= e[1].min(e[2]).min(e[3]).min(e[4]) {
        0
    } else if e[1] <= e[2].min(e[3]).min(e[4]) {
        1
    } else if e[2] <= e[3].min(e[4]) {
        2
    } else if e[3] <= e[4] {
        3
    } else {
        4
    }
}

/// The sums of the absolute residuals of the five fixed predictors over `data[4..]`, in
/// wrapping 32-bit arithmetic: the loop of `FLAC__fixed_compute_best_predictor`.
#[inline(always)]
pub fn total_errors_32(data: &[i32]) -> [u32; 5] {
    let (mut total_error_0, mut total_error_1, mut total_error_2, mut total_error_3, mut total_error_4) =
        (0u32, 0u32, 0u32, 0u32, 0u32);
    for w in data.windows(5) {
        // w[4] is data[i], w[3] is data[i-1], and so on.
        let (d0, d1, d2, d3, d4) = (w[4], w[3], w[2], w[1], w[0]);
        // total_error_0 += local_abs(data[i]);
        total_error_0 = total_error_0.wrapping_add(local_abs(d0));
        // total_error_1 += local_abs(data[i] - data[i-1]);
        total_error_1 = total_error_1.wrapping_add(local_abs(d0.wrapping_sub(d1)));
        // total_error_2 += local_abs(data[i] - 2 * data[i-1] + data[i-2]);
        total_error_2 = total_error_2.wrapping_add(local_abs(d0.wrapping_sub(d1.wrapping_mul(2)).wrapping_add(d2)));
        // total_error_3 += local_abs(data[i] - 3 * data[i-1] + 3 * data[i-2] - data[i-3]);
        total_error_3 = total_error_3.wrapping_add(local_abs(
            d0.wrapping_sub(d1.wrapping_mul(3)).wrapping_add(d2.wrapping_mul(3)).wrapping_sub(d3),
        ));
        // total_error_4 += local_abs(data[i] - 4 * data[i-1] + 6 * data[i-2] - 4 * data[i-3] + data[i-4]);
        total_error_4 = total_error_4.wrapping_add(local_abs(
            d0.wrapping_sub(d1.wrapping_mul(4))
                .wrapping_add(d2.wrapping_mul(6))
                .wrapping_sub(d3.wrapping_mul(4))
                .wrapping_add(d4),
        ));
    }
    [total_error_0, total_error_1, total_error_2, total_error_3, total_error_4]
}

/// `FLAC__fixed_compute_best_predictor`: picks the fixed predictor order with the smallest sum
/// of absolute residuals over `signal[at..at + data_len]`, and estimates the bits per residual
/// sample of each order. The sums are 32-bit and wrap as in C; the caller uses this version
/// only when they cannot overflow.
pub fn compute_best_predictor(
    signal: &[i32],
    at: usize,
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    compute_best_predictor_inline(signal, at, data_len, residual_bits_per_sample)
}

/// The body of [`compute_best_predictor`], for the copies compiled for newer processors.
#[inline(always)]
pub fn compute_best_predictor_inline(
    signal: &[i32],
    at: usize,
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    let e = total_errors_32(data).map(u64::from);
    best_predictor_for_errors(e, data_len, residual_bits_per_sample)
}

/// What the estimators without a residual limit do with their five sums: the order with the
/// smallest, and the estimate of bits per residual sample of each.
#[inline]
pub fn best_predictor_for_errors(
    e: [u64; 5],
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    let order = best_order(e);

    // Estimate the expected number of bits per residual signal sample.
    // 'total_error*' is linearly related to the variance of the residual
    // signal, so we use it directly to compute E(|x|)
    for (r, &t) in residual_bits_per_sample.iter_mut().zip(&e) {
        *r = residual_bits(t, data_len);
    }

    order
}

/// The sums of [`total_errors_32`] in 64 bits: the loop of
/// `FLAC__fixed_compute_best_predictor_wide`. The residuals themselves are still computed in
/// 32 bits, as in C.
#[inline(always)]
pub fn total_errors_64(data: &[i32]) -> [u64; 5] {
    let mut e = [0u64; 5];
    for w in data.windows(5) {
        let (d0, d1, d2, d3, d4) = (w[4], w[3], w[2], w[1], w[0]);
        e[0] = e[0].wrapping_add(u64::from(local_abs(d0)));
        e[1] = e[1].wrapping_add(u64::from(local_abs(d0.wrapping_sub(d1))));
        e[2] = e[2].wrapping_add(u64::from(local_abs(d0.wrapping_sub(d1.wrapping_mul(2)).wrapping_add(d2))));
        e[3] = e[3].wrapping_add(u64::from(local_abs(
            d0.wrapping_sub(d1.wrapping_mul(3)).wrapping_add(d2.wrapping_mul(3)).wrapping_sub(d3),
        )));
        e[4] = e[4].wrapping_add(u64::from(local_abs(
            d0.wrapping_sub(d1.wrapping_mul(4))
                .wrapping_add(d2.wrapping_mul(6))
                .wrapping_sub(d3.wrapping_mul(4))
                .wrapping_add(d4),
        )));
    }
    e
}

/// The number of bits `b` for which every sample `v` of `data` has `-2^b <= v < 2^b`.
#[inline(always)]
pub fn magnitude_bits(data: &[i32]) -> u32 {
    let mut magnitude = 0u32;
    for &v in data {
        magnitude |= (v ^ (v >> 31)) as u32;
    }
    32 - magnitude.leading_zeros()
}

/// `FLAC__fixed_compute_best_predictor_wide`: as [`compute_best_predictor`] with 64-bit sums.
/// The residuals themselves are still computed in 32 bits, as in C.
///
/// The 64-bit sums are what C computes. How they are added up is not: where the samples are
/// small enough, runs of residuals are first summed in 32 bits (which cannot overflow over a
/// run) and the run totals added in 64 bits. Integer sums do not depend on the order.
pub fn compute_best_predictor_wide(
    signal: &[i32],
    at: usize,
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    compute_best_predictor_wide_inline(signal, at, data_len, residual_bits_per_sample)
}

/// The body of [`compute_best_predictor_wide`], for the copies compiled for newer processors.
#[inline(always)]
pub fn compute_best_predictor_wide_inline(
    signal: &[i32],
    at: usize,
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    let mut e = [0u64; 5];

    // Every sample v has |v| <= 2^bits, and a residual of the order 4 predictor (the largest:
    // 1 + 4 + 6 + 4 + 1 = 16 samples) is at most 2^(bits + 4).
    let bits = magnitude_bits(data);
    if bits <= 22 {
        // 2^(27 - bits) residuals add up to at most 2^31
        let run = 1usize << (27 - bits).min(16);
        let n = data.len() - 4;
        let mut start = 0;
        while start < n {
            let len = run.min(n - start);
            let partial = total_errors_32(&data[start..start + len + 4]);
            for (total, &p) in e.iter_mut().zip(&partial) {
                *total += u64::from(p);
            }
            start += len;
        }
    } else {
        e = total_errors_64(data);
    }

    best_predictor_for_errors(e, data_len, residual_bits_per_sample)
}

/// The tail shared by the two `limit_residual` estimators (the C macro `CHECK_ORDER_IS_VALID`
/// applied to orders 0 to 4): an order counts only if none of its residuals overflows 32 bits
/// and its total is strictly smaller than every lower valid order's; the others are marked
/// with 34 bits per sample so that the encoder does not try them.
#[inline]
fn check_orders(
    total_error: &[u64; 5],
    order_is_valid: &[bool; 5],
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    let mut order = 0u32;
    let mut smallest_error = u64::MAX;
    for o in 0..5 {
        if order_is_valid[o] && total_error[o] < smallest_error {
            order = o as u32;
            smallest_error = total_error[o];
            residual_bits_per_sample[o] = residual_bits(total_error[o], data_len);
        } else {
            residual_bits_per_sample[o] = 34.0f32;
        }
    }
    order
}

/// `FLAC__fixed_compute_best_predictor_limit_residual`: for samples so wide that a residual
/// may not fit in 32 bits. Works in 64 bits and rules out the orders whose residual would
/// overflow. Unlike the versions above it also sums over the four warm-up samples (the loop
/// starts at `data[-4]`), while still dividing by `data_len`.
pub fn compute_best_predictor_limit_residual(
    signal: &[i32],
    at: usize,
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    compute_best_predictor_limit_residual_inline(signal, at, data_len, residual_bits_per_sample)
}

/// The body of [`compute_best_predictor_limit_residual`], for the copies compiled for newer processors.
#[inline(always)]
pub fn compute_best_predictor_limit_residual_inline(
    signal: &[i32],
    at: usize,
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    let mut total_error = [0u64; 5];
    let mut order_is_valid = [true; 5];
    let d = |k: usize| i64::from(data[k]);

    // for(i = -4; i < (int)data_len; i++): k is i + 4
    for k in 0..data.len() {
        // error_0 = local_abs64((FLAC__int64)data[i]);
        let error_0 = local_abs64(d(k));
        // error_1 = (i > -4) ? local_abs64((FLAC__int64)data[i] - data[i-1]) : 0 ;
        let error_1 = if k > 0 { local_abs64(d(k) - d(k - 1)) } else { 0 };
        // error_2 = (i > -3) ? local_abs64((FLAC__int64)data[i] - 2 * (FLAC__int64)data[i-1] + data[i-2]) : 0;
        let error_2 = if k > 1 { local_abs64(d(k) - 2 * d(k - 1) + d(k - 2)) } else { 0 };
        // error_3 = (i > -2) ? local_abs64((FLAC__int64)data[i] - 3 * (FLAC__int64)data[i-1] + 3 * (FLAC__int64)data[i-2] - data[i-3]) : 0;
        let error_3 = if k > 2 { local_abs64(d(k) - 3 * d(k - 1) + 3 * d(k - 2) - d(k - 3)) } else { 0 };
        // error_4 = (i > -1) ? local_abs64((FLAC__int64)data[i] - 4 * (FLAC__int64)data[i-1] + 6 * (FLAC__int64)data[i-2] - 4 * (FLAC__int64)data[i-3] + data[i-4]) : 0;
        let error_4 =
            if k > 3 { local_abs64(d(k) - 4 * d(k - 1) + 6 * d(k - 2) - 4 * d(k - 3) + d(k - 4)) } else { 0 };

        let errors = [error_0, error_1, error_2, error_3, error_4];
        for o in 0..5 {
            total_error[o] = total_error[o].wrapping_add(errors[o]);
            // residual must not be INT32_MIN because abs(INT32_MIN) is undefined
            if errors[o] > i32::MAX as u64 {
                order_is_valid[o] = false;
            }
        }
    }

    check_orders(&total_error, &order_is_valid, data_len, residual_bits_per_sample)
}

/// `FLAC__fixed_compute_best_predictor_limit_residual_33bit`: as
/// [`compute_best_predictor_limit_residual`] for the 33-bit side channel of 32-bit stereo.
pub fn compute_best_predictor_limit_residual_33bit(
    signal: &[i64],
    at: usize,
    data_len: u32,
    residual_bits_per_sample: &mut [f32; MAX_FIXED_ORDER + 1],
) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    let mut total_error = [0u64; 5];
    let mut order_is_valid = [true; 5];
    let d = |k: usize| data[k];

    for k in 0..data.len() {
        let error_0 = local_abs64(d(k));
        let error_1 = if k > 0 { local_abs64(d(k).wrapping_sub(d(k - 1))) } else { 0 };
        let error_2 =
            if k > 1 { local_abs64(d(k).wrapping_sub(d(k - 1).wrapping_mul(2)).wrapping_add(d(k - 2))) } else { 0 };
        let error_3 = if k > 2 {
            local_abs64(
                d(k).wrapping_sub(d(k - 1).wrapping_mul(3)).wrapping_add(d(k - 2).wrapping_mul(3)).wrapping_sub(d(k - 3)),
            )
        } else {
            0
        };
        let error_4 = if k > 3 {
            local_abs64(
                d(k).wrapping_sub(d(k - 1).wrapping_mul(4))
                    .wrapping_add(d(k - 2).wrapping_mul(6))
                    .wrapping_sub(d(k - 3).wrapping_mul(4))
                    .wrapping_add(d(k - 4)),
            )
        } else {
            0
        };

        let errors = [error_0, error_1, error_2, error_3, error_4];
        for o in 0..5 {
            total_error[o] = total_error[o].wrapping_add(errors[o]);
            if errors[o] > i32::MAX as u64 {
                order_is_valid[o] = false;
            }
        }
    }

    check_orders(&total_error, &order_is_valid, data_len, residual_bits_per_sample)
}

/// `FLAC__fixed_compute_residual`: the residual of the fixed predictor of the given order over
/// `signal[at..at + data_len]`, in wrapping 32-bit arithmetic.
pub fn compute_residual(signal: &[i32], at: usize, data_len: u32, order: u32, residual: &mut [i32]) {
    compute_residual_inline(signal, at, data_len, order, residual)
}

/// The body of [`compute_residual`], for the copies compiled for newer processors.
#[inline(always)]
pub fn compute_residual_inline(signal: &[i32], at: usize, data_len: u32, order: u32, residual: &mut [i32]) {
    let n = data_len as usize;
    let order = order as usize;
    debug_assert!(order <= MAX_FIXED_ORDER);
    let data = &signal[at - order..at + n];
    let residual = &mut residual[..n];
    match order {
        0 => residual.copy_from_slice(data),
        1 => {
            for (r, w) in residual.iter_mut().zip(data.windows(2)) {
                // residual[i] = data[i] - data[i-1];
                *r = w[1].wrapping_sub(w[0]);
            }
        }
        2 => {
            for (r, w) in residual.iter_mut().zip(data.windows(3)) {
                // residual[i] = data[i] - 2*data[i-1] + data[i-2];
                *r = w[2].wrapping_sub(w[1].wrapping_mul(2)).wrapping_add(w[0]);
            }
        }
        3 => {
            for (r, w) in residual.iter_mut().zip(data.windows(4)) {
                // residual[i] = data[i] - 3*data[i-1] + 3*data[i-2] - data[i-3];
                *r = w[3].wrapping_sub(w[2].wrapping_mul(3)).wrapping_add(w[1].wrapping_mul(3)).wrapping_sub(w[0]);
            }
        }
        _ => {
            for (r, w) in residual.iter_mut().zip(data.windows(5)) {
                // residual[i] = data[i] - 4*data[i-1] + 6*data[i-2] - 4*data[i-3] + data[i-4];
                *r = w[4]
                    .wrapping_sub(w[3].wrapping_mul(4))
                    .wrapping_add(w[2].wrapping_mul(6))
                    .wrapping_sub(w[1].wrapping_mul(4))
                    .wrapping_add(w[0]);
            }
        }
    }
}

/// `FLAC__fixed_compute_residual_wide`: as [`compute_residual`] with the arithmetic in 64 bits
/// and the result truncated to 32.
pub fn compute_residual_wide(signal: &[i32], at: usize, data_len: u32, order: u32, residual: &mut [i32]) {
    let n = data_len as usize;
    let order = order as usize;
    debug_assert!(order <= MAX_FIXED_ORDER);
    let data = &signal[at - order..at + n];
    let residual = &mut residual[..n];
    let x = |v: i32| i64::from(v);
    match order {
        0 => residual.copy_from_slice(data),
        1 => {
            for (r, w) in residual.iter_mut().zip(data.windows(2)) {
                *r = (x(w[1]) - x(w[0])) as i32;
            }
        }
        2 => {
            for (r, w) in residual.iter_mut().zip(data.windows(3)) {
                *r = (x(w[2]) - 2 * x(w[1]) + x(w[0])) as i32;
            }
        }
        3 => {
            for (r, w) in residual.iter_mut().zip(data.windows(4)) {
                *r = (x(w[3]) - 3 * x(w[2]) + 3 * x(w[1]) - x(w[0])) as i32;
            }
        }
        _ => {
            for (r, w) in residual.iter_mut().zip(data.windows(5)) {
                *r = (x(w[4]) - 4 * x(w[3]) + 6 * x(w[2]) - 4 * x(w[1]) + x(w[0])) as i32;
            }
        }
    }
}

/// `FLAC__fixed_compute_residual_wide_33bit`: as [`compute_residual_wide`] for 33-bit samples.
pub fn compute_residual_wide_33bit(signal: &[i64], at: usize, data_len: u32, order: u32, residual: &mut [i32]) {
    let n = data_len as usize;
    let order = order as usize;
    debug_assert!(order <= MAX_FIXED_ORDER);
    let data = &signal[at - order..at + n];
    let residual = &mut residual[..n];
    match order {
        0 => {
            for (r, &d) in residual.iter_mut().zip(data) {
                *r = d as i32;
            }
        }
        1 => {
            for (r, w) in residual.iter_mut().zip(data.windows(2)) {
                *r = w[1].wrapping_sub(w[0]) as i32;
            }
        }
        2 => {
            for (r, w) in residual.iter_mut().zip(data.windows(3)) {
                *r = w[2].wrapping_sub(w[1].wrapping_mul(2)).wrapping_add(w[0]) as i32;
            }
        }
        3 => {
            for (r, w) in residual.iter_mut().zip(data.windows(4)) {
                *r = w[3].wrapping_sub(w[2].wrapping_mul(3)).wrapping_add(w[1].wrapping_mul(3)).wrapping_sub(w[0])
                    as i32;
            }
        }
        _ => {
            for (r, w) in residual.iter_mut().zip(data.windows(5)) {
                *r = w[4]
                    .wrapping_sub(w[3].wrapping_mul(4))
                    .wrapping_add(w[2].wrapping_mul(6))
                    .wrapping_sub(w[1].wrapping_mul(4))
                    .wrapping_add(w[0]) as i32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, bits: u32, seed: u64) -> Vec<i32> {
        let mut s = seed | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s as i32) >> (32 - bits)
            })
            .collect()
    }

    /// The decoder's side of the fixed predictors, to check the residuals against.
    fn restore(residual: &[i32], order: usize, warmup: &[i32]) -> Vec<i32> {
        let mut data: Vec<i64> = warmup.iter().map(|&v| i64::from(v)).collect();
        for &r in residual {
            let i = data.len();
            let r = i64::from(r);
            let v = match order {
                0 => r,
                1 => r + data[i - 1],
                2 => r + 2 * data[i - 1] - data[i - 2],
                3 => r + 3 * data[i - 1] - 3 * data[i - 2] + data[i - 3],
                _ => r + 4 * data[i - 1] - 6 * data[i - 2] + 4 * data[i - 3] - data[i - 4],
            };
            data.push(v);
        }
        data.iter().map(|&v| v as i32).collect()
    }

    #[test]
    fn residuals_restore_to_the_signal() {
        for bits in [8u32, 16, 24, 28, 32] {
            let signal = noise(500, bits, 7 + u64::from(bits));
            for order in 0..=4u32 {
                let n = (signal.len() - order as usize) as u32;
                let mut residual = vec![0i32; n as usize];
                if bits + order <= 32 {
                    compute_residual(&signal, order as usize, n, order, &mut residual);
                    assert_eq!(restore(&residual, order as usize, &signal[..order as usize]), signal);
                }
                // The wide version agrees wherever the residual fits in 32 bits.
                let mut wide = vec![0i32; n as usize];
                compute_residual_wide(&signal, order as usize, n, order, &mut wide);
                if bits + order <= 32 {
                    assert_eq!(wide, residual, "bits {bits} order {order}");
                }
                let signal64: Vec<i64> = signal.iter().map(|&v| i64::from(v)).collect();
                let mut wide33 = vec![0i32; n as usize];
                compute_residual_wide_33bit(&signal64, order as usize, n, order, &mut wide33);
                assert_eq!(wide33, wide, "bits {bits} order {order}");
            }
        }
    }

    /// The 64-bit sums of `FLAC__fixed_compute_best_predictor_wide`, added up one by one as in C.
    fn plain_wide_sums(data: &[i32]) -> [u64; 5] {
        let mut e = [0u64; 5];
        for i in 4..data.len() {
            let d = |k: usize| data[i - k];
            e[0] += u64::from(local_abs(d(0)));
            e[1] += u64::from(local_abs(d(0).wrapping_sub(d(1))));
            e[2] += u64::from(local_abs(d(0).wrapping_sub(d(1).wrapping_mul(2)).wrapping_add(d(2))));
            e[3] += u64::from(local_abs(
                d(0).wrapping_sub(d(1).wrapping_mul(3)).wrapping_add(d(2).wrapping_mul(3)).wrapping_sub(d(3)),
            ));
            e[4] += u64::from(local_abs(
                d(0).wrapping_sub(d(1).wrapping_mul(4))
                    .wrapping_add(d(2).wrapping_mul(6))
                    .wrapping_sub(d(3).wrapping_mul(4))
                    .wrapping_add(d(4)),
            ));
        }
        e
    }

    #[test]
    fn estimators_agree_where_they_overlap() {
        for bits in [8u32, 16, 20] {
            let signal = noise(1000, bits, 99);
            let n = (signal.len() - 4) as u32;
            let (mut a, mut b) = ([0f32; 5], [0f32; 5]);
            let oa = compute_best_predictor(&signal, 4, n, &mut a);
            let ob = compute_best_predictor_wide(&signal, 4, n, &mut b);
            assert_eq!(oa, ob);
            assert_eq!(a, b);
        }
    }

    #[test]
    fn wide_estimator_sums_exactly() {
        // Sample sizes on both sides of the switch between run-wise and one-by-one summing,
        // with full-scale values so that a run that was too long would overflow.
        for bits in [1u32, 4, 12, 16, 17, 21, 22, 23, 24, 27] {
            for len in [5usize, 6, 37, 4100, 70_000] {
                let mut signal = noise(len, bits, 3 + u64::from(bits));
                // alternate the extremes over a stretch: the largest residuals there can be
                for (i, v) in signal.iter_mut().enumerate().skip(len / 3).take(len / 2) {
                    *v = if i % 2 == 0 { (1 << (bits - 1)) - 1 } else { -(1 << (bits - 1)) };
                }
                let n = (len - 4) as u32;
                let want = plain_wide_sums(&signal);
                let mut got = [0f32; 5];
                let order = compute_best_predictor_wide(&signal, 4, n, &mut got);
                assert_eq!(order, best_order(want), "bits {bits} len {len}");
                for o in 0..5 {
                    assert_eq!(got[o].to_bits(), residual_bits(want[o], n).to_bits(), "bits {bits} len {len} order {o}");
                }
            }
        }
    }

    #[test]
    fn picks_the_order_that_fits() {
        // A cubic is predicted exactly by order 4 and by nothing lower.
        let cubic: Vec<i32> = (0..200i32).map(|i| i * i * i / 7 - 30 * i * i + 11 * i - 5).collect();
        let exact: Vec<i32> = (0..200i32).map(|i| 3 * i * i - 40 * i + 9).collect();
        let n = 196u32;
        let mut rbps = [0f32; 5];
        // order 3 leaves nothing for a quadratic; order 2 leaves a constant
        assert_eq!(compute_best_predictor(&exact, 4, n, &mut rbps), 3);
        assert_eq!(rbps[3], 0.0);
        assert_eq!(rbps[4], 0.0);
        assert!(rbps[2] > 0.0);
        let _ = compute_best_predictor(&cubic, 4, n, &mut rbps);
        assert!(rbps[0] > rbps[1] && rbps[1] > rbps[2]);

        // A constant: orders 1 and up are all exact, and the lowest of them wins.
        let constant = vec![1234i32; 100];
        assert_eq!(compute_best_predictor(&constant, 4, 96, &mut rbps), 1);
        assert_eq!(rbps[1], 0.0);
        // Silence: order 0 is exact as well.
        let silence = vec![0i32; 100];
        assert_eq!(compute_best_predictor(&silence, 4, 96, &mut rbps), 0);
        assert_eq!(rbps, [0.0; 5]);
    }

    #[test]
    fn limit_residual_rules_out_overflowing_orders() {
        // Alternating extremes of 32-bit samples: every difference overflows 32 bits.
        let signal: Vec<i32> = (0..100).map(|i| if i % 2 == 0 { i32::MAX } else { i32::MIN }).collect();
        let mut rbps = [0f32; 5];
        let order = compute_best_predictor_limit_residual(&signal, 4, 96, &mut rbps);
        // order 0 is invalid too, because of the INT32_MIN samples
        assert_eq!(order, 0);
        assert_eq!(rbps, [34.0; 5]);

        // Silence at 32 bits: order 0 gets 0.0, and order 1 is *not* better, so it is marked
        // 34 and the encoder's constant detection (which looks at order 1) does not fire.
        let silence = vec![0i32; 100];
        let order = compute_best_predictor_limit_residual(&silence, 4, 96, &mut rbps);
        assert_eq!(order, 0);
        assert_eq!(rbps, [0.0, 34.0, 34.0, 34.0, 34.0]);

        let signal64: Vec<i64> = silence.iter().map(|&v| i64::from(v)).collect();
        let mut rbps64 = [0f32; 5];
        assert_eq!(compute_best_predictor_limit_residual_33bit(&signal64, 4, 96, &mut rbps64), 0);
        assert_eq!(rbps64, rbps);

        // On ordinary data the 32-bit and 33-bit versions agree.
        let signal = noise(300, 30, 5);
        let signal64: Vec<i64> = signal.iter().map(|&v| i64::from(v)).collect();
        let a = compute_best_predictor_limit_residual(&signal, 4, 296, &mut rbps);
        let b = compute_best_predictor_limit_residual_33bit(&signal64, 4, 296, &mut rbps64);
        assert_eq!(a, b);
        assert_eq!(rbps, rbps64);
    }
}
