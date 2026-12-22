// Written for this crate. The portable routines these stand in for are ported from libFLAC
// (src/libFLAC/lpc.c, fixed.c, stream_encoder.c), and the split between kernels follows
// libFLAC's `local_*` function pointers.
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The encoder's kernels for x86-64 processors with AVX2, chosen at run time.
//!
//! Every kernel here gives exactly the results of the portable routine it replaces, for any
//! input, and the tests at the end of this file check that. Some are the portable source
//! compiled a second time with AVX2 enabled; the others are written with intrinsics.
//!
//! # Safety
//!
//! Code compiled for AVX2 must not run on a processor without it. Every function in this
//! file that is, or calls, such code is private. The only way in is [`install`], which puts
//! the kernels in the encoder's table after it has checked that the processor has AVX2 (and
//! BMI1, BMI2 and LZCNT, which every processor with AVX2 has, and which the compiler may then
//! use). The `unsafe` blocks that call across that boundary say so. The remaining ones are
//! unaligned loads and stores through pointers taken from slices or arrays of the right size,
//! and one store in the Rice coder whose bounds are argued where it stands.

use std::arch::x86_64::*;

use super::super::fixed;
use super::super::lpc::{self, SignalForms, MAX_LPC_ORDER};
use super::super::md5;
use super::frame::{self, Kernels};

/// Puts the AVX2 kernels into `kernels` if this processor can run them.
pub fn install(kernels: &mut Kernels, max_lpc_order: u32) {
    if !(std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("bmi1")
        && std::is_x86_feature_detected!("bmi2")
        && std::is_x86_feature_detected!("lzcnt"))
    {
        return;
    }
    let (single, pair) = autocorrelation_kernels(max_lpc_order + 1);
    kernels.lpc_compute_autocorrelation = single;
    kernels.lpc_compute_autocorrelation_pair = pair;
    kernels.lpc_autocorrelation_pair_wants_twins = autocorrelation_pair_wants_twins(max_lpc_order + 1);
    kernels.sample_range = sample_range;
    kernels.deinterleave_stereo = deinterleave_stereo;
    kernels.lpc_window_data = window_data;
    kernels.fixed_compute_best_predictor = fixed_compute_best_predictor;
    kernels.fixed_compute_best_predictor_wide = fixed_compute_best_predictor_wide;
    kernels.fixed_compute_best_predictor_limit_residual = fixed_compute_best_predictor_limit_residual;
    kernels.fixed_compute_residual = fixed_compute_residual;
    kernels.lpc_compute_residual_from_qlp_coefficients = residual;
    kernels.lpc_compute_residual_from_qlp_coefficients_16bit = residual;
    kernels.lpc_compute_residual_from_qlp_coefficients_64bit = residual_wide;
    kernels.lpc_compute_residual_from_qlp_coefficients_limit_residual = residual_limit;
    kernels.precompute_partition_info_sums = precompute_partition_info_sums;
    kernels.write_rice = Some(write_rice);
}

/// Defines a kernel that is a portable routine compiled again with AVX2 (and the other
/// instructions of that processor generation) enabled, so that the compiler vectorises it
/// eight 32-bit lanes at a time and uses the newer scalar instructions.
macro_rules! compiled_for_avx2 {
    ($(#[$doc:meta])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)? = $body:path;) => {
        $(#[$doc])*
        fn $name($($arg: $ty),*) $(-> $ret)? {
            #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
            fn compiled($($arg: $ty),*) $(-> $ret)? {
                $body($($arg),*)
            }
            // SAFETY: `compiled` is safe code that needs AVX2, BMI1, BMI2 and LZCNT. This
            // function is reachable only through the kernel table, where `install` puts it
            // after detecting all four.
            unsafe { compiled($($arg),*) }
        }
    };
}

compiled_for_avx2! {
    /// [`frame::sample_range`].
    fn sample_range(samples: &[i32], shift: u32) -> (i32, i32) = frame::sample_range_inline;
}

compiled_for_avx2! {
    /// [`frame::deinterleave_stereo`].
    fn deinterleave_stereo(frames: &[i32], shift: u32, left: &mut [i32], right: &mut [i32]) =
        frame::deinterleave_stereo_inline;
}

compiled_for_avx2! {
    /// [`lpc::window_data`].
    fn window_data(input: &[i32], window: &[f32], out: &mut [f64], data_len: usize) = lpc::window_data_inline;
}

compiled_for_avx2! {
    /// [`fixed::compute_best_predictor_limit_residual`].
    fn fixed_compute_best_predictor_limit_residual(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 =
        fixed::compute_best_predictor_limit_residual_inline;
}

compiled_for_avx2! {
    /// [`fixed::compute_residual`].
    fn fixed_compute_residual(signal: &[i32], at: usize, data_len: u32, order: u32, residual: &mut [i32]) =
        fixed::compute_residual_inline;
}

compiled_for_avx2! {
    /// [`frame::precompute_partition_info_sums`].
    fn precompute_partition_info_sums(
        residual: &[i32],
        abs_residual_partition_sums: &mut [u64],
        residual_samples: u32,
        predictor_order: u32,
        min_partition_order: u32,
        max_partition_order: u32,
        bps: u32,
    ) = frame::precompute_partition_info_sums_inline;
}

compiled_for_avx2! {
    fn residual_compiled(
        signal: &[i32],
        at: usize,
        data_len: u32,
        qlp_coeff: &[i32; MAX_LPC_ORDER],
        order: u32,
        lp_quantization: i32,
        residual: &mut [i32],
    ) = lpc::compute_residual_from_qlp_coefficients_inline;
}

compiled_for_avx2! {
    fn residual_wide_compiled(
        signal: &[i32],
        at: usize,
        data_len: u32,
        qlp_coeff: &[i32; MAX_LPC_ORDER],
        order: u32,
        lp_quantization: i32,
        residual: &mut [i32],
    ) = lpc::compute_residual_from_qlp_coefficients_wide_inline;
}

compiled_for_avx2! {
    fn residual_limit_compiled(
        signal: &[i32],
        at: usize,
        data_len: u32,
        qlp_coeff: &[i32; MAX_LPC_ORDER],
        order: u32,
        lp_quantization: i32,
        residual: &mut [i32],
    ) -> bool = lpc::compute_residual_from_qlp_coefficients_limit_residual_inline;
}

// ---------------------------------------------------------------------------------------
// The fixed predictors
// ---------------------------------------------------------------------------------------

/// The sums of the absolute residuals of the five fixed predictors over `data[4..]`, eight
/// samples to a step, as eight partial sums of 32 bits for each predictor (which wrap, as the
/// portable [`fixed::total_errors_32`] does). The samples left over after the last whole
/// step are not included; the second value is how many were.
///
/// The residual of order k is the difference of two neighbouring residuals of order k - 1.
/// That is the portable routine's `data[i] - 2 * data[i-1] + data[i-2]` and so on, to the
/// bit, because 32-bit arithmetic wraps the same way however it is bracketed.
#[target_feature(enable = "avx2")]
#[inline]
fn fixed_error_sums(data: &[i32]) -> ([__m256i; 5], usize) {
    let mut sums = [_mm256_setzero_si256(); 5];
    let mut steps = 0;
    let neighbours = data[4..]
        .chunks_exact(8)
        .zip(data[3..].chunks_exact(8))
        .zip(data[2..].chunks_exact(8))
        .zip(data[1..].chunks_exact(8))
        .zip(data.chunks_exact(8));
    for ((((d0, d1), d2), d3), d4) in neighbours {
        let d0 = load_epi32(d0.try_into().unwrap());
        let d1 = load_epi32(d1.try_into().unwrap());
        let d2 = load_epi32(d2.try_into().unwrap());
        let d3 = load_epi32(d3.try_into().unwrap());
        let d4 = load_epi32(d4.try_into().unwrap());
        // first differences at i, i-1, i-2, i-3
        let (a0, a1, a2, a3) =
            (_mm256_sub_epi32(d0, d1), _mm256_sub_epi32(d1, d2), _mm256_sub_epi32(d2, d3), _mm256_sub_epi32(d3, d4));
        // second differences at i, i-1, i-2; third at i, i-1; fourth at i
        let (b0, b1, b2) = (_mm256_sub_epi32(a0, a1), _mm256_sub_epi32(a1, a2), _mm256_sub_epi32(a2, a3));
        let (c0, c1) = (_mm256_sub_epi32(b0, b1), _mm256_sub_epi32(b1, b2));
        let e0 = _mm256_sub_epi32(c0, c1);
        for (sum, residual) in sums.iter_mut().zip([d0, a0, b0, c0, e0]) {
            *sum = _mm256_add_epi32(*sum, _mm256_abs_epi32(residual));
        }
        steps += 1;
    }
    (sums, steps * 8)
}

/// The eight 32-bit lanes of `v` added up, wrapping.
#[target_feature(enable = "avx2")]
#[inline]
fn sum_lanes_32(v: __m256i) -> u32 {
    let mut lanes = [0i32; 8];
    store_epi32(&mut lanes, v);
    lanes.iter().fold(0u32, |sum, &lane| sum.wrapping_add(lane as u32))
}

/// The eight 32-bit lanes of `v`, taken as unsigned, added up in 64 bits.
#[target_feature(enable = "avx2")]
#[inline]
fn sum_lanes_64(v: __m256i) -> u64 {
    let mut lanes = [0i32; 8];
    store_epi32(&mut lanes, v);
    lanes.iter().map(|&lane| u64::from(lane as u32)).sum()
}

#[target_feature(enable = "avx2")]
fn fixed_best_predictor_32(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    let (sums, done) = fixed_error_sums(data);
    let rest = fixed::total_errors_32(&data[done..]);
    let errors: [u64; 5] = std::array::from_fn(|k| u64::from(sum_lanes_32(sums[k]).wrapping_add(rest[k])));
    fixed::best_predictor_for_errors(errors, data_len, bits)
}

#[target_feature(enable = "avx2")]
fn fixed_best_predictor_64(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    // A residual is below 2^(bits + 4) in magnitude where that is below 2^31, and at most
    // 2^31 anyway (the residuals are 32-bit). So a 32-bit partial sum can take this many
    // steps before it could overflow: 2^(27 - bits) of them, or one.
    let steps = 1usize << 27u32.saturating_sub(fixed::magnitude_bits(data)).min(16);
    let mut errors = [0u64; 5];
    let mut done = 0;
    while data.len() - done >= 12 {
        let run = &data[done..(done + 8 * steps + 4).min(data.len())];
        let (sums, len) = fixed_error_sums(run);
        for (error, sum) in errors.iter_mut().zip(sums) {
            *error += sum_lanes_64(sum);
        }
        done += len;
    }
    let rest = fixed::total_errors_64(&data[done..]);
    for (error, rest) in errors.iter_mut().zip(rest) {
        *error = error.wrapping_add(rest);
    }
    fixed::best_predictor_for_errors(errors, data_len, bits)
}

/// [`fixed::compute_best_predictor`].
fn fixed_compute_best_predictor(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    // SAFETY: needs AVX2; reachable only through the table `install` fills after detecting it.
    unsafe { fixed_best_predictor_32(signal, at, data_len, bits) }
}

/// [`fixed::compute_best_predictor_wide`].
fn fixed_compute_best_predictor_wide(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    // SAFETY: as above.
    unsafe { fixed_best_predictor_64(signal, at, data_len, bits) }
}

// ---------------------------------------------------------------------------------------
// Residual of a linear predictor
// ---------------------------------------------------------------------------------------
//
// The portable routines multiply each of the `order` samples before a sample by its
// coefficient, in 32 or 64 bits. The kernels here use `vpmaddwd`, which multiplies sixteen
// pairs of 16-bit numbers and adds the products two by two: half a multiply instruction per
// coefficient for eight samples, where a 32-bit multiply needs one and a 64-bit one two.
//
// For that the samples must be 16-bit numbers side by side. [`SignalForms`] holds them so:
// "pairs", each two neighbouring samples in the two halves of an `i32`. Samples wider than 16
// bits are cut in two, a high part and the low 12 bits, each part 16 bits or fewer, and the
// prediction is put together from the sums over the two parts.
//
// All of it is integer arithmetic, and each kernel falls back to the portable routine
// whenever its conditions (stated at each) do not hold, so the results are the same.

/// Eight `i32` from an array.
#[target_feature(enable = "avx2")]
#[inline]
fn load_epi32(values: &[i32; 8]) -> __m256i {
    // SAFETY: the pointer is to 32 readable bytes, and the load needs no alignment.
    unsafe { _mm256_loadu_si256(values.as_ptr().cast()) }
}

/// Eight `i32` to an array.
#[target_feature(enable = "avx2")]
#[inline]
fn store_epi32(values: &mut [i32; 8], v: __m256i) {
    // SAFETY: the pointer is to 32 writable bytes, and the store needs no alignment.
    unsafe { _mm256_storeu_si256(values.as_mut_ptr().cast(), v) }
}

/// True if any of the eight sign bits of `v` is set.
#[target_feature(enable = "avx2")]
#[inline]
fn any_sign_bit(v: __m256i) -> bool {
    _mm256_movemask_ps(_mm256_castsi256_ps(v)) != 0
}

/// Makes `forms.pairs` from `signal`, if every sample fits in 16 bits.
#[target_feature(enable = "avx2")]
fn make_pairs(signal: &[i32], forms: &mut SignalForms) {
    let len = signal.len();
    forms.pairs.resize(len, 0);
    let pair = |a: i32, b: i32| (a & 0xffff) | (b << 16);
    // Adding 32768 to a sample that fits in 16 bits leaves bits 16 and up clear.
    let mut outside = _mm256_setzero_si256();
    let bias = _mm256_set1_epi32(32768);
    let whole = len.saturating_sub(1) / 8 * 8;
    for ((out, a), b) in
        forms.pairs.chunks_exact_mut(8).zip(signal.chunks_exact(8)).zip(signal[len.min(1)..].chunks_exact(8))
    {
        let a = load_epi32(a.try_into().unwrap());
        let b = load_epi32(b.try_into().unwrap());
        outside = _mm256_or_si256(outside, _mm256_add_epi32(a, bias));
        // the low half of each lane from a, the high half from b
        let pairs = _mm256_blend_epi16::<0xaa>(a, _mm256_slli_epi32::<16>(b));
        store_epi32(out.try_into().unwrap(), pairs);
    }
    let mut outside_rest = 0i32;
    for m in whole..len {
        let next = if m + 1 < len { signal[m + 1] } else { 0 };
        forms.pairs[m] = pair(signal[m], next);
        outside_rest |= signal[m].wrapping_add(32768);
    }
    let outside = _mm256_or_si256(outside, _mm256_set1_epi32(outside_rest));
    let fits = _mm256_testz_si256(outside, _mm256_set1_epi32(!0xffff)) != 0;
    forms.narrow = if fits { lpc::FormState::Made } else { lpc::FormState::Impossible };
}

/// Makes `forms.pairs_high` and `forms.pairs_low` from `signal`, if the high part of every
/// sample fits in 16 bits.
#[target_feature(enable = "avx2")]
fn make_split_pairs(signal: &[i32], forms: &mut SignalForms) {
    const LOW: i32 = (1 << SignalForms::SPLIT_BITS) - 1;
    let len = signal.len();
    forms.pairs_high.resize(len, 0);
    forms.pairs_low.resize(len, 0);
    let mut magnitude = _mm256_setzero_si256();
    let low_mask = _mm256_set1_epi32(LOW);
    let whole = len.saturating_sub(1) / 8 * 8;
    let chunks = forms
        .pairs_high
        .chunks_exact_mut(8)
        .zip(forms.pairs_low.chunks_exact_mut(8))
        .zip(signal.chunks_exact(8))
        .zip(signal[len.min(1)..].chunks_exact(8));
    for (((high, low), a), b) in chunks {
        let a = load_epi32(a.try_into().unwrap());
        let b = load_epi32(b.try_into().unwrap());
        magnitude = _mm256_or_si256(magnitude, _mm256_xor_si256(a, _mm256_srai_epi32::<31>(a)));
        let high_a = _mm256_srai_epi32::<{ SignalForms::SPLIT_BITS as i32 }>(a);
        // (b >> 12) << 16, the bits below 16 cleared by the blend
        let high_b = _mm256_slli_epi32::<{ 16 - SignalForms::SPLIT_BITS as i32 }>(b);
        store_epi32(high.try_into().unwrap(), _mm256_blend_epi16::<0xaa>(high_a, high_b));
        let low_a = _mm256_and_si256(a, low_mask);
        let low_b = _mm256_slli_epi32::<16>(_mm256_and_si256(b, low_mask));
        store_epi32(low.try_into().unwrap(), _mm256_or_si256(low_a, low_b));
    }
    let mut magnitude_rest = 0i32;
    for m in whole..len {
        let (a, b) = (signal[m], if m + 1 < len { signal[m + 1] } else { 0 });
        magnitude_rest |= a ^ (a >> 31);
        forms.pairs_high[m] = ((a >> SignalForms::SPLIT_BITS) & 0xffff) | ((b >> SignalForms::SPLIT_BITS) << 16);
        forms.pairs_low[m] = (a & LOW) | ((b & LOW) << 16);
    }
    let mut lanes = [0i32; 8];
    store_epi32(&mut lanes, magnitude);
    let magnitude = lanes.iter().fold(magnitude_rest, |all, &lane| all | lane) as u32;
    forms.magnitude_bits = 32 - magnitude.leading_zeros();
    // every sample is at least -2^bits and below 2^bits: its high part fits 16 bits up to 27
    forms.split =
        if forms.magnitude_bits <= 15 + SignalForms::SPLIT_BITS { lpc::FormState::Made } else { lpc::FormState::Impossible };
}

/// Forgets the layouts if they were made for a different length of signal.
fn forms_for_length(forms: &mut SignalForms, len: usize) {
    if forms.len != len {
        forms.reset();
        forms.len = len;
    }
}

/// The coefficients as `vpmaddwd` wants them for the `K` pairs of samples before a sample,
/// oldest pair first: in each lane the coefficient of the older sample in the low half and
/// that of the newer one in the high half. With an odd order the oldest pair has one sample
/// too many, which gets a zero. The coefficients must fit in 16 bits.
#[target_feature(enable = "avx2")]
#[inline]
fn coefficient_pairs<const K: usize>(qlp_coeff: &[i32; MAX_LPC_ORDER], order: usize) -> [__m256i; K] {
    std::array::from_fn(|j| {
        // pair j holds the samples 2 * (K - j) and 2 * (K - j) - 1 before the predicted one,
        // which coefficients 2 * (K - j) - 1 and 2 * (K - j) - 2 multiply
        let newer = 2 * (K - j) - 2;
        let older = newer + 1;
        let older = if older < order { qlp_coeff[older] } else { 0 };
        _mm256_set1_epi32((older & 0xffff) | (qlp_coeff[newer] << 16))
    })
}

/// The sum over `K` pairs of samples times coefficients, for eight consecutive predictions:
/// `pairs` starts at the oldest pair of the first prediction.
#[target_feature(enable = "avx2")]
#[inline]
fn pair_sums<const K: usize>(pairs: &[i32], coefficients: &[__m256i; K]) -> __m256i {
    let pairs = &pairs[..2 * K + 6];
    let mut sum = _mm256_setzero_si256();
    for j in 0..K {
        // SAFETY: the eight values from 2 * j are inside the 2 * K + 6 of `pairs`, as j is
        // below K; the load needs no alignment.
        let samples = unsafe { _mm256_loadu_si256(pairs.as_ptr().add(2 * j).cast()) };
        sum = _mm256_add_epi32(sum, _mm256_madd_epi16(samples, coefficients[j]));
    }
    sum
}

/// Calls `group(t)` for the start `t` of each group of eight residuals out of `n`, `n` at
/// least 8: every eighth, and a last group that ends at the end, overlapping the one before
/// it if `n` is not a multiple of 8 (the overlap is computed twice, to the same values).
#[inline(always)]
fn for_groups_of_eight(n: usize, mut group: impl FnMut(usize)) {
    debug_assert!(n >= 8);
    let mut t = 0;
    while t + 8 <= n {
        group(t);
        t += 8;
    }
    if t < n {
        group(n - 8);
    }
}

/// [`lpc::compute_residual_from_qlp_coefficients`] for samples and coefficients that fit in
/// 16 bits, with `K` pairs of coefficients (an order of `2 * K - 1` or `2 * K`). `data` is
/// the signal from the first sample to predict; `pairs` is the pairs from `2 * K` before it.
///
/// `vpmaddwd` and the additions wrap as the portable routine's 32-bit arithmetic does, so the
/// sums are the same numbers.
#[target_feature(enable = "avx2")]
fn residual_pairs<const K: usize>(
    pairs: &[i32],
    data: &[i32],
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: usize,
    shift: u32,
    residual: &mut [i32],
) {
    let n = residual.len();
    let (pairs, data) = (&pairs[..n + 2 * K - 2], &data[..n]);
    let coefficients = coefficient_pairs::<K>(qlp_coeff, order);
    let shift = _mm_cvtsi32_si128(shift as i32);
    for_groups_of_eight(n, |t| {
        let sum = pair_sums::<K>(&pairs[t..t + 2 * K + 6], &coefficients);
        let prediction = _mm256_sra_epi32(sum, shift);
        let samples = load_epi32(data[t..t + 8].try_into().unwrap());
        store_epi32((&mut residual[t..t + 8]).try_into().unwrap(), _mm256_sub_epi32(samples, prediction));
    });
}

/// The residual with the prediction summed in 64 bits, for samples cut in two parts, with
/// `K` pairs of coefficients. The residuals are written as the low 32 bits of their values.
/// With `CHECK`, returns false if a residual may be outside the range the encoder accepts
/// (above `i32::MIN`, up to `i32::MAX`), and true only if all are certainly inside; without,
/// returns true.
///
/// The caller has checked ([`split_is_exact`]) that the sums below fit in 32 bits. With `H`
/// and `L` the sums over the high and the low parts, the prediction sum is `4096 * H + L`,
/// which is `4096 * T + l` with `T = H + (L >> 12)` and `l` the low 12 bits of `L`. Shifted
/// right by `q` that is `T >> (q - 12)` if `q` is at least 12, since `l` is less than 4096,
/// and `(T << (12 - q)) + (l >> q)` otherwise.
#[target_feature(enable = "avx2")]
fn residual_split<const K: usize, const CHECK: bool>(
    pairs_high: &[i32],
    pairs_low: &[i32],
    data: &[i32],
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: usize,
    shift: u32,
    residual: &mut [i32],
) -> bool {
    const SPLIT: u32 = SignalForms::SPLIT_BITS;
    let n = residual.len();
    let (pairs_high, pairs_low, data) = (&pairs_high[..n + 2 * K - 2], &pairs_low[..n + 2 * K - 2], &data[..n]);
    let coefficients = coefficient_pairs::<K>(qlp_coeff, order);
    // The three shifts that make the prediction from T and l, for either case; a count of
    // 32 clears the lane.
    let (left, right, low_right) = if shift >= SPLIT { (0, shift - SPLIT, 32) } else { (SPLIT - shift, 0, shift) };
    let left = _mm_cvtsi32_si128(left as i32);
    let right = _mm_cvtsi32_si128(right as i32);
    let low_right = _mm_cvtsi32_si128(low_right as i32);
    let low_mask = _mm256_set1_epi32((1 << SPLIT) - 1);
    let minimum = _mm256_set1_epi32(i32::MIN);
    // Lanes whose sign bit is set mark a residual that may be out of range.
    let mut doubt = _mm256_setzero_si256();
    for_groups_of_eight(n, |t| {
        let high = pair_sums::<K>(&pairs_high[t..t + 2 * K + 6], &coefficients);
        let low = pair_sums::<K>(&pairs_low[t..t + 2 * K + 6], &coefficients);
        let top = _mm256_add_epi32(high, _mm256_srai_epi32::<{ SPLIT as i32 }>(low));
        let shifted = _mm256_sll_epi32(top, left);
        let prediction = _mm256_add_epi32(
            _mm256_sra_epi32(shifted, right),
            _mm256_srl_epi32(_mm256_and_si256(low, low_mask), low_right),
        );
        let samples = load_epi32(data[t..t + 8].try_into().unwrap());
        let difference = _mm256_sub_epi32(samples, prediction);
        store_epi32((&mut residual[t..t + 8]).try_into().unwrap(), difference);
        if CHECK {
            // The prediction itself is outside 32 bits if the left shift lost bits of T: then
            // shifting back does not give T, and the comparison leaves the lane clear.
            let kept = _mm256_cmpeq_epi32(_mm256_sra_epi32(shifted, left), top);
            let lost = _mm256_xor_si256(kept, _mm256_set1_epi32(-1));
            // The subtraction overflowed if the operands differ in sign and the result has
            // the sign of the prediction.
            let overflow = _mm256_and_si256(_mm256_xor_si256(samples, prediction), _mm256_xor_si256(samples, difference));
            let is_minimum = _mm256_cmpeq_epi32(difference, minimum);
            doubt = _mm256_or_si256(doubt, _mm256_or_si256(_mm256_or_si256(overflow, is_minimum), lost));
        }
    });
    !any_sign_bit(doubt)
}

/// Calls `$f::<K, ..>` for the number of coefficient pairs of the run-time `$order` (1 to 32).
macro_rules! by_pairs {
    ($f:ident, [$($extra:tt)*], $order:expr, $($arg:expr),*) => {
        match ($order + 1) / 2 {
            1 => $f::<1 $($extra)*>($($arg),*),
            2 => $f::<2 $($extra)*>($($arg),*),
            3 => $f::<3 $($extra)*>($($arg),*),
            4 => $f::<4 $($extra)*>($($arg),*),
            5 => $f::<5 $($extra)*>($($arg),*),
            6 => $f::<6 $($extra)*>($($arg),*),
            7 => $f::<7 $($extra)*>($($arg),*),
            8 => $f::<8 $($extra)*>($($arg),*),
            9 => $f::<9 $($extra)*>($($arg),*),
            10 => $f::<10 $($extra)*>($($arg),*),
            11 => $f::<11 $($extra)*>($($arg),*),
            12 => $f::<12 $($extra)*>($($arg),*),
            13 => $f::<13 $($extra)*>($($arg),*),
            14 => $f::<14 $($extra)*>($($arg),*),
            15 => $f::<15 $($extra)*>($($arg),*),
            _ => $f::<16 $($extra)*>($($arg),*),
        }
    };
}

/// What the pair kernels need of a call whatever the samples: at least eight residuals to
/// compute, an order in range, room in the signal for the oldest pair (one sample before the
/// first the predictor reads, if the order is odd), a shift a 32-bit lane can do, and
/// coefficients that fit in 16 bits.
fn pairs_apply(at: usize, data_len: u32, qlp_coeff: &[i32; MAX_LPC_ORDER], order: u32, lp_quantization: i32) -> bool {
    let order = order as usize;
    (1..=MAX_LPC_ORDER).contains(&order)
        && data_len >= 8
        && at >= 2 * ((order + 1) / 2)
        && (0..32).contains(&lp_quantization)
        && qlp_coeff[..order].iter().all(|&c| i32::from(c as i16) == c)
}

/// [`lpc::compute_residual_from_qlp_coefficients`].
#[allow(clippy::too_many_arguments)]
fn residual(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    forms: &mut SignalForms,
) {
    if pairs_apply(at, data_len, qlp_coeff, order, lp_quantization) {
        let (n, order) = (data_len as usize, order as usize);
        let end = at + n;
        forms_for_length(forms, end);
        if forms.narrow == lpc::FormState::NotMade {
            // SAFETY: needs AVX2; reachable only through the table `install` fills after
            // detecting it.
            unsafe { make_pairs(&signal[..end], forms) };
        }
        if forms.narrow == lpc::FormState::Made {
            let pairs = &forms.pairs[at - 2 * ((order + 1) / 2)..end];
            let (data, residual) = (&signal[at..end], &mut residual[..n]);
            let shift = lp_quantization as u32;
            // SAFETY: as above.
            unsafe { by_pairs!(residual_pairs, [], order, pairs, data, qlp_coeff, order, shift, residual) };
            return;
        }
    }
    residual_compiled(signal, at, data_len, qlp_coeff, order, lp_quantization, residual)
}

/// True if [`residual_split`] computes the 64-bit prediction sums exactly in its 32-bit lanes
/// for these coefficients, whatever the samples are within the magnitude the forms recorded.
///
/// With `A` the sum of the coefficients' magnitudes: a high part is at most `2^(bits - 12)`
/// in magnitude (or 1) and a low part at most 4095, so the sum over the high parts is at most
/// `A * 2^(bits - 12)`, that over the low parts `A * 4095`, and `T` (see [`residual_split`])
/// `A * (2^(bits - 12) + 1)`. All three must be below 2^31.
fn split_is_exact(forms: &SignalForms, qlp_coeff: &[i32; MAX_LPC_ORDER], order: usize) -> bool {
    let magnitudes: u64 = qlp_coeff[..order].iter().map(|&c| u64::from(c.unsigned_abs())).sum();
    let high_part = 1u64 << forms.magnitude_bits.saturating_sub(SignalForms::SPLIT_BITS);
    let limit = i32::MAX as u64;
    magnitudes * (high_part + 1) <= limit && magnitudes * ((1 << SignalForms::SPLIT_BITS) - 1) <= limit
}

/// The common part of the two 64-bit residual kernels: computes the residual with
/// [`residual_split`] if that is possible for this call. `None` if it is not; otherwise what
/// `residual_split` returned.
#[allow(clippy::too_many_arguments)]
fn residual_split_if_possible<const CHECK: bool>(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    forms: &mut SignalForms,
) -> Option<bool> {
    if !pairs_apply(at, data_len, qlp_coeff, order, lp_quantization) {
        return None;
    }
    let (n, order) = (data_len as usize, order as usize);
    let end = at + n;
    forms_for_length(forms, end);
    if forms.split == lpc::FormState::NotMade {
        // SAFETY: needs AVX2; reachable only through the table `install` fills after
        // detecting it.
        unsafe { make_split_pairs(&signal[..end], forms) };
    }
    if forms.split != lpc::FormState::Made || !split_is_exact(forms, qlp_coeff, order) {
        return None;
    }
    let first = at - 2 * ((order + 1) / 2);
    let (high, low) = (&forms.pairs_high[first..end], &forms.pairs_low[first..end]);
    let (data, residual) = (&signal[at..end], &mut residual[..n]);
    let shift = lp_quantization as u32;
    // SAFETY: as above.
    Some(unsafe { by_pairs!(residual_split, [, CHECK], order, high, low, data, qlp_coeff, order, shift, residual) })
}

/// [`lpc::compute_residual_from_qlp_coefficients_wide`].
#[allow(clippy::too_many_arguments)]
fn residual_wide(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    forms: &mut SignalForms,
) {
    let done =
        residual_split_if_possible::<false>(signal, at, data_len, qlp_coeff, order, lp_quantization, residual, forms);
    if done.is_none() {
        residual_wide_compiled(signal, at, data_len, qlp_coeff, order, lp_quantization, residual)
    }
}

/// [`lpc::compute_residual_from_qlp_coefficients_limit_residual`].
#[allow(clippy::too_many_arguments)]
fn residual_limit(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    forms: &mut SignalForms,
) -> bool {
    let done =
        residual_split_if_possible::<true>(signal, at, data_len, qlp_coeff, order, lp_quantization, residual, forms);
    // Where the kernel could not say that every residual fits, the portable routine decides.
    done == Some(true)
        || residual_limit_compiled(signal, at, data_len, qlp_coeff, order, lp_quantization, residual)
}

// ---------------------------------------------------------------------------------------
// Autocorrelation
// ---------------------------------------------------------------------------------------

/// Four doubles from an array.
#[target_feature(enable = "avx2")]
#[inline]
fn load_pd(values: &[f64; 4]) -> __m256d {
    // SAFETY: the pointer is to four readable doubles, and the load needs no alignment.
    unsafe { _mm256_loadu_pd(values.as_ptr()) }
}

/// The running sums of [`lpc::autocorrelation_head`] as `V` vectors: lane `k` of vector `v`
/// is the sum for lag `N - 1 - 4v - k`.
#[target_feature(enable = "avx2")]
#[inline]
fn sums_to_vectors<const V: usize, const N: usize>(sums: &[f64; N]) -> [__m256d; V] {
    std::array::from_fn(|v| load_pd(sums[4 * v..4 * v + 4].try_into().unwrap()))
}

/// The reverse of [`sums_to_vectors`], into `autoc[..lag]` by increasing lag.
#[target_feature(enable = "avx2")]
#[inline]
fn vectors_to_autoc<const V: usize, const N: usize>(acc: &[__m256d; V], lag: usize, autoc: &mut [f64]) {
    let mut sums = [0.0f64; N];
    for (v, lanes) in sums.chunks_exact_mut(4).enumerate() {
        // SAFETY: `lanes` is four writable doubles, and the store needs no alignment.
        unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), acc[v]) };
    }
    for (j, a) in autoc[..lag].iter_mut().enumerate() {
        *a = sums[N - 1 - j];
    }
}

/// One step of an autocorrelation: adds to the sum of every lag the product of the newest
/// sample, `window[N - 1]`, with the sample that lag before it. These are the additions of
/// the portable kernel ([`lpc::autocorrelation_kernel`]) in the same order for each lag, four
/// lags to a vector; a multiplication followed by an addition, not a fused multiply-add.
#[target_feature(enable = "avx2")]
#[inline]
fn autocorrelation_step<const V: usize, const N: usize>(acc: &mut [__m256d; V], window: &[f64; N]) {
    let d = _mm256_set1_pd(window[N - 1]);
    for v in 0..V {
        let samples = load_pd(window[4 * v..4 * v + 4].try_into().unwrap());
        acc[v] = _mm256_add_pd(acc[v], _mm256_mul_pd(d, samples));
    }
}

/// [`lpc::AutocorrelationFn`] with `V` vectors of four running sums (`N` is `4 * V`): for a
/// lag of up to `N`.
#[target_feature(enable = "avx2")]
fn autocorrelation_vectors<const V: usize, const N: usize>(data: &[f64], lag: u32, autoc: &mut [f64]) {
    const { assert!(N == 4 * V) };
    let lag = lag as usize;
    debug_assert!(lag <= N);
    let mut acc: [__m256d; V] = sums_to_vectors(&lpc::autocorrelation_head::<N>(data));
    for window in data.windows(N) {
        autocorrelation_step::<V, N>(&mut acc, window.try_into().unwrap());
    }
    vectors_to_autoc::<V, N>(&acc, lag, autoc);
}

/// [`autocorrelation_step`] for step `s` of a pass over a signal held twice: `first` is the
/// samples of the pass in the first copy, and `low` and `high` are the copies in which four
/// samples from 1 to 3, and from 5 to 7, past a multiple of eight lie within a cache line.
#[target_feature(enable = "avx2")]
#[inline]
fn autocorrelation_step_twinned<const V: usize, const N: usize, const W: usize>(
    acc: &mut [__m256d; V],
    first: &[f64; W],
    low: &[f64; W],
    high: &[f64; W],
    s: usize,
) {
    let d = _mm256_set1_pd(first[s + N - 1]);
    for v in 0..V {
        let at = s + 4 * v;
        let copy = match at % 8 {
            0 | 4 => first,
            1..=3 => low,
            _ => high,
        };
        let samples = load_pd(copy[at..at + 4].try_into().unwrap());
        acc[v] = _mm256_add_pd(acc[v], _mm256_mul_pd(d, samples));
    }
}

/// True if a signal and its twin are where [`lpc::Windowed`] says it puts them: at a
/// multiple of 64 bytes, and 32 bytes off one. (If they were not, the kernel would only be
/// slower: it reads the same samples from either.)
fn twin_is_in_place(signal: &[f64], twin: &[f64]) -> bool {
    signal.as_ptr() as usize % 64 == 0 && twin.as_ptr() as usize % 64 == 32 && signal.len() == twin.len()
}

/// How many steps of a pair of autocorrelations go before each of the eight groups of an MD5
/// block's steps, when `available` steps are left and `blocks` blocks are waiting.
///
/// A group takes about 36 cycles and a step of the pair 4 to 9, so with four steps to a group
/// the hash sets the pace and the autocorrelation rides along, and with eight it is the
/// other way round. Fewer than four would only slow the autocorrelation down; more than
/// eight would leave the hash idle. Between the two, the blocks are spread over the steps
/// there are.
#[inline]
fn steps_per_group(available: usize, blocks: usize) -> usize {
    (available / (8 * blocks.max(1))).clamp(4, 8)
}

/// [`lpc::AutocorrelationPairFn`] with `V` vectors of four running sums for each signal.
///
/// Each sum is a chain of additions that cannot go faster than one addition's latency per
/// sample, which leaves the multipliers and adders idle most of the time. Two signals side by
/// side fill that time.
///
/// What then holds the loop back is loading the samples: four at a time from every position,
/// and three such loads in eight straddle two cache lines. Where the signals come with a
/// twin ([`lpc::Windowed`]) each load is made from the copy in which it does not. The loop
/// takes `P` samples a pass (`W` is `N + P - 1`, the samples a pass reads), 4 or 8: with 8
/// the choice of copy is fixed for each load, with 4 it swaps from pass to pass. Which is
/// faster depends on what the compiler makes of it, and was measured for each `V`.
///
/// All of this leaves the integer side of the processor with nothing to do, and that is
/// where MD5 runs. While `md5` has whole blocks waiting, the loop puts the eight groups of a
/// block's steps ([`md5::x86`]) between its own steps, a few to each group. The two then
/// take about as long together as the longer takes alone (Zen 4: for a block of 16-bit
/// stereo, the hash and the first call's autocorrelations in the time of the hash). The
/// steps that go with the hash read the first copies only: choosing between the copies takes
/// integer instructions, which is what the hash is short of, and with them a quarter of the
/// gain went.
#[target_feature(enable = "avx2")]
fn autocorrelation_pair_vectors<const V: usize, const N: usize, const P: usize, const W: usize>(
    a: &lpc::Windowed,
    b: &lpc::Windowed,
    lag: u32,
    autoc_a: &mut [f64],
    autoc_b: &mut [f64],
    mut md5: Option<&mut md5::Deferred<'_>>,
) {
    const { assert!(N == 4 * V && (P == 4 || P == 8) && W == N + P - 1) };
    let lag = lag as usize;
    debug_assert!(lag <= N);
    let (data_a, data_b) = (a.signal(), b.signal());
    let mut acc_a: [__m256d; V] = sums_to_vectors(&lpc::autocorrelation_head::<N>(data_a));
    let mut acc_b: [__m256d; V] = sums_to_vectors(&lpc::autocorrelation_head::<N>(data_b));
    // The windows of N samples both signals have: first those that make whole passes over
    // the twinned copies, then the others; then the rest of the longer signal.
    let windows = |data: &[f64]| (data.len() + 1).saturating_sub(N);
    let common = windows(data_a).min(windows(data_b));
    let mut done = 0;

    // Steps `$from..$to` of both signals from the twinned copies; both are multiples of P.
    // (Macros, not closures: the sums must stay in registers through every copy of the loop.)
    macro_rules! twinned_steps {
        ($twin_a:ident, $twin_b:ident, $from:expr, $to:expr) => {
            for pass in $from / P..$to / P {
                let t = pass * P;
                let first_a: &[f64; W] = data_a[t..t + W].try_into().unwrap();
                let first_b: &[f64; W] = data_b[t..t + W].try_into().unwrap();
                let twin_a: &[f64; W] = $twin_a[t..t + W].try_into().unwrap();
                let twin_b: &[f64; W] = $twin_b[t..t + W].try_into().unwrap();
                // A pass starts at a multiple of eight samples in the first copy, or (every
                // other pass of four) four past one, where the two copies change roles.
                let (low_a, high_a, low_b, high_b) =
                    if t % 8 == 0 { (first_a, twin_a, first_b, twin_b) } else { (twin_a, first_a, twin_b, first_b) };
                for s in 0..P {
                    autocorrelation_step_twinned::<V, N, W>(&mut acc_a, first_a, low_a, high_a, s);
                    autocorrelation_step_twinned::<V, N, W>(&mut acc_b, first_b, low_b, high_b, s);
                }
            }
        };
    }
    // Steps `$from..$to` of both signals from their first copies.
    macro_rules! plain_steps {
        ($from:expr, $to:expr) => {
            let both = data_a[$from..$to + N - 1].windows(N).zip(data_b[$from..$to + N - 1].windows(N));
            for (window_a, window_b) in both {
                autocorrelation_step::<V, N>(&mut acc_a, window_a.try_into().unwrap());
                autocorrelation_step::<V, N>(&mut acc_b, window_b.try_into().unwrap());
            }
        };
    }

    // As many of the steps as there are MD5 blocks to go with them: before each group of a
    // block's steps, `unit` steps of the autocorrelations. The hash's words stay in registers
    // from block to block. This leaves `done` a multiple of eight, where a pass over the
    // twinned copies can start.
    if let Some(md5) = md5.as_deref_mut() {
        let (blocks, mut state) = md5.waiting();
        let unit = steps_per_group(common, blocks.len());
        let mut taken = 0;
        while done + 8 * unit <= common {
            let Some(block) = blocks.get(taken) else { break };
            let mut words = state;
            macro_rules! then_group {
                ($group:ident) => {{
                    plain_steps!(done, done + unit);
                    done += unit;
                    md5::x86::$group(&mut words, block);
                }};
            }
            then_group!(group_0);
            then_group!(group_1);
            then_group!(group_2);
            then_group!(group_3);
            then_group!(group_4);
            then_group!(group_5);
            then_group!(group_6);
            then_group!(group_7);
            for (state, word) in state.iter_mut().zip(words) {
                *state = state.wrapping_add(word);
            }
            taken += 1;
        }
        md5.taken(taken, state);
    }

    if let (Some(twin_a), Some(twin_b)) = (a.twin(), b.twin()) {
        if twin_is_in_place(data_a, twin_a) && twin_is_in_place(data_b, twin_b) {
            let whole = common / P * P;
            twinned_steps!(twin_a, twin_b, done, whole);
            done = done.max(whole);
        }
    }
    if common > done {
        plain_steps!(done, common);
    }
    for window in data_a[common.min(data_a.len())..].windows(N) {
        autocorrelation_step::<V, N>(&mut acc_a, window.try_into().unwrap());
    }
    for window in data_b[common.min(data_b.len())..].windows(N) {
        autocorrelation_step::<V, N>(&mut acc_b, window.try_into().unwrap());
    }
    vectors_to_autoc::<V, N>(&acc_a, lag, autoc_a);
    vectors_to_autoc::<V, N>(&acc_b, lag, autoc_b);
}

/// Defines the kernels for `$v` vectors (`$n` lags): for one signal, and where a pass is
/// given (`$p` samples, reading `$w`), for two.
macro_rules! autocorrelation_entry {
    ($single:ident = $v:literal, $n:literal) => {
        fn $single(data: &[f64], lag: u32, autoc: &mut [f64]) {
            // SAFETY: needs AVX2; reachable only through the table `install` fills after
            // detecting it.
            unsafe { autocorrelation_vectors::<$v, $n>(data, lag, autoc) }
        }
    };
    ($single:ident, $pair:ident = $v:literal, $n:literal, $p:literal, $w:literal) => {
        autocorrelation_entry!($single = $v, $n);

        fn $pair(
            a: &lpc::Windowed,
            b: &lpc::Windowed,
            lag: u32,
            autoc_a: &mut [f64],
            autoc_b: &mut [f64],
            md5: Option<&mut md5::Deferred<'_>>,
        ) {
            // SAFETY: needs AVX2; reachable only through the table `install` fills after
            // detecting it.
            unsafe { autocorrelation_pair_vectors::<$v, $n, $p, $w>(a, b, lag, autoc_a, autoc_b, md5) }
        }
    };
}

// Two signals at once need twice the running sums, and there are sixteen vector registers:
// above four vectors a signal, they go one after the other.
autocorrelation_entry!(autocorrelation_4, autocorrelation_pair_4 = 1, 4, 4, 7);
autocorrelation_entry!(autocorrelation_8, autocorrelation_pair_8 = 2, 8, 4, 11);
autocorrelation_entry!(autocorrelation_12, autocorrelation_pair_12 = 3, 12, 4, 15);
autocorrelation_entry!(autocorrelation_16, autocorrelation_pair_16 = 4, 16, 4, 19);
autocorrelation_entry!(autocorrelation_20 = 5, 20);
autocorrelation_entry!(autocorrelation_24 = 6, 24);
autocorrelation_entry!(autocorrelation_28 = 7, 28);
autocorrelation_entry!(autocorrelation_32 = 8, 32);
autocorrelation_entry!(autocorrelation_36 = 9, 36);

/// Whether the encoder should give the pair kernel for `max_lag` its signals twice. Inside
/// the encoder (Zen 4) the second copies paid for themselves only with four vectors a signal,
/// a lag of 13 to 16: levels 7 and 8 were 1.5 to 3.5% faster for them. With fewer vectors
/// the kernel alone was 14 to 34% faster with them, but the encoder as a whole was not.
fn autocorrelation_pair_wants_twins(max_lag: u32) -> bool {
    (13..=16).contains(&max_lag)
}

/// The kernels for an encoder whose largest lag is `max_lag` (at most 33): one signal at a
/// time, and two at a time where the processor has the registers for it.
fn autocorrelation_kernels(max_lag: u32) -> (lpc::AutocorrelationFn, Option<lpc::AutocorrelationPairFn>) {
    match max_lag {
        0..=4 => (autocorrelation_4, Some(autocorrelation_pair_4)),
        5..=8 => (autocorrelation_8, Some(autocorrelation_pair_8)),
        9..=12 => (autocorrelation_12, Some(autocorrelation_pair_12)),
        13..=16 => (autocorrelation_16, Some(autocorrelation_pair_16)),
        17..=20 => (autocorrelation_20, None),
        21..=24 => (autocorrelation_24, None),
        25..=28 => (autocorrelation_28, None),
        29..=32 => (autocorrelation_32, None),
        _ => (autocorrelation_36, None),
    }
}

// ---------------------------------------------------------------------------------------
// Rice coding
// ---------------------------------------------------------------------------------------

/// The longest symbol [`write_rice`] writes: two of them and seven waiting bits fit in a
/// 64-bit word.
const RICE_MAX_SYMBOL_BITS: u32 = 28;
/// The most bytes a group of eight symbols can advance the output: four pairs of at most 56
/// bits, each going out with up to 7 bits that were waiting.
const RICE_GROUP_MAX_BYTES: usize = 4 * 7;

/// A [`RiceKernel`](super::super::bitwriter::RiceKernel): writes the symbols eight at a time,
/// as long as none of the eight is longer than [`RICE_MAX_SYMBOL_BITS`], and leaves the rest
/// to the caller.
///
/// A symbol is its value's high part in unary and its low `parameter` bits: as a number, a
/// one followed by the low bits, with a length of high part + 1 + `parameter`. The eight
/// numbers and lengths are computed in one go, joined two and two into four of at most 56
/// bits, and those are appended to the stream one after the other.
fn write_rice(vals: &[i32], parameter: u32, out: &mut [u8], accum: &mut u64, bits: &mut u32) -> (usize, usize) {
    // SAFETY: needs AVX2 and BMI2; reachable only through the table `install` fills after
    // detecting them.
    unsafe { write_rice_groups(vals, parameter, out, accum, bits) }
}

#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
fn write_rice_groups(vals: &[i32], parameter: u32, out: &mut [u8], accum: &mut u64, bits: &mut u32) -> (usize, usize) {
    if parameter >= RICE_MAX_SYMBOL_BITS {
        return (0, 0);
    }
    debug_assert!(*bits < 8);
    // Each group needs room for its bytes and for the word that is stored whole.
    let groups = (vals.len() / 8).min(out.len().saturating_sub(8) / RICE_GROUP_MAX_BYTES);
    let shift = _mm_cvtsi32_si128(parameter as i32);
    let stop_bit = _mm256_set1_epi32(1 << parameter);
    let low_mask = _mm256_set1_epi32((1 << parameter) - 1);
    let low_and_stop_bits = _mm256_set1_epi32(parameter as i32 + 1);
    let max_high = _mm256_set1_epi32((RICE_MAX_SYMBOL_BITS - parameter - 1) as i32);
    let first_of_pair = _mm256_set1_epi64x(0xffff_ffff);

    let (mut acc, mut waiting, mut pos) = (*accum, *bits, 0usize);
    let mut symbols = 0;
    // What the stores below rely on: a group moves `pos` on by at most RICE_GROUP_MAX_BYTES.
    debug_assert!(groups * RICE_GROUP_MAX_BYTES + 8 <= out.len() || groups == 0);
    for group in vals.chunks_exact(8).take(groups) {
        let v = load_epi32(group.try_into().unwrap());
        // fold signed to unsigned; actual formula is: negative(v)? -2v-1 : 2v
        let folded = _mm256_xor_si256(_mm256_add_epi32(v, v), _mm256_srai_epi32::<31>(v));
        let high = _mm256_srl_epi32(folded, shift);
        // (an unsigned comparison: a lane is equal to the smaller of itself and the limit)
        let short_enough = _mm256_cmpeq_epi32(_mm256_min_epu32(high, max_high), high);
        if _mm256_movemask_epi8(short_enough) != -1 {
            break;
        }
        let code = _mm256_or_si256(_mm256_and_si256(folded, low_mask), stop_bit);
        let length = _mm256_add_epi32(high, low_and_stop_bits);
        // Two symbols to a 64-bit lane: the first (the low half) moved up by the length of
        // the second, the second below it.
        let second_length = _mm256_srli_epi64::<32>(length);
        let pair = _mm256_or_si256(
            _mm256_sllv_epi64(_mm256_and_si256(code, first_of_pair), second_length),
            _mm256_srli_epi64::<32>(code),
        );
        let pair_length = _mm256_add_epi64(_mm256_and_si256(length, first_of_pair), second_length);
        let mut pairs = [0u64; 4];
        let mut lengths = [0u64; 4];
        // SAFETY: each array is 32 writable bytes, and the stores need no alignment.
        unsafe {
            _mm256_storeu_si256(pairs.as_mut_ptr().cast(), pair);
            _mm256_storeu_si256(lengths.as_mut_ptr().cast(), pair_length);
        }
        for (&pair, &length) in pairs.iter().zip(&lengths) {
            // at most 7 bits waiting and 56 new ones
            acc = (acc << length) | pair;
            waiting += length as u32;
            // the waiting bits at the top of a word, as the bytes of the stream
            let word = (acc << (64 - waiting)).to_be_bytes();
            debug_assert!(length <= 2 * u64::from(RICE_MAX_SYMBOL_BITS) && pos + 8 <= out.len());
            // SAFETY: the eight bytes at `pos` are inside `out`. A pair is at most 56 bits
            // (each symbol was checked against RICE_MAX_SYMBOL_BITS) and at most 7 were
            // waiting, so each of the four pairs of a group moves `pos` on by at most 7:
            // after g whole groups `pos` is at most 28 * g, within this group at most 21 more
            // before the last store, and `groups` was chosen so that 28 * groups + 8 is no
            // more than the length of `out`. The store needs no alignment. (With a bounds
            // check here instead, level 0 was measured 1 to 2% slower on 24-bit audio.)
            unsafe { out.as_mut_ptr().add(pos).cast::<[u8; 8]>().write_unaligned(word) };
            pos += (waiting / 8) as usize;
            waiting &= 7;
        }
        symbols += 8;
    }
    *accum = acc;
    *bits = waiting;
    (symbols, pos)
}

#[cfg(test)]
mod tests {
    use super::super::super::bitwriter::BitWriter;
    use super::*;

    /// True (with a notice) if this processor cannot run the kernels: nothing to test.
    fn no_avx2() -> bool {
        let mut kernels = Kernels::scalar(8);
        install(&mut kernels, 8);
        let missing = kernels.write_rice.is_none();
        if missing {
            eprintln!("notice: this processor has no AVX2; the AVX2 kernels are not tested");
        }
        missing
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// A value of `bits` bits, signed: now and then one of the two extremes.
        fn sample(&mut self, bits: u32) -> i32 {
            let r = self.next();
            match r % 13 {
                0 => i32::MIN >> (32 - bits),
                1 => i32::MAX >> (32 - bits),
                _ => ((r >> 8) as i32) >> (32 - bits),
            }
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Windowed signals as the encoder makes them: 16, 24 or 33-bit samples under a window,
    /// each an `f32` held in an `f64`, with zeros, tiny values and both extremes among them.
    fn windowed(len: usize, kind: usize, rng: &mut Rng) -> Vec<f64> {
        (0..len)
            .map(|i| {
                let window = match kind % 3 {
                    0 => 0.5f32 - 0.5 * (i as f32 * 0.013).cos(),
                    1 => 1.0,
                    _ => (rng.next() % 1000) as f32 / 999.0,
                };
                let sample = match kind / 3 {
                    0 => rng.sample(16) as f32,
                    1 => rng.sample(24) as f32,
                    2 => (i64::from(rng.sample(32)) * 2) as f32,
                    _ => [0.0f32, -0.0, 1.0e-30, -4.0e9, 4.0e9, 1.0][rng.below(6)],
                };
                f64::from(sample * window)
            })
            .collect()
    }

    /// A signal as the encoder hands it to the pair kernels, with or without its twin.
    fn held(data: &[f64], twin: bool) -> lpc::Windowed {
        let mut windowed = lpc::Windowed::new(data.len() + data.len() % 3);
        windowed.fill(twin, |out| {
            out[..data.len()].copy_from_slice(data);
            data.len()
        });
        assert_eq!(windowed.signal(), data);
        if let Some(copy) = windowed.twin() {
            assert_eq!(copy, data);
            // or the kernel would quietly take its slower way
            assert!(twin_is_in_place(windowed.signal(), copy));
        }
        assert_eq!(windowed.twin().is_some(), twin);
        windowed
    }

    #[test]
    fn autocorrelation_kernels_match_the_portable_ones() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let lengths: Vec<usize> = (0..=75).chain([127, 128, 129, 1000, 1365, 2048, 4096, 4097]).collect();
        for max_order in 0..=32u32 {
            let max_lag = max_order + 1;
            let (single, pair) = autocorrelation_kernels(max_lag);
            let portable = lpc::autocorrelation_kernel(max_lag);
            for (case, &len) in lengths.iter().enumerate() {
                let kind = (case + max_order as usize) % 12;
                let a = windowed(len, kind, &mut rng);
                // the second signal of a pair: the same length or another
                let other = if case % 3 == 0 { lengths[rng.below(lengths.len())] } else { len };
                let b = windowed(other, (kind + 5) % 12, &mut rng);
                // every lag the kernel may be asked for with this signal, or a sample of them
                let lags: Vec<u32> = if len <= 75 { (1..=max_lag).collect() } else { vec![1, max_lag] };
                for lag in lags {
                    let mut want_a = [f64::NAN; 36];
                    let mut want_b = [f64::NAN; 36];
                    portable(&a, lag, &mut want_a);
                    portable(&b, lag, &mut want_b);
                    let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
                    let lag_len = lag as usize;

                    let mut got = [f64::NAN; 36];
                    single(&a, lag, &mut got);
                    assert_eq!(bits(&got[..lag_len]), bits(&want_a[..lag_len]), "single: order {max_order} len {len} lag {lag}");

                    let Some(pair) = pair else { continue };
                    // with the twins, without, and with one only (which is as without)
                    for (twin_a, twin_b) in [(true, true), (false, false), (true, false)] {
                        let mut got_a = [f64::NAN; 36];
                        let mut got_b = [f64::NAN; 36];
                        pair(&held(&a, twin_a), &held(&b, twin_b), lag, &mut got_a, &mut got_b, None);
                        assert_eq!(
                            bits(&got_a[..lag_len]),
                            bits(&want_a[..lag_len]),
                            "pair, first: order {max_order} lens {len} {other} lag {lag} twins {twin_a} {twin_b}"
                        );
                        assert_eq!(
                            bits(&got_b[..lag_len]),
                            bits(&want_b[..lag_len]),
                            "pair, second: order {max_order} lens {len} {other} lag {lag} twins {twin_a} {twin_b}"
                        );
                    }
                }
            }
        }
    }

    /// The pair kernels hash what they are given between their steps: the sums and the hash
    /// must both come out as they do apart.
    #[test]
    fn autocorrelation_with_md5_changes_neither() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(11);
        let bytes: Vec<u8> = (0..40_000).map(|_| rng.next() as u8).collect();
        let hash = |data: &[u8]| {
            let mut md5 = md5::Md5::new();
            md5.update(data);
            md5.finalize()
        };
        for max_lag in [3u32, 7, 9, 13, 16] {
            let pair = autocorrelation_kernels(max_lag).1.unwrap();
            for (len_a, len_b) in [(4096usize, 4096usize), (4096, 1365), (700, 2048), (40, 40), (16, 300)] {
                let (a, b) = (windowed(len_a, len_a % 3, &mut rng), windowed(len_b, len_b % 3, &mut rng));
                for twin in [false, true] {
                    let (a, b) = (held(&a, twin), held(&b, twin));
                    let mut want = ([0f64; 36], [0f64; 36]);
                    pair(&a, &b, max_lag, &mut want.0, &mut want.1, None);
                    // Few blocks, as many as the kernel can take, and more than that; with
                    // and without a block already begun.
                    for (before, len) in [(0usize, 0usize), (0, 64), (5, 1000), (0, 4096), (64, 16_384), (33, 39_000)] {
                        let mut md5 = md5::Md5::new();
                        md5.update(&bytes[..before]);
                        let mut deferred = md5.defer(&bytes[before..before + len]);
                        let waiting = deferred.blocks();
                        let mut got = ([0f64; 36], [0f64; 36]);
                        pair(&a, &b, max_lag, &mut got.0, &mut got.1, Some(&mut deferred));
                        let left = deferred.blocks();
                        drop(deferred);
                        let what = format!("lag {max_lag}, lengths {len_a} and {len_b}, twins {twin}, {len} bytes after {before}");
                        assert_eq!(got.0[..max_lag as usize], want.0[..max_lag as usize], "first signal: {what}");
                        assert_eq!(got.1[..max_lag as usize], want.1[..max_lag as usize], "second signal: {what}");
                        assert_eq!(md5.finalize(), hash(&bytes[..before + len]), "hash: {what}");
                        // Signals this long have room for at least a block's worth of steps.
                        if len_a.min(len_b) >= 700 && waiting > 0 {
                            assert!(left < waiting, "nothing was hashed: {what}");
                        }
                    }
                }
            }
        }
    }

    /// Not a test: prints how long the pair kernels take with and without the twins, and
    /// with the MD5 of a block of 16-bit stereo to hash alongside (16,384 bytes to 4,096
    /// steps, as the encoder's first call of a frame has it).
    /// `cargo test --release autocorrelation_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn autocorrelation_timing() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(5);
        let (n, repeats) = (4096usize, 4000usize);
        let (a, b) = (windowed(n, 0, &mut rng), windowed(n, 0, &mut rng));
        let bytes: Vec<u8> = (0..4 * n).map(|_| rng.next() as u8).collect();
        let best = |run: &mut dyn FnMut()| {
            let mut best = f64::INFINITY;
            for _ in 0..7 {
                let start = std::time::Instant::now();
                for _ in 0..repeats / 7 {
                    run();
                }
                best = best.min(start.elapsed().as_secs_f64() * 1e9 / (repeats / 7) as f64);
            }
            best
        };
        let hash_alone = best(&mut || {
            let mut md5 = md5::Md5::new();
            md5.update(std::hint::black_box(&bytes));
            std::hint::black_box(md5.finalize());
        });
        println!("MD5 of {} bytes alone: {:.0} ns", bytes.len(), hash_alone);
        for max_lag in [7u32, 9, 13] {
            let (_, pair) = autocorrelation_kernels(max_lag);
            let pair = pair.unwrap();
            for twin in [false, true] {
                let (a, b) = (held(&a, twin), held(&b, twin));
                let mut out = ([0f64; 36], [0f64; 36]);
                let alone = best(&mut || {
                    pair(std::hint::black_box(&a), std::hint::black_box(&b), max_lag, &mut out.0, &mut out.1, None);
                });
                let mut left = 0;
                let together = best(&mut || {
                    let mut md5 = md5::Md5::new();
                    let mut deferred = md5.defer(std::hint::black_box(&bytes));
                    pair(std::hint::black_box(&a), std::hint::black_box(&b), max_lag, &mut out.0, &mut out.1, Some(&mut deferred));
                    left = deferred.blocks();
                    drop(deferred);
                    std::hint::black_box(md5.finalize());
                });
                println!(
                    "lag {max_lag:2} twins {twin:5}: {:.3} ns a sample alone ({alone:.0} ns); with the MD5 {together:.0} ns against {:.0} ns apart: {:.0}% saved, {left} blocks left to the caller",
                    alone / (2 * n) as f64,
                    alone + hash_alone,
                    100.0 * (1.0 - together / (alone + hash_alone)),
                );
            }
        }
    }

    #[test]
    fn autocorrelation_kernels_match_the_c_routine() {
        if no_avx2() {
            return;
        }
        // the port of the C function works on the f32 values themselves
        let mut rng = Rng(77);
        for len in [33usize, 64, 500, 4096] {
            for kind in 0..9 {
                let wide = windowed(len, kind, &mut rng);
                let narrow: Vec<f32> = wide.iter().map(|&v| v as f32).collect();
                for max_lag in [1u32, 7, 9, 13, 16, 17, 33] {
                    let mut want = [f64::NAN; 36];
                    lpc::compute_autocorrelation(&narrow, max_lag, &mut want);
                    let (single, pair) = autocorrelation_kernels(max_lag);
                    let mut got = [f64::NAN; 36];
                    let mut twin = [f64::NAN; 36];
                    match pair {
                        Some(pair) => pair(&held(&wide, true), &held(&wide, true), max_lag, &mut got, &mut twin, None),
                        None => single(&wide, max_lag, &mut got),
                    }
                    for k in 0..max_lag as usize {
                        assert_eq!(got[k].to_bits(), want[k].to_bits(), "len {len} kind {kind} lag {max_lag} at {k}");
                        if pair.is_some() {
                            assert_eq!(twin[k].to_bits(), want[k].to_bits());
                        }
                    }
                }
            }
        }
    }

    /// Signals for the residual kernels: `bits`-bit samples of several characters.
    fn signal(len: usize, bits: u32, kind: usize, rng: &mut Rng) -> Vec<i32> {
        (0..len)
            .map(|i| match kind % 4 {
                0 => rng.sample(bits),
                // full-scale alternation: the largest sums
                1 => {
                    if i % 2 == 0 {
                        i32::MAX >> (32 - bits)
                    } else {
                        i32::MIN >> (32 - bits)
                    }
                }
                2 => [i32::MIN >> (32 - bits), i32::MAX >> (32 - bits), -1, 0, 1][rng.below(5)],
                // quiet
                _ => rng.sample(bits.min(6)),
            })
            .collect()
    }

    /// Predictors: `precision`-bit coefficients of several characters.
    fn coefficients(order: usize, precision: u32, kind: usize, rng: &mut Rng) -> [i32; MAX_LPC_ORDER] {
        let (min, max) = (i32::MIN >> (32 - precision), i32::MAX >> (32 - precision));
        let mut qlp = [0i32; MAX_LPC_ORDER];
        for (j, q) in qlp[..order].iter_mut().enumerate() {
            *q = match kind % 4 {
                0 => rng.sample(precision),
                1 => {
                    if j % 2 == 0 {
                        min
                    } else {
                        max
                    }
                }
                2 => [max, min, 1, -1, 0][rng.below(5)],
                // small, as for a predictor that works
                _ => rng.sample(precision) >> 6,
            };
        }
        qlp
    }

    #[test]
    fn residual_kernels_match_the_portable_ones() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut forms = SignalForms::default();
        let mut pair_kernel_used = 0;
        let mut split_kernel_used = 0;
        for order in 1..=32usize {
            for bits in [8u32, 16, 17, 20, 24, 25, 28, 29, 32] {
                for case in 0..24 {
                    let prefix = [0usize, 1, 4][case % 3];
                    let n = match case % 6 {
                        0 => rng.below(8),
                        1 => 8 + rng.below(9),
                        2 => 17 + rng.below(50),
                        3 => 4096 - order,
                        _ => 100 + rng.below(400),
                    };
                    let at = prefix + order;
                    let data = signal(at + n + 1, bits, case / 6, &mut rng);
                    let precision = [5u32, 12, 15, 16, 17][rng.below(5)];
                    let qlp = coefficients(order, precision, rng.below(4), &mut rng);
                    let shift = if case % 5 == 0 { rng.below(32) as i32 } else { rng.below(16) as i32 };
                    let (order32, n32) = (order as u32, n as u32);

                    // the 32-bit routine
                    let mut want = vec![7i32; n + 3];
                    let mut got = vec![7i32; n + 3];
                    lpc::compute_residual_from_qlp_coefficients_inline(&data, at, n32, &qlp, order32, shift, &mut want);
                    forms.reset();
                    for _ in 0..2 {
                        // twice: the second call finds the forms made
                        residual(&data, at, n32, &qlp, order32, shift, &mut got, &mut forms);
                        assert_eq!(got, want, "32-bit: order {order} bits {bits} case {case} n {n} shift {shift}");
                    }
                    pair_kernel_used += usize::from(forms.narrow == lpc::FormState::Made);

                    // the 64-bit routine
                    lpc::compute_residual_from_qlp_coefficients_wide_inline(&data, at, n32, &qlp, order32, shift, &mut want);
                    forms.reset();
                    for _ in 0..2 {
                        residual_wide(&data, at, n32, &qlp, order32, shift, &mut got, &mut forms);
                        assert_eq!(got, want, "64-bit: order {order} bits {bits} case {case} n {n} shift {shift}");
                    }
                    split_kernel_used += usize::from(forms.split == lpc::FormState::Made && split_is_exact(&forms, &qlp, order));

                    // the 64-bit routine that checks the range
                    let fits = lpc::compute_residual_from_qlp_coefficients_limit_residual_inline(
                        &data, at, n32, &qlp, order32, shift, &mut want,
                    );
                    forms.reset();
                    for _ in 0..2 {
                        let ok = residual_limit(&data, at, n32, &qlp, order32, shift, &mut got, &mut forms);
                        assert_eq!(ok, fits, "limit: order {order} bits {bits} case {case} n {n} shift {shift}");
                        if ok {
                            assert_eq!(got, want, "limit: order {order} bits {bits} case {case} n {n} shift {shift}");
                        }
                    }
                }
            }
        }
        // the test is of the kernels, not only of their fallbacks
        assert!(pair_kernel_used > 500, "{pair_kernel_used}");
        assert!(split_kernel_used > 1000, "{split_kernel_used}");
    }

    #[test]
    fn residual_range_check_at_the_limits() {
        if no_avx2() {
            return;
        }
        let mut forms = SignalForms::default();
        // Predictions of about 2^31 - 2^16 and their negatives, from samples and coefficients
        // the split kernel takes, and around them the samples whose residual is at one end of
        // the range. `(order, shift, sample before, prediction)`:
        let big = (1 << 27) - 1;
        let setups = [
            // below the split point: one coefficient, a sample of 65536 << shift
            (1usize, 0i32, 65536i32, 2_147_418_112i64),
            (1, 5, 65536 << 5, 2_147_418_112),
            (1, 10, 65536 << 10, 2_147_418_112),
            (1, 0, -65536, -2_147_418_112),
            (1, 11, -65536 << 11, -2_147_418_112),
            // at the split point: two coefficients on the largest samples
            (2, 12, big, 2_147_418_096),
            (2, 12, -big - 1, -2_147_418_112),
        ];
        for (order, shift, before, prediction) in setups {
            let mut qlp = [0i32; MAX_LPC_ORDER];
            qlp[..order].fill(32767);
            for offset in -2i64..=2 {
                for end in [i64::from(i32::MIN), i64::from(i32::MAX)] {
                    // the sample whose residual is `end + offset`
                    let sample = end + offset + prediction;
                    if i32::try_from(sample).is_err() || sample.abs() >= 1 << 27 {
                        continue;
                    }
                    let fits = offset + end > i64::from(i32::MIN) && offset + end <= i64::from(i32::MAX);
                    for lane in 0..11usize {
                        // Zeros but for one prediction. (The residuals after it, predicted
                        // from these samples, are large but inside the range.)
                        let mut data = vec![0i32; 24];
                        data[2 + lane - order..2 + lane].fill(before);
                        data[2 + lane] = sample as i32;
                        let n = 20u32;
                        let what = format!("order {order} shift {shift} residual {} lane {lane}", end + offset);
                        let mut want = vec![0i32; n as usize];
                        let mut got = vec![0i32; n as usize];
                        let expect = lpc::compute_residual_from_qlp_coefficients_limit_residual_inline(
                            &data, 2, n, &qlp, order as u32, shift, &mut want,
                        );
                        assert_eq!(expect, fits, "{what}");
                        forms.reset();
                        let ok = residual_limit(&data, 2, n, &qlp, order as u32, shift, &mut got, &mut forms);
                        assert!(forms.split == lpc::FormState::Made && split_is_exact(&forms, &qlp, order), "{what}");
                        assert_eq!(ok, fits, "{what}");
                        if ok {
                            assert_eq!(got, want, "{what}");
                            assert_eq!(i64::from(got[lane]), end + offset, "{what}");
                        }
                        // the kernel by itself, without the portable routine behind it
                        let first = 2 - 2 * ((order + 1) / 2);
                        // SAFETY: AVX2 is there (`no_avx2`).
                        let sure = unsafe {
                            by_pairs!(
                                residual_split,
                                [, true],
                                order,
                                &forms.pairs_high[first..],
                                &forms.pairs_low[first..],
                                &data[2..],
                                &qlp,
                                order,
                                shift as u32,
                                &mut got
                            )
                        };
                        assert_eq!(sure, fits, "{what}");
                    }
                }
            }
        }

        // Two coefficients at the limit on samples at the limit of the split form: the
        // largest sums the kernel accepts, at every shift.
        let mut qlp = [0i32; MAX_LPC_ORDER];
        qlp[..2].fill(32767);
        for shift in 0..16i32 {
            for sign in [1i32, -1] {
                let mut data = vec![sign * big; 40];
                for (i, v) in data.iter_mut().enumerate().skip(2) {
                    if i % 3 == 0 {
                        *v = -sign * big;
                    }
                }
                let mut want = vec![0i32; 38];
                let mut got = vec![0i32; 38];
                lpc::compute_residual_from_qlp_coefficients_wide_inline(&data, 2, 38, &qlp, 2, shift, &mut want);
                forms.reset();
                residual_wide(&data, 2, 38, &qlp, 2, shift, &mut got, &mut forms);
                assert!(forms.split == lpc::FormState::Made && split_is_exact(&forms, &qlp, 2));
                assert_eq!(got, want, "shift {shift}");
                let expect =
                    lpc::compute_residual_from_qlp_coefficients_limit_residual_inline(&data, 2, 38, &qlp, 2, shift, &mut want);
                forms.reset();
                assert_eq!(residual_limit(&data, 2, 38, &qlp, 2, shift, &mut got, &mut forms), expect, "shift {shift}");
                if expect {
                    assert_eq!(got, want, "shift {shift}");
                }
            }
        }
        // One coefficient more and the sums may not fit: the kernel must not be used.
        qlp[2] = 3;
        assert!(!split_is_exact(&forms, &qlp, 3));
    }

    #[test]
    fn signal_forms() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(42);
        for len in (0..40).chain([255, 256, 257, 4101]) {
            for bits in [1u32, 8, 16, 17, 27, 28, 29, 32] {
                let data = signal(len, bits, rng.below(3), &mut rng);
                let mut forms = SignalForms::default();
                // SAFETY: AVX2 is there (`no_avx2`).
                unsafe {
                    make_pairs(&data, &mut forms);
                    make_split_pairs(&data, &mut forms);
                }
                let at = |i: usize| data.get(i).copied().unwrap_or(0);
                let narrow = data.iter().all(|&v| i32::from(v as i16) == v);
                assert_eq!(forms.narrow == lpc::FormState::Made, narrow, "len {len} bits {bits}");
                let magnitude = data.iter().fold(0u32, |m, &v| m | (v ^ (v >> 31)) as u32);
                assert_eq!(forms.magnitude_bits, 32 - magnitude.leading_zeros(), "len {len} bits {bits}");
                assert_eq!(forms.split == lpc::FormState::Made, magnitude < 1 << 27, "len {len} bits {bits}");
                for m in 0..len {
                    let (a, b) = (at(m), at(m + 1));
                    if narrow {
                        assert_eq!(forms.pairs[m], (a & 0xffff) | (b << 16), "len {len} bits {bits} at {m}");
                    }
                    assert_eq!(forms.pairs_high[m], ((a >> 12) & 0xffff) | ((b >> 12) << 16), "len {len} bits {bits} at {m}");
                    assert_eq!(forms.pairs_low[m], (a & 0xfff) | ((b & 0xfff) << 16), "len {len} bits {bits} at {m}");
                }
            }
        }
    }

    #[test]
    fn compiled_copies_match() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(0xfeed_f00d_dead_beef);
        for bits in [4u32, 16, 24, 27, 28, 32] {
            for case in 0..40 {
                let n = [5usize, 8, 9, 16, 31, 100, 1148, 4092][case % 8];
                let data = signal(n + 4, bits, case / 8, &mut rng);

                // the estimators of the fixed predictors
                for (kernel, portable) in [
                    (fixed_compute_best_predictor as frame::FixedEstimatorFn, fixed::compute_best_predictor as frame::FixedEstimatorFn),
                    (fixed_compute_best_predictor_wide, fixed::compute_best_predictor_wide),
                    (fixed_compute_best_predictor_limit_residual, fixed::compute_best_predictor_limit_residual),
                ] {
                    let mut want = [0f32; 5];
                    let mut got = [1f32; 5];
                    let order = portable(&data, 4, n as u32, &mut want);
                    assert_eq!(kernel(&data, 4, n as u32, &mut got), order, "bits {bits} case {case}");
                    assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits), "bits {bits} case {case}");
                }

                // their residuals
                for order in 0..=4u32 {
                    let mut want = vec![0i32; n];
                    let mut got = vec![1i32; n];
                    fixed::compute_residual(&data, 4, n as u32, order, &mut want);
                    fixed_compute_residual(&data, 4, n as u32, order, &mut got);
                    assert_eq!(got, want, "bits {bits} case {case} order {order}");
                }

                // the input: its range and the split into two channels
                for shift in [0u32, 1, 8, 31] {
                    assert_eq!(sample_range(&data, shift), frame::sample_range(&data, shift), "bits {bits} case {case}");
                    let frames = data.len() / 2;
                    let (mut want_l, mut want_r) = (vec![0i32; frames], vec![0i32; frames]);
                    let (mut got_l, mut got_r) = (vec![1i32; frames], vec![1i32; frames]);
                    frame::deinterleave_stereo(&data[..2 * frames], shift, &mut want_l, &mut want_r);
                    deinterleave_stereo(&data[..2 * frames], shift, &mut got_l, &mut got_r);
                    assert_eq!((got_l, got_r), (want_l, want_r), "bits {bits} case {case} shift {shift}");
                }

                // the window
                let window: Vec<f32> = (0..n).map(|i| (rng.next() % 1001) as f32 / 1000.0 * (i % 3) as f32).collect();
                let mut want = vec![0f64; n];
                let mut got = vec![1f64; n];
                lpc::window_data(&data, &window, &mut want, n);
                window_data(&data, &window, &mut got, n);
                assert_eq!(
                    got.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    want.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "bits {bits} case {case}"
                );
            }
        }

        // the partition sums: both accumulator widths, every partition order
        for blocksize in [16u32, 192, 1152, 4096] {
            for predictor_order in [0u32, 1, 4, 12] {
                let residual_samples = blocksize - predictor_order;
                for bps in [8u32, 16, 24, 32] {
                    let residual = signal(residual_samples as usize, bps, rng.below(3), &mut rng);
                    let max_limit = blocksize.trailing_zeros().min(8);
                    let max_order = frame::get_max_rice_partition_order_from_blocksize_limited_max_and_predictor_order(
                        max_limit,
                        blocksize,
                        predictor_order,
                    );
                    for min_order in [0, max_order] {
                        let mut want = vec![0u64; 2 * blocksize as usize];
                        let mut got = vec![1u64; 2 * blocksize as usize];
                        let len = (1usize << (max_order + 1)) - (1usize << min_order);
                        frame::precompute_partition_info_sums(&residual, &mut want, residual_samples, predictor_order, min_order, max_order, bps);
                        precompute_partition_info_sums(&residual, &mut got, residual_samples, predictor_order, min_order, max_order, bps);
                        assert_eq!(got[..len], want[..len], "blocksize {blocksize} order {predictor_order} bps {bps}");
                    }
                }
            }
        }
    }

    #[test]
    fn rice_kernel_writes_the_same_bits() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(0x0bad_cafe_dead_beef);
        let mut by_kernel = 0usize;
        for parameter in 0..31u32 {
            for case in 0..40 {
                let len = match case % 5 {
                    0 => rng.below(17),
                    1 => 64,
                    2 => 4096,
                    _ => rng.below(700),
                };
                let vals: Vec<i32> = (0..len)
                    .map(|i| {
                        let r = rng.next();
                        // mostly values near the parameter's scale, with some far larger
                        let spread = match (case / 5, i % 97) {
                            (0, _) => parameter + 1,
                            (1, 0) => parameter + 9,
                            (2, 0) => parameter + 27,
                            (3, _) => 31,
                            (4, _) => parameter + 7,
                            _ => parameter + 2,
                        };
                        let magnitude = (r >> 20) as u32 & ((1u32 << spread.min(31)) - 1);
                        let v = if r & 1 == 1 { -(i64::from(magnitude)) - 1 } else { i64::from(magnitude) };
                        // a parameter of 0 and the largest values would write gigabits of zeros
                        let most = (1i64 << (parameter + 20).min(31)) - 1;
                        v.clamp(-most, most) as i32
                    })
                    .collect();
                let lead = rng.below(70) as u32;
                let mut plain = BitWriter::new();
                let mut fast = BitWriter::new();
                fast.set_rice_kernel(Some(write_rice));
                for writer in [&mut plain, &mut fast] {
                    writer.write_zeroes(lead);
                    assert!(writer.write_raw_uint32(1, 1));
                    writer.write_rice_signed_block(&vals, parameter);
                    writer.write_rice_signed_block(&vals[..len / 3], parameter);
                    assert!(writer.write_raw_uint32(0x2a5, 10));
                    writer.zero_pad_to_byte_boundary();
                }
                assert_eq!(plain.total_bits(), fast.total_bits(), "parameter {parameter} case {case}");
                assert!(plain.bytes() == fast.bytes(), "parameter {parameter} case {case} len {len}");

                // how much of it the kernel itself wrote
                let mut out = vec![0u8; len * 8 + 8];
                let (mut accum, mut bits) = (1u64, 1u32);
                by_kernel += write_rice(&vals, parameter, &mut out, &mut accum, &mut bits).0;
            }
        }
        assert!(by_kernel > 100_000, "{by_kernel}");
        // no room, no symbols
        let (mut accum, mut bits) = (0u64, 0u32);
        assert_eq!(write_rice(&[1; 64], 3, &mut [0u8; 35], &mut accum, &mut bits), (0, 0));
        assert_eq!(write_rice(&[1; 64], 3, &mut [0u8; 36], &mut accum, &mut bits).0, 8);
    }
}
