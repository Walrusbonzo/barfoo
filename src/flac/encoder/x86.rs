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
//! and the assembly of the Rice coder, whose bounds are argued where it stands.

use std::arch::asm;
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
    kernels.lpc_compute_autocorrelation_four = autocorrelation_four(max_lpc_order + 1);
    kernels.lpc_autocorrelation_pair_wants_twins = autocorrelation_pair_wants_twins(max_lpc_order + 1);
    kernels.lpc_compute_lp_coefficients_four = Some(lp_coefficients_of_four);
    kernels.sample_range = sample_range;
    kernels.deinterleave_stereo = deinterleave_stereo;
    kernels.lpc_window_data = window_data;
    kernels.fixed_compute_best_predictor = fixed_compute_best_predictor;
    kernels.fixed_compute_best_predictor_wide = fixed_compute_best_predictor_wide;
    kernels.fixed_compute_best_predictor_limit_residual = fixed_compute_best_predictor_limit_residual;
    kernels.fixed_compute_best_predictor_hashing = Some(fixed_compute_best_predictor_hashing);
    kernels.fixed_compute_residual_hashing = Some(fixed_compute_residual_hashing);
    kernels.fixed_compute_residual = fixed_compute_residual;
    kernels.lpc_compute_residual_from_qlp_coefficients = residual;
    kernels.lpc_compute_residual_from_qlp_coefficients_16bit = residual;
    kernels.lpc_compute_residual_from_qlp_coefficients_64bit = residual_wide;
    kernels.lpc_compute_residual_from_qlp_coefficients_limit_residual = residual_limit;
    kernels.precompute_partition_info_sums = precompute_partition_info_sums;
    kernels.lpc_compute_residual_and_sums = Some(residual_and_sums);
    kernels.set_partitioned_rice = Some(set_partitioned_rice);
    kernels.write_rice = Some(write_rice);
}

/// [`frame::precompute_partition_info_sums`]. Eight sums in 32 bits run through a partition, which
/// is less work than 64 bits for each residual; where they could overflow, the portable routine's
/// copy does it.
fn precompute_partition_info_sums(
    residual: &[i32],
    sums: &mut [u64],
    residual_samples: u32,
    predictor_order: u32,
    min_partition_order: u32,
    max_partition_order: u32,
    bps: u32,
) {
    let step = ((residual_samples + predictor_order) >> max_partition_order) as usize;
    let partitions = 1usize << max_partition_order;
    let fits = partitions >= 4 && step >= 16 && step % 8 == 0 && predictor_order as usize <= step;
    // SAFETY: the kernels are only installed where there is AVX2.
    let done = fits && unsafe {
        let (sums, order) = (&mut sums[..partitions], predictor_order as usize);
        if bps + frame::MAX_EXTRA_RESIDUAL_BPS < 32 - (step as u32).ilog2() {
            partition_sums::<true>(residual, sums, step, order)
        } else {
            partition_sums::<false>(residual, sums, step, order)
        }
    };
    if !done {
        partition_info_sums_compiled(
            residual,
            sums,
            residual_samples,
            predictor_order,
            min_partition_order,
            max_partition_order,
            bps,
        );
        return;
    }
    // SAFETY: as above.
    unsafe { merge_sums(sums, partitions, max_partition_order.saturating_sub(min_partition_order)) };
}

/// The sums of `orders` lower orders, each from pairs of the one before it.
#[target_feature(enable = "avx2")]
fn merge_sums(mut sums: &mut [u64], mut partitions: usize, orders: u32) {
    for _ in 0..orders {
        let (above, below) = sums.split_at_mut(partitions);
        partitions /= 2;
        for (sum, pair) in below[..partitions].iter_mut().zip(above.as_chunks::<2>().0) {
            *sum = pair[0].wrapping_add(pair[1]);
        }
        sums = below;
    }
}

/// The sums of the partitions of `step` samples, the first of which is `order` short. False if
/// one didn't fit. With `WRAP` they are added in 32 bits, as the portable routine does with small
/// numbers.
#[target_feature(enable = "avx2")]
fn partition_sums<const WRAP: bool>(residual: &[i32], sums: &mut [u64], step: usize, order: usize) -> bool {
    let low = _mm256_set1_epi64x(0xffff_ffff);
    let mut any = _mm256_setzero_si256();
    assert!(residual.len() + order >= sums.len() * step && order <= step);
    for (group, sums) in sums.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let mut wide = [_mm256_setzero_si256(); 4];
        for (i, wide) in wide.iter_mut().enumerate() {
            let partition = 4 * group + i;
            let mut sum = _mm256_setzero_si256();
            let end = (partition + 1) * step - order;
            let mut at = (partition * step).saturating_sub(order);
            if partition == 0 {
                // What is over eight, one by one.
                let mut first = 0u32;
                while (end - at) % 8 != 0 {
                    let x = residual[at].unsigned_abs();
                    any = _mm256_or_si256(any, _mm256_set1_epi32(x as i32));
                    first = first.wrapping_add(x);
                    at += 1;
                }
                // Up to seven of them: `any` covers these in the lane they are in.
                sum = _mm256_castsi128_si256(_mm_cvtsi32_si128(first as i32));
            }
            let mut other = _mm256_setzero_si256();
            let (twos, one) = residual[at..end].as_chunks::<8>().0.as_chunks::<2>();
            for [a, b] in twos {
                let (a, b) = (_mm256_abs_epi32(load_epi32(a)), _mm256_abs_epi32(load_epi32(b)));
                if !WRAP {
                    any = _mm256_or_si256(any, _mm256_or_si256(a, b));
                }
                sum = _mm256_add_epi32(sum, a);
                other = _mm256_add_epi32(other, b);
            }
            if let [a] = one {
                let a = _mm256_abs_epi32(load_epi32(a));
                any = _mm256_or_si256(any, a);
                sum = _mm256_add_epi32(sum, a);
            }
            sum = _mm256_add_epi32(sum, other);
            *wide = _mm256_add_epi64(_mm256_and_si256(sum, low), _mm256_srli_epi64::<32>(sum));
        }
        let a = _mm256_add_epi64(_mm256_unpacklo_epi64(wide[0], wide[1]), _mm256_unpackhi_epi64(wide[0], wide[1]));
        let b = _mm256_add_epi64(_mm256_unpacklo_epi64(wide[2], wide[3]), _mm256_unpackhi_epi64(wide[2], wide[3]));
        let all = _mm256_add_epi64(_mm256_permute2x128_si256::<0x20>(a, b), _mm256_permute2x128_si256::<0x31>(a, b));
        let all = if WRAP { _mm256_and_si256(all, low) } else { all };
        // SAFETY: there is room for four.
        unsafe { _mm256_storeu_si256(sums.as_mut_ptr().cast(), all) };
    }
    let mut lanes = [0i32; 8];
    store_epi32(&mut lanes, any);
    let largest = lanes.iter().fold(0, |all, &x| all | x as u32);
    // The first partition has up to seven more in one lane.
    WRAP || u64::from(largest) * (step as u64 / 8 + 7) <= u64::from(u32::MAX)
}

/// [`frame::set_partitioned_rice`], four partitions at a time.
fn set_partitioned_rice(
    sums: &[u64],
    residual_samples: u32,
    predictor_order: u32,
    rice_parameter_limit: u32,
    partition_order: u32,
    parameters: &mut [u32],
    bits: &mut u32,
) -> bool {
    let partitions = 1usize << partition_order;
    let samples = (residual_samples + predictor_order) >> partition_order;
    if partitions >= 4 && samples > predictor_order && samples > 1 {
        let first = samples - predictor_order;
        // SAFETY: the kernels are only installed where there is AVX2.
        let total = unsafe { rice_parameters(&sums[..partitions], samples, first, rice_parameter_limit, &mut parameters[..partitions]) };
        if let Some(total) = total {
            *bits = total;
            return true;
        }
    }
    frame::set_partitioned_rice(sums, residual_samples, predictor_order, rice_parameter_limit, partition_order, parameters, bits)
}

/// None if a sum has more than 32 bits.
#[target_feature(enable = "avx2")]
fn rice_parameters(sums: &[u64], samples: u32, first: u32, limit: u32, parameters: &mut [u32]) -> Option<u32> {
    let set = |x: u32| i64::from(x);
    let one = _mm256_set1_epi64x(1);
    let most = _mm256_set1_epi64x(set(limit - 1));
    // 2^52: with these bits a whole number below it is the lower half of a float.
    let float = _mm256_set1_epi64x(1023 + 52 << 52);
    let mut divisor = _mm256_setr_epi64x(set(0x40000 / first), set(0x40000 / samples), set(0x40000 / samples), set(0x40000 / samples));
    let mut count = _mm256_setr_epi64x(set(first), set(samples), set(samples), set(samples));
    let (mut total, mut all) = (_mm256_setzero_si256(), _mm256_setzero_si256());
    for (sums, parameters) in sums.as_chunks::<4>().0.iter().zip(parameters.as_chunks_mut::<4>().0) {
        // SAFETY: there are four.
        let sum = unsafe { _mm256_loadu_si256(sums.as_ptr().cast()) };
        all = _mm256_or_si256(all, sum);
        // One less, but not less than 0.
        let less = _mm256_sub_epi64(sum, _mm256_andnot_si256(_mm256_cmpeq_epi64(sum, _mm256_setzero_si256()), one));
        let scaled = _mm256_srli_epi64::<18>(_mm256_mul_epu32(less, divisor));
        // How many bits that has: from the exponent, which is 0 for 0.
        let x = _mm256_sub_pd(_mm256_castsi256_pd(_mm256_or_si256(scaled, float)), _mm256_castsi256_pd(float));
        let exponent = _mm256_srli_epi64::<52>(_mm256_castpd_si256(x));
        // No more than 32 bits are in use, so the narrower instructions will do.
        let parameter = _mm256_max_epi32(_mm256_sub_epi32(exponent, _mm256_set1_epi64x(1022)), _mm256_setzero_si256());
        let parameter = _mm256_min_epi32(parameter, most);
        let fixed = _mm256_mul_epu32(_mm256_add_epi64(parameter, one), count);
        let variable = _mm256_srlv_epi64(_mm256_add_epi64(sum, sum), parameter);
        let part = _mm256_sub_epi64(_mm256_add_epi64(fixed, variable), _mm256_srli_epi64::<1>(count));
        total = _mm256_add_epi64(total, part);
        let narrow = _mm256_permutevar8x32_epi32(parameter, _mm256_setr_epi32(0, 2, 4, 6, 0, 0, 0, 0));
        // SAFETY: there is room for four.
        unsafe { _mm_storeu_si128(parameters.as_mut_ptr().cast(), _mm256_castsi256_si128(narrow)) };
        divisor = _mm256_set1_epi64x(set(0x40000 / samples));
        count = _mm256_set1_epi64x(set(samples));
    }
    if sum_lanes_64(_mm256_srli_epi64::<32>(all)) != 0 {
        return None;
    }
    let total = sum_lanes_64(total) + u64::from(frame::ENTROPY_CODING_METHOD_TYPE_LEN + frame::PARTITIONED_RICE_ORDER_LEN) + sums.len() as u64 * u64::from(frame::PARTITIONED_RICE_PARAMETER_LEN);
    Some(total.min(u64::from(u32::MAX)) as u32)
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
    fn deinterleave_stereo(frames: &[i32], shift: u32, left: &mut [i32], right: &mut [i32]) -> (i32, i32) =
        frame::deinterleave_stereo_inline;
}

compiled_for_avx2! {
    /// [`lpc::window_data`].
    fn window_data(input: &[i32], window: &[f32], out: &mut [f64], data_len: usize) = lpc::window_data_inline;
}

compiled_for_avx2! {
    /// [`lpc::compute_lp_coefficients_of_four`].
    fn lp_coefficients_of_four(
        autoc: &[[f64; MAX_LPC_ORDER + 1]; 4],
        max_order: usize,
        lpc: &mut [[[f64; 4]; MAX_LPC_ORDER]; MAX_LPC_ORDER],
        error: &mut [[f64; 4]; MAX_LPC_ORDER],
    ) -> bool = lpc::compute_lp_coefficients_of_four;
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
    fn partition_info_sums_compiled(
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

/// [`fixed_error_sums`] with AVX-512's shift across a whole vector: the differences one sample
/// back come from the step before, so that each is worked out once.
#[target_feature(enable = "avx2,avx512f,avx512vl")]
#[inline]
fn fixed_error_sums_512(data: &[i32]) -> ([__m256i; 5], usize) {
    let mut sums = [_mm256_setzero_si256(); 5];
    let mut steps = 0;
    let last = |x: i32| _mm256_set1_epi32(x);
    let (d3, d2, d1, d0) = (data[3], data[2], data[1], data[0]);
    let (a, a1, a2) = (d3.wrapping_sub(d2), d2.wrapping_sub(d1), d1.wrapping_sub(d0));
    let (b, b1) = (a.wrapping_sub(a1), a1.wrapping_sub(a2));
    // the differences of the step before; only the last lane is used
    let (mut a_before, mut b_before, mut c_before) = (last(a), last(b), last(b.wrapping_sub(b1)));
    for (d, d_back) in data[4..].as_chunks::<8>().0.iter().zip(data[3..].as_chunks::<8>().0) {
        let d = load_epi32(d);
        let a = _mm256_sub_epi32(d, load_epi32(d_back));
        let b = _mm256_sub_epi32(a, _mm256_alignr_epi32::<7>(a, a_before));
        let c = _mm256_sub_epi32(b, _mm256_alignr_epi32::<7>(b, b_before));
        let e = _mm256_sub_epi32(c, _mm256_alignr_epi32::<7>(c, c_before));
        (a_before, b_before, c_before) = (a, b, c);
        sums[0] = _mm256_add_epi32(sums[0], _mm256_abs_epi32(d));
        sums[1] = _mm256_add_epi32(sums[1], _mm256_abs_epi32(a));
        sums[2] = _mm256_add_epi32(sums[2], _mm256_abs_epi32(b));
        sums[3] = _mm256_add_epi32(sums[3], _mm256_abs_epi32(c));
        sums[4] = _mm256_add_epi32(sums[4], _mm256_abs_epi32(e));
        steps += 1;
    }
    (sums, steps * 8)
}

/// One step of [`fixed_error_sums`]: the eight samples of `$data` from `$at` on. `$before` is for
/// the other version. (A macro, as it goes between the groups of MD5: a call would push the sums
/// out of their registers.)
macro_rules! fixed_step {
    ($data:ident, $at:expr, $before:ident, $sums:ident) => {{
        let near: &[i32; 12] = $data[$at - 4..$at + 8].try_into().unwrap();
        let back = |by: usize| load_epi32(near[4 - by..12 - by].try_into().unwrap());
        let (d0, d1, d2, d3, d4) = (back(0), back(1), back(2), back(3), back(4));
        let (a0, a1, a2, a3) =
            (_mm256_sub_epi32(d0, d1), _mm256_sub_epi32(d1, d2), _mm256_sub_epi32(d2, d3), _mm256_sub_epi32(d3, d4));
        let (b0, b1, b2) = (_mm256_sub_epi32(a0, a1), _mm256_sub_epi32(a1, a2), _mm256_sub_epi32(a2, a3));
        let (c0, c1) = (_mm256_sub_epi32(b0, b1), _mm256_sub_epi32(b1, b2));
        let e0 = _mm256_sub_epi32(c0, c1);
        add_magnitudes!($sums, d0, a0, b0, c0, e0);
        let _ = &mut $before;
    }};
}

/// One step of [`fixed_error_sums_512`]; `$before` is the first three differences of the step
/// before.
macro_rules! fixed_step_512 {
    ($data:ident, $at:expr, $before:ident, $sums:ident) => {{
        let near: &[i32; 9] = $data[$at - 1..$at + 8].try_into().unwrap();
        let d = load_epi32(near[1..].try_into().unwrap());
        let a = _mm256_sub_epi32(d, load_epi32(near[..8].try_into().unwrap()));
        let b = _mm256_sub_epi32(a, _mm256_alignr_epi32::<7>(a, $before[0]));
        let c = _mm256_sub_epi32(b, _mm256_alignr_epi32::<7>(b, $before[1]));
        let e = _mm256_sub_epi32(c, _mm256_alignr_epi32::<7>(c, $before[2]));
        $before = [a, b, c];
        add_magnitudes!($sums, d, a, b, c, e);
    }};
}

macro_rules! add_magnitudes {
    ($sums:ident, $d:expr, $a:expr, $b:expr, $c:expr, $e:expr) => {
        $sums[0] = _mm256_add_epi32($sums[0], _mm256_abs_epi32($d));
        $sums[1] = _mm256_add_epi32($sums[1], _mm256_abs_epi32($a));
        $sums[2] = _mm256_add_epi32($sums[2], _mm256_abs_epi32($b));
        $sums[3] = _mm256_add_epi32($sums[3], _mm256_abs_epi32($c));
        $sums[4] = _mm256_add_epi32($sums[4], _mm256_abs_epi32($e));
    };
}

/// Steps of the estimate to each of the eight groups of an MD5 block's steps.
const FIXED_STEPS: usize = 4;

/// The two estimators, with one of the two routines above, and the one that goes with the MD5.
macro_rules! fixed_kernels {
    ($module:ident, $features:literal, $sums:ident, $step:ident) => {
        mod $module {
            use super::*;

            #[target_feature(enable = $features)]
            pub fn fixed_best_predictor_32(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
                let data = &signal[at - 4..at + data_len as usize];
                let (sums, done) = $sums(data);
                let rest = fixed::total_errors_32(&data[done..]);
                let errors: [u64; 5] = std::array::from_fn(|k| u64::from(sum_lanes_32(sums[k]).wrapping_add(rest[k])));
                fixed::best_predictor_for_errors(errors, data_len, bits)
            }

            #[target_feature(enable = $features)]
            pub fn fixed_best_predictor_64(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
                let data = &signal[at - 4..at + data_len as usize];
                // A residual is below 2^(bits + 4) in magnitude where that is below 2^31, and at most
                // 2^31 anyway (the residuals are 32-bit). So a 32-bit partial sum can take this many
                // steps before it could overflow: 2^(27 - bits) of them, or one.
                let steps = 1usize << 27u32.saturating_sub(fixed::magnitude_bits(data)).min(16);
                let mut errors = [0u64; 5];
                let mut done = 0;
                while data.len() - done >= 12 {
                    let run = &data[done..(done + 8 * steps + 4).min(data.len())];
                    let (sums, len) = $sums(run);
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

            /// The samples have at most `bps` bits, 25 at the most. A 32-bit partial sum can take
            /// `2^(28 - bps)` steps then: those that go with a block of MD5 if `bps` is up to 23, and
            /// otherwise (`OFTEN`) those that go with a group.
            #[target_feature(enable = $features)]
            pub fn fixed_best_predictor_hashing<const OFTEN: bool>(
                signal: &[i32],
                at: usize,
                data_len: u32,
                bits: &mut [f32; 5],
                bps: u32,
                md5: Option<&mut md5::Deferred<'_>>,
            ) -> u32 {
                debug_assert!(bps <= if OFTEN { 25 } else { 23 });
                let data = &signal[at - 4..at + data_len as usize];
                let mut errors = [0u64; 5];
                let mut done = 0;
                if let Some(md5) = md5 {
                    const SAMPLES: usize = 8 * 8 * FIXED_STEPS;
                    let (blocks, mut state) = md5.waiting();
                    let count = blocks.len().min((data.len() - 4) / SAMPLES);
                    if count > 0 {
                        let zero = _mm256_setzero_si256();
                        let low = _mm256_set1_epi64x(0xffff_ffff);
                        let mut wide = [zero; 5];
                        let mut sums = [zero; 5];
                        // As in `fixed_error_sums_512`.
                        let (d3, d2, d1, d0) = (data[3], data[2], data[1], data[0]);
                        let (a, a1, a2) = (d3.wrapping_sub(d2), d2.wrapping_sub(d1), d1.wrapping_sub(d0));
                        let (b, b1) = (a.wrapping_sub(a1), a1.wrapping_sub(a2));
                        let mut before = [_mm256_set1_epi32(a), _mm256_set1_epi32(b), _mm256_set1_epi32(b.wrapping_sub(b1))];
                        macro_rules! widen {
                            () => {
                                for k in 0..5 {
                                    let both = _mm256_add_epi64(_mm256_and_si256(sums[k], low), _mm256_srli_epi64::<32>(sums[k]));
                                    wide[k] = _mm256_add_epi64(wide[k], both);
                                    sums[k] = zero;
                                }
                            };
                        }
                        for (block, data) in blocks[..count].iter().zip(data.windows(SAMPLES + 4).step_by(SAMPLES)) {
                            let data: &[i32; SAMPLES + 4] = data.try_into().unwrap();
                            let mut words = state;
                            macro_rules! then_group {
                                ($at:literal $group:ident) => {
                                    for step in 0..FIXED_STEPS {
                                        $step!(data, 4 + 8 * ($at * FIXED_STEPS + step), before, sums);
                                    }
                                    if OFTEN {
                                        widen!();
                                    }
                                    md5::x86::$group(&mut words, block);
                                };
                            }
                            then_group!(0 group_0);
                            then_group!(1 group_1);
                            then_group!(2 group_2);
                            then_group!(3 group_3);
                            then_group!(4 group_4);
                            then_group!(5 group_5);
                            then_group!(6 group_6);
                            then_group!(7 group_7);
                            if !OFTEN {
                                widen!();
                            }
                            for (state, word) in state.iter_mut().zip(words) {
                                *state = state.wrapping_add(word);
                            }
                        }
                        md5.taken(count, state);
                        for (error, wide) in errors.iter_mut().zip(wide) {
                            let mut lanes = [0u64; 4];
                            // SAFETY: there is room for four.
                            unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), wide) };
                            *error = lanes.iter().sum();
                        }
                        done = count * SAMPLES;
                    }
                }
                let steps = 1usize << (28 - bps).min(16);
                while data.len() - done >= 12 {
                    let run = &data[done..(done + 8 * steps + 4).min(data.len())];
                    let (sums, len) = $sums(run);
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
        }
    };
}
fixed_kernels!(fixed_avx2, "avx2", fixed_error_sums, fixed_step);
fixed_kernels!(fixed_avx512, "avx2,avx512f,avx512vl", fixed_error_sums_512, fixed_step_512);

/// [`frame::HashingEstimatorFn`].
fn fixed_compute_best_predictor_hashing(
    signal: &[i32],
    at: usize,
    data_len: u32,
    bits: &mut [f32; 5],
    bps: u32,
    md5: Option<&mut md5::Deferred<'_>>,
) -> u32 {
    // SAFETY: needs AVX2; reachable only through the table `install` fills after detecting it.
    unsafe {
        match (avx512vl(), bps <= 23) {
            (true, true) => fixed_avx512::fixed_best_predictor_hashing::<false>(signal, at, data_len, bits, bps, md5),
            (true, false) => fixed_avx512::fixed_best_predictor_hashing::<true>(signal, at, data_len, bits, bps, md5),
            (false, true) => fixed_avx2::fixed_best_predictor_hashing::<false>(signal, at, data_len, bits, bps, md5),
            (false, false) => fixed_avx2::fixed_best_predictor_hashing::<true>(signal, at, data_len, bits, bps, md5),
        }
    }
}

/// [`fixed::compute_best_predictor`].
fn fixed_compute_best_predictor(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    // SAFETY: needs AVX2; reachable only through the table `install` fills after detecting it.
    unsafe {
        if avx512vl() {
            fixed_avx512::fixed_best_predictor_32(signal, at, data_len, bits)
        } else {
            fixed_avx2::fixed_best_predictor_32(signal, at, data_len, bits)
        }
    }
}

/// [`fixed::compute_best_predictor_wide`].
fn fixed_compute_best_predictor_wide(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    // SAFETY: as above.
    unsafe {
        if avx512vl() {
            fixed_avx512::fixed_best_predictor_64(signal, at, data_len, bits)
        } else {
            fixed_avx2::fixed_best_predictor_64(signal, at, data_len, bits)
        }
    }
}

/// Steps of the residual to each of the eight groups of an MD5 block's steps.
const RESIDUAL_STEPS: usize = 4;

/// [`frame::HashingResidualFn`].
fn fixed_compute_residual_hashing(
    signal: &[i32],
    at: usize,
    data_len: u32,
    order: u32,
    residual: &mut [i32],
    md5: &mut md5::Deferred<'_>,
) {
    // SAFETY: needs AVX2; reachable only through the table `install` fills after detecting it.
    let done = unsafe {
        match order {
            1 => fixed_residual_hashing::<1>(signal, at, data_len, residual, md5),
            2 => fixed_residual_hashing::<2>(signal, at, data_len, residual, md5),
            3 => fixed_residual_hashing::<3>(signal, at, data_len, residual, md5),
            4 => fixed_residual_hashing::<4>(signal, at, data_len, residual, md5),
            _ => 0,
        }
    };
    fixed_compute_residual(signal, at + done, data_len - done as u32, order, &mut residual[done..]);
}

/// Does as many samples as go with whole blocks of MD5, and says how many.
#[target_feature(enable = "avx2")]
fn fixed_residual_hashing<const ORDER: usize>(
    signal: &[i32],
    at: usize,
    data_len: u32,
    residual: &mut [i32],
    md5: &mut md5::Deferred<'_>,
) -> usize {
    const SAMPLES: usize = 8 * 8 * RESIDUAL_STEPS;
    let data = &signal[at - 4..at + data_len as usize];
    let (blocks, mut state) = md5.waiting();
    let count = blocks.len().min(data_len as usize / SAMPLES);
    let residual = residual.as_chunks_mut::<SAMPLES>().0;
    for ((block, data), residual) in blocks[..count].iter().zip(data.windows(SAMPLES + 4).step_by(SAMPLES)).zip(&mut residual[..count]) {
        let data: &[i32; SAMPLES + 4] = data.try_into().unwrap();
        let mut words = state;
        macro_rules! then_group {
            ($at:literal $group:ident) => {
                for step in 0..RESIDUAL_STEPS {
                    let from = 8 * ($at * RESIDUAL_STEPS + step);
                    let near: &[i32; 12] = data[from..from + 12].try_into().unwrap();
                    macro_rules! back {
                        ($by:literal) => {
                            load_epi32(near[4 - $by..12 - $by].try_into().unwrap())
                        };
                    }
                    // The differences multiplied out, modulo 2^32.
                    let value = match ORDER {
                        1 => _mm256_sub_epi32(back!(0), back!(1)),
                        2 => {
                            let middle = back!(1);
                            _mm256_sub_epi32(_mm256_add_epi32(back!(0), back!(2)), _mm256_add_epi32(middle, middle))
                        }
                        3 => {
                            let middle = _mm256_sub_epi32(back!(1), back!(2));
                            let three = _mm256_add_epi32(_mm256_add_epi32(middle, middle), middle);
                            _mm256_sub_epi32(_mm256_sub_epi32(back!(0), back!(3)), three)
                        }
                        _ => {
                            let (outer, inner, middle) =
                                (_mm256_add_epi32(back!(0), back!(4)), _mm256_add_epi32(back!(1), back!(3)), back!(2));
                            let twice = _mm256_add_epi32(middle, middle);
                            let six = _mm256_add_epi32(twice, _mm256_add_epi32(twice, twice));
                            _mm256_sub_epi32(_mm256_add_epi32(outer, six), _mm256_slli_epi32::<2>(inner))
                        }
                    };
                    let out: &mut [i32; 8] = (&mut residual[from..from + 8]).try_into().unwrap();
                    // SAFETY: there is room for eight.
                    unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), value) };
                }
                md5::x86::$group(&mut words, block);
            };
        }
        then_group!(0 group_0);
        then_group!(1 group_1);
        then_group!(2 group_2);
        then_group!(3 group_3);
        then_group!(4 group_4);
        then_group!(5 group_5);
        then_group!(6 group_6);
        then_group!(7 group_7);
        for (state, word) in state.iter_mut().zip(words) {
            *state = state.wrapping_add(word);
        }
    }
    md5.taken(count, state);
    count * SAMPLES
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

/// The two routines below for one kind of processor each. `$add!(sum, samples, coefficients)`
/// adds the products.
macro_rules! pair_kernels {
    ($module:ident, $features:literal, $add:ident) => {
        mod $module {
            use super::*;

            /// The sum over `K` pairs of samples times coefficients, for eight consecutive predictions:
            /// `pairs` starts at the oldest pair of the first prediction.
            #[target_feature(enable = $features)]
            #[inline]
            pub fn pair_sums<const K: usize>(pairs: &[i32], coefficients: &[__m256i; K]) -> __m256i {
                let pairs = &pairs[..2 * K + 6];
                let mut sum = _mm256_setzero_si256();
                for j in 0..K {
                    // SAFETY: the eight values from 2 * j are inside the 2 * K + 6 of `pairs`, as j is
                    // below K; the load needs no alignment.
                    let samples = unsafe { _mm256_loadu_si256(pairs.as_ptr().add(2 * j).cast()) };
                    sum = $add!(sum, samples, coefficients[j]);
                }
                sum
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
            #[target_feature(enable = $features)]
            pub fn residual_split<const K: usize, const CHECK: bool>(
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
        }
    };
}
macro_rules! add_products_avx2 {
    ($sum:expr, $samples:expr, $coefficients:expr) => {
        _mm256_add_epi32($sum, _mm256_madd_epi16($samples, $coefficients))
    };
}
macro_rules! add_products_vnni {
    ($sum:expr, $samples:expr, $coefficients:expr) => {
        _mm256_dpwssd_epi32($sum, $samples, $coefficients)
    };
}
pair_kernels!(pairs_avx2, "avx2", add_products_avx2);
pair_kernels!(pairs_vnni, "avx2,avx512f,avx512vl,avx512vnni", add_products_vnni);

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
        let sum = pairs_avx2::pair_sums::<K>(&pairs[t..t + 2 * K + 6], &coefficients);
        let prediction = _mm256_sra_epi32(sum, shift);
        let samples = load_epi32(data[t..t + 8].try_into().unwrap());
        store_epi32((&mut residual[t..t + 8]).try_into().unwrap(), _mm256_sub_epi32(samples, prediction));
    });
}

/// [`residual_pairs`] that adds up the residuals of each partition of `step` samples on the way, in
/// 32 bits. The first partition is `order` short, and what it has over eights is added singly.
#[target_feature(enable = "avx2")]
fn residual_pairs_and_sums<const K: usize>(
    pairs: &[i32],
    data: &[i32],
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: usize,
    shift: u32,
    residual: &mut [i32],
    step: usize,
    sums: &mut [u64],
) {
    let n = residual.len();
    assert!(step % 8 == 0 && step >= order + 8 && sums.len() * step == n + order);
    let (pairs, data) = (&pairs[..n + 2 * K - 2], &data[..n]);
    let coefficients = coefficient_pairs::<K>(qlp_coeff, order);
    let shift = _mm_cvtsi32_si128(shift as i32);
    macro_rules! eight {
        ($t:expr) => {{
            let t = $t;
            let sum = pairs_avx2::pair_sums::<K>(&pairs[t..t + 2 * K + 6], &coefficients);
            let samples = load_epi32(data[t..t + 8].try_into().unwrap());
            let value = _mm256_sub_epi32(samples, _mm256_sra_epi32(sum, shift));
            store_epi32((&mut residual[t..t + 8]).try_into().unwrap(), value);
            value
        }};
    }
    let _ = eight!(0);
    let mut t = (step - order) % 8;
    let mut first = residual[..t].iter().fold(0u32, |sum, x| sum.wrapping_add(x.unsigned_abs()));
    for (partition, sum) in sums.iter_mut().enumerate() {
        let end = (partition + 1) * step - order;
        let mut eights = _mm256_setzero_si256();
        while t < end {
            eights = _mm256_add_epi32(eights, _mm256_abs_epi32(eight!(t)));
            t += 8;
        }
        let four = _mm_add_epi32(_mm256_castsi256_si128(eights), _mm256_extracti128_si256::<1>(eights));
        let two = _mm_add_epi32(four, _mm_shuffle_epi32::<0b01_00_11_10>(four));
        let one = _mm_add_epi32(two, _mm_shuffle_epi32::<0b10_11_00_01>(two));
        *sum = u64::from((_mm_cvtsi128_si32(one) as u32).wrapping_add(first));
        first = 0;
    }
}

/// Whether the processor has AVX-512's instructions for 256-bit vectors.
fn avx512vl() -> bool {
    is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vl")
}

/// Whether the processor has what `pairs_vnni` needs. For samples in one part it gains nothing.
fn vnni() -> bool {
    is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vl") && is_x86_feature_detected!("avx512vnni")
}

/// Calls `$m::$f::<K, ..>` for the number of coefficient pairs of the run-time `$order` (1 to 32).
macro_rules! by_pairs {
    ($m:tt, $f:ident, [$($extra:tt)*], $order:expr, $($arg:expr),*) => {
        match ($order + 1) / 2 {
            1 => $m::$f::<1 $($extra)*>($($arg),*),
            2 => $m::$f::<2 $($extra)*>($($arg),*),
            3 => $m::$f::<3 $($extra)*>($($arg),*),
            4 => $m::$f::<4 $($extra)*>($($arg),*),
            5 => $m::$f::<5 $($extra)*>($($arg),*),
            6 => $m::$f::<6 $($extra)*>($($arg),*),
            7 => $m::$f::<7 $($extra)*>($($arg),*),
            8 => $m::$f::<8 $($extra)*>($($arg),*),
            9 => $m::$f::<9 $($extra)*>($($arg),*),
            10 => $m::$f::<10 $($extra)*>($($arg),*),
            11 => $m::$f::<11 $($extra)*>($($arg),*),
            12 => $m::$f::<12 $($extra)*>($($arg),*),
            13 => $m::$f::<13 $($extra)*>($($arg),*),
            14 => $m::$f::<14 $($extra)*>($($arg),*),
            15 => $m::$f::<15 $($extra)*>($($arg),*),
            _ => $m::$f::<16 $($extra)*>($($arg),*),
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
            unsafe { by_pairs!(self, residual_pairs, [], order, pairs, data, qlp_coeff, order, shift, residual) };
            return;
        }
    }
    residual_compiled(signal, at, data_len, qlp_coeff, order, lp_quantization, residual)
}

/// [`frame::ResidualAndSumsFn`], where the samples fit in 16 bits and the sums in 32.
#[allow(clippy::too_many_arguments)]
fn residual_and_sums(
    signal: &[i32],
    at: usize,
    data_len: u32,
    qlp_coeff: &[i32; MAX_LPC_ORDER],
    order: u32,
    lp_quantization: i32,
    residual: &mut [i32],
    forms: &mut SignalForms,
    bps: u32,
    partition_orders: std::ops::RangeInclusive<u32>,
    sums: &mut [u64],
) -> bool {
    let blocksize = data_len + order;
    let step = blocksize >> partition_orders.end();
    let partitions = 1usize << partition_orders.end();
    if step % 8 != 0
        || step < order + 8
        || step as usize * partitions != blocksize as usize
        || bps + frame::MAX_EXTRA_RESIDUAL_BPS >= 32 - step.ilog2()
        || !pairs_apply(at, data_len, qlp_coeff, order, lp_quantization)
    {
        return false;
    }
    let (n, order) = (data_len as usize, order as usize);
    let end = at + n;
    forms_for_length(forms, end);
    // SAFETY: needs AVX2; reachable only through the table `install` fills after detecting it.
    unsafe {
        if forms.narrow == lpc::FormState::NotMade {
            make_pairs(&signal[..end], forms);
        }
        if forms.narrow != lpc::FormState::Made {
            return false;
        }
        let pairs = &forms.pairs[at - 2 * ((order + 1) / 2)..end];
        let (data, residual) = (&signal[at..end], &mut residual[..n]);
        let (shift, step) = (lp_quantization as u32, step as usize);
        {
            let sums = &mut sums[..partitions];
            by_pairs!(self, residual_pairs_and_sums, [], order, pairs, data, qlp_coeff, order, shift, residual, step, sums);
        }
        merge_sums(sums, partitions, partition_orders.end() - partition_orders.start());
    }
    true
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
    Some(unsafe {
        if vnni() {
            by_pairs!(pairs_vnni, residual_split, [, CHECK], order, high, low, data, qlp_coeff, order, shift, residual)
        } else {
            by_pairs!(pairs_avx2, residual_split, [, CHECK], order, high, low, data, qlp_coeff, order, shift, residual)
        }
    })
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

/// The rows of zeros before a signal: as many as the largest lag of [`autocorrelation_four`] needs.
const ROWS_BEFORE: usize = 16;
/// The most rows windowed at a time. They stay in the first-level cache.
const ROWS: usize = 256;

/// Four windowed signals side by side: a row holds a sample of each.
#[repr(align(64))]
struct Rows([[f64; 4]; ROWS_BEFORE + ROWS]);

/// Windows samples `$from..$from + 8` of four signals into `$rows`. As [`lpc::window_data`] does
/// it: a product in 32 bits, then widened. (A macro, as it has to be in line: a call would push the
/// running sums out of their registers.)
macro_rules! window_eight {
    ($a:expr, $b:expr, $c:expr, $d:expr, $window:expr, $rows:expr) => {{
        let rows: &mut [[f64; 4]; 8] = $rows;
        let w = load_ps($window);
        let a = _mm256_mul_ps(_mm256_cvtepi32_ps(load_epi32($a)), w);
        let b = _mm256_mul_ps(_mm256_cvtepi32_ps(load_epi32($b)), w);
        let c = _mm256_mul_ps(_mm256_cvtepi32_ps(load_epi32($c)), w);
        let d = _mm256_mul_ps(_mm256_cvtepi32_ps(load_epi32($d)), w);
        let (ab, ab_high) = (_mm256_castps_pd(_mm256_unpacklo_ps(a, b)), _mm256_castps_pd(_mm256_unpackhi_ps(a, b)));
        let (cd, cd_high) = (_mm256_castps_pd(_mm256_unpacklo_ps(c, d)), _mm256_castps_pd(_mm256_unpackhi_ps(c, d)));
        // rows 0 and 4, 1 and 5, 2 and 6, 3 and 7
        let r04 = _mm256_castpd_ps(_mm256_unpacklo_pd(ab, cd));
        let r15 = _mm256_castpd_ps(_mm256_unpackhi_pd(ab, cd));
        let r26 = _mm256_castpd_ps(_mm256_unpacklo_pd(ab_high, cd_high));
        let r37 = _mm256_castpd_ps(_mm256_unpackhi_pd(ab_high, cd_high));
        store_pd(&mut rows[0], _mm256_cvtps_pd(_mm256_castps256_ps128(r04)));
        store_pd(&mut rows[1], _mm256_cvtps_pd(_mm256_castps256_ps128(r15)));
        store_pd(&mut rows[2], _mm256_cvtps_pd(_mm256_castps256_ps128(r26)));
        store_pd(&mut rows[3], _mm256_cvtps_pd(_mm256_castps256_ps128(r37)));
        store_pd(&mut rows[4], _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(r04)));
        store_pd(&mut rows[5], _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(r15)));
        store_pd(&mut rows[6], _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(r26)));
        store_pd(&mut rows[7], _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(r37)));
    }};
}

/// Windows samples `from..from + rows.len()` of four signals into `rows`.
#[target_feature(enable = "avx2")]
fn window_rows(four: &lpc::Four<'_>, from: usize, rows: &mut [[f64; 4]]) {
    let split = four.window[0].len();
    let (head, tail) = rows.split_at_mut(split.saturating_sub(from).min(rows.len()));
    let after = from + head.len();
    if !head.is_empty() {
        window_piece(four, from, &four.window[0][from..], head);
    }
    if !tail.is_empty() {
        window_piece(four, after, &four.window[1][after - split..], tail);
    }
}

/// [`window_rows`] under one piece of the window, which starts at the first of the samples.
#[target_feature(enable = "avx2")]
fn window_piece(four: &lpc::Four<'_>, from: usize, window: &[f32], rows: &mut [[f64; 4]]) {
    let n = rows.len();
    let window = &window[..n];
    let [a, b, c, d] = four.signals;
    let (a, b, c, d) = (&a[from..from + n], &b[from..from + n], &c[from..from + n], &d[from..from + n]);
    let eights = rows.as_chunks_mut::<8>().0.iter_mut().zip(window.as_chunks::<8>().0);
    let samples = a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0).zip(c.as_chunks::<8>().0).zip(d.as_chunks::<8>().0);
    for ((rows, window), (((a, b), c), d)) in eights.zip(samples) {
        window_eight!(a, b, c, d, window, rows);
    }
    for at in n / 8 * 8..n {
        let w = window[at];
        rows[at] = [a[at], b[at], c[at], d[at]].map(|x| f64::from(x as f32 * w));
    }
}

/// Eight `f32` from an array.
#[target_feature(enable = "avx2")]
#[inline]
fn load_ps(values: &[f32; 8]) -> __m256 {
    // SAFETY: the pointer is to 32 readable bytes, and the load needs no alignment.
    unsafe { _mm256_loadu_ps(values.as_ptr()) }
}

/// Four `f64` to an array.
#[target_feature(enable = "avx2")]
#[inline]
fn store_pd(values: &mut [f64; 4], v: __m256d) {
    // SAFETY: the pointer is to 32 writable bytes, and the store needs no alignment.
    unsafe { _mm256_storeu_pd(values.as_mut_ptr(), v) }
}

/// [`lpc::AutocorrelationFourFn`] for lags below `L`.
///
/// With four signals side by side a vector holds the running sums of one lag, so there are
/// exactly as many as lags (the pair kernels round up to a multiple of four), every load lies
/// within a cache line, and nothing has to be broadcast. The additions to each sum are those of
/// the portable kernel, in the same order; the zeros before the signals add nothing.
///
/// The MD5 is woven in as in [`autocorrelation_pair_vectors`].
#[target_feature(enable = "avx2")]
fn autocorrelation_four_lags<const L: usize>(
    four: &lpc::Four<'_>,
    autoc: &mut [[f64; MAX_LPC_ORDER + 1]; 4],
    ahead: usize,
    mut md5: Option<&mut md5::Deferred<'_>>,
) {
    const { assert!(L <= ROWS_BEFORE) };
    let mut rows = Rows([[0.0; 4]; ROWS_BEFORE + ROWS]);
    let rows = &mut rows.0;
    let mut acc = [_mm256_setzero_pd(); L];
    let total = four.window[0].len() + four.window[1].len();
    let (blocks, mut state) = md5.as_deref().map_or((&[][..], [0; 4]), |md5| md5.waiting());
    let mut taken = 0;
    let unit = (ahead / (8 * blocks.len().max(1))).clamp(2, 8);
    let most = ROWS / (8 * unit) * (8 * unit);

    // Rows `$from..$to`. (A macro, not a closure: the sums must stay in registers.)
    macro_rules! steps {
        ($from:expr, $to:expr) => {
            for last in ROWS_BEFORE + $from..ROWS_BEFORE + $to {
                let window: &[[f64; 4]; L] = rows[last + 1 - L..last + 1].try_into().unwrap();
                let newest = load_pd(&window[L - 1]);
                for lag in 0..L {
                    acc[lag] = _mm256_add_pd(acc[lag], _mm256_mul_pd(newest, load_pd(&window[L - 1 - lag])));
                }
            }
        };
    }

    // The windowing goes along with the hash as well where that leaves registers for it: with 13
    // lags it would cost more than it saves.
    let along = L <= 9;
    let mut from = 0;
    while from < total {
        if from > 0 {
            // every chunk but the last is `most` long
            rows.copy_within(most..most + ROWS_BEFORE, 0);
        }
        let n = most.min(total - from);
        // The rows done, and those windowed. Where the windowing goes along with the
        // hash it stays some eight rows ahead.
        let (mut done, mut ready) = (0, 0);
        macro_rules! window_next {
            () => {
                let at = ROWS_BEFORE + ready;
                let first = from + ready;
                let rows: &mut [[f64; 4]; 8] = (&mut rows[at..at + 8]).try_into().unwrap();
                let split = four.window[0].len();
                if first < split && first + 8 > split {
                    window_rows(four, first, rows);
                } else {
                    let window = if first < split { &four.window[0][first..] } else { &four.window[1][first - split..] };
                    let [a, b, c, d] = four.signals;
                    window_eight!(
                        a[first..first + 8].try_into().unwrap(),
                        b[first..first + 8].try_into().unwrap(),
                        c[first..first + 8].try_into().unwrap(),
                        d[first..first + 8].try_into().unwrap(),
                        window[..8].try_into().unwrap(),
                        rows
                    );
                }
                ready += 8;
            };
        }
        while done + 8 * unit <= n {
            let Some(block) = blocks.get(taken) else { break };
            if ready == 0 {
                if along {
                    window_next!();
                } else {
                    window_rows(four, from, &mut rows[ROWS_BEFORE..ROWS_BEFORE + n]);
                    ready = n;
                }
            }
            let mut words = state;
            macro_rules! then_group {
                ($group:ident) => {{
                    // `unit` is at most 8, so this keeps enough of them ready.
                    if along && ready < done + unit + 8 && ready + 8 <= n {
                        window_next!();
                    }
                    steps!(done, done + unit);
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
        window_rows(four, from + ready, &mut rows[ROWS_BEFORE + ready..ROWS_BEFORE + n]);
        steps!(done, n);
        from += n;
    }
    if let Some(md5) = md5.as_deref_mut() {
        md5.taken(taken, state);
    }
    for (lag, sums) in acc.iter().enumerate() {
        let mut lanes = [0.0f64; 4];
        store_pd(&mut lanes, *sums);
        for (autoc, sum) in autoc.iter_mut().zip(lanes) {
            autoc[lag] = sum;
        }
    }
}

/// The kernel for four signals and lags below `max_lag`: a register for each lag and three more
/// are all there are.
fn autocorrelation_four(max_lag: u32) -> Option<lpc::AutocorrelationFourFn> {
    macro_rules! lags {
        ($lags:literal) => {
            Some(|four, autoc, ahead, md5| {
                // SAFETY: needs AVX2; reachable only through the table `install` fills after
                // detecting it.
                unsafe { autocorrelation_four_lags::<$lags>(four, autoc, ahead, md5) }
            })
        };
    }
    match max_lag {
        0..=5 => lags!(5),
        6..=7 => lags!(7),
        8..=9 => lags!(9),
        10..=11 => lags!(11),
        12..=13 => lags!(13),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Rice coding
// ---------------------------------------------------------------------------------------

/// The most bits appended to the stream in one go: with the up to 7 that were waiting they fit in
/// a 64-bit word.
const RICE_APPEND_MAX_BITS: u32 = 56;
/// The most bytes a group of eight symbols can advance the output: four pairs, each going out with
/// up to 7 bits that were waiting.
const RICE_GROUP_MAX_BYTES: usize = 4 * 7;
/// Up to this parameter four symbols nearly always fit in one append.
const RICE_FOURS_MAX_PARAMETER: u32 = 11;

/// A [`RiceKernel`](super::super::bitwriter::RiceKernel): writes the symbols eight at a time, as
/// long as no pair of them is longer than [`RICE_APPEND_MAX_BITS`], and leaves the rest to the
/// caller.
fn write_rice(vals: &[i32], parameter: u32, out: &mut [u8], accum: &mut u64, bits: &mut u32) -> (usize, usize) {
    // With parameter 0 the smallest number's length is 2^32, which 32 bits don't hold.
    if parameter + 1 >= RICE_APPEND_MAX_BITS / 2 || parameter == 0 && vals.contains(&i32::MIN) {
        return (0, 0);
    }
    // SAFETY: needs AVX2 and BMI2; reachable only through the table `install` fills after
    // detecting them.
    unsafe { write_rice_groups(vals, parameter, out, accum, bits) }
}

/// Appends the number in `$from` (a register or memory), whose length is in `$length`, to what
/// waits in `acc`, and stores the whole bytes.
///
/// `acc` keeps old bits above the `w` that wait: the shift that puts those at the top of a word
/// takes the others out.
macro_rules! rice_append {
    ($length:literal, $from:expr) => {
        concat!(
            "shlx {acc}, {acc}, {", $length, "}\n",
            "add {w}, {", $length, "}\n",
            "or {acc}, ", $from, "\n",
            "mov {c}, {w}\n",
            "neg {c}\n",
            "shlx {c}, {acc}, {c}\n",
            "bswap {c}\n",
            "mov [{out}], {c}\n",
            "mov {c}, {w}\n",
            "and {w}, 7\n",
            "shr {c}, 3\n",
            "add {out}, {c}\n",
        )
    };
}
/// The same for one of the four pairs in `kept`, at byte `$at`.
macro_rules! rice_append_pair {
    ($at:literal) => {
        concat!("mov {la}, [{kept} + 32 + ", $at, "]\n", rice_append!("la", concat!("[{kept} + ", $at, "]")))
    };
}

/// A symbol is its value's high part in unary and its low `parameter` bits: as a number, a
/// one followed by the low bits, with a length of high part + 1 + `parameter`. The eight
/// numbers and lengths are computed in one go and joined two and two, and those again if the
/// result is short enough. Each append waits for the one before it, so it is their number that
/// counts: with fours this takes half the time that pairs took in the loop before this one.
///
/// In assembly as the compiler's version of the same loop takes a fifth longer.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
fn write_rice_groups(vals: &[i32], parameter: u32, out: &mut [u8], accum: &mut u64, bits: &mut u32) -> (usize, usize) {
    assert!(*bits < 8 && parameter + 1 < RICE_APPEND_MAX_BITS / 2);
    // Each group needs room for its bytes and for the word that is stored whole.
    let groups = (vals.len() / 8).min(out.len().saturating_sub(8) / RICE_GROUP_MAX_BYTES);
    if groups == 0 {
        return (0, 0);
    }
    let start = out.as_mut_ptr();
    let mut end = start;
    let mut left = groups;
    let mut waiting = u64::from(*bits);
    let mut kept = [_mm256_setzero_si256(); 2];
    // SAFETY: reads `groups` times eight values from `vals`, which has them. An append is at most
    // RICE_APPEND_MAX_BITS, which is checked, and at most 7 bits were waiting, so it moves `out` on
    // by at most 7 bytes: a group by RICE_GROUP_MAX_BYTES, and `groups` was chosen so that there is
    // room for that and the 8 bytes of the last store. `kept` is written before it is read. The
    // instructions are of the features this function needs.
    unsafe {
        asm!(
            ".p2align 5",
            "2:",
            // fold signed to unsigned; actual formula is: negative(v)? -2v-1 : 2v
            "vmovdqu {x}, [{vals}]",
            "vpsrad {t}, {x}, 31",
            "vpaddd {x}, {x}, {x}",
            "vpxor {x}, {x}, {t}",
            // {l}: the lengths, {x}: the numbers
            "vpsrld {l}, {x}, {shift}",
            "vpand {x}, {x}, {low_mask}",
            "vpaddd {l}, {l}, {low_and_stop_bits}",
            "vpor {x}, {x}, {stop_bit}",
            // Two symbols to a 64-bit lane: the first (the low half) moved up by the length of the
            // second, the second below it.
            "vpsrlq {t}, {l}, 32",
            "vpand {l}, {l}, {first}",
            "vpand {u}, {x}, {first}",
            "vpsrlq {x}, {x}, 32",
            "vpsllvq {u}, {u}, {t}",
            "vpaddq {l}, {l}, {t}",
            "vpor {x}, {x}, {u}",
            "cmp {parameter:e}, {fours}",
            "ja 4f",

            // Likewise two pairs to a half of the register; {l} and {x} stay. If a length is right
            // then so are those it was made of, and the numbers.
            "vpunpckhqdq {t}, {l}, {l}",
            "vpunpckhqdq {u}, {x}, {x}",
            "vpaddq {k}, {l}, {t}",
            "vpsllvq {t}, {x}, {t}",
            "vmovq {la}, {k:x}",
            "vextracti128 {k:x}, {k}, 1",
            "vpor {u}, {u}, {t}",
            "vmovq {lb}, {k:x}",
            "cmp {la}, {most}",
            "ja 4f",
            "cmp {lb}, {most}",
            "ja 4f",
            "vmovq {n}, {u:x}",
            "vextracti128 {u:x}, {u}, 1",
            rice_append!("la", "{n}"),
            "vmovq {n}, {u:x}",
            rice_append!("lb", "{n}"),
            "add {vals}, 32",
            "dec {left}",
            "jnz 2b",
            "jmp 5f",

            "4:",
            "vpcmpgtq {t}, {l}, {limit}",
            "vmovdqu [{kept}], {x}",
            "vmovdqu [{kept} + 32], {l}",
            "vptest {t}, {t}",
            "jnz 5f",
            rice_append_pair!(0),
            rice_append_pair!(8),
            rice_append_pair!(16),
            rice_append_pair!(24),
            "add {vals}, 32",
            "dec {left}",
            "jnz 2b",
            "5:",
            x = out(ymm_reg) _,
            l = out(ymm_reg) _,
            t = out(ymm_reg) _,
            u = out(ymm_reg) _,
            k = out(ymm_reg) _,
            shift = in(xmm_reg) _mm_cvtsi32_si128(parameter as i32),
            low_mask = in(ymm_reg) _mm256_set1_epi32((1 << parameter) - 1),
            stop_bit = in(ymm_reg) _mm256_set1_epi32(1 << parameter),
            low_and_stop_bits = in(ymm_reg) _mm256_set1_epi32(parameter as i32 + 1),
            first = in(ymm_reg) _mm256_set1_epi64x(0xffff_ffff),
            limit = in(ymm_reg) _mm256_set1_epi64x(i64::from(RICE_APPEND_MAX_BITS)),
            parameter = in(reg) parameter,
            fours = const RICE_FOURS_MAX_PARAMETER,
            most = const RICE_APPEND_MAX_BITS,
            kept = in(reg) kept.as_mut_ptr(),
            vals = inout(reg) vals.as_ptr() => _,
            out = inout(reg) end,
            acc = inout(reg) *accum,
            w = inout(reg) waiting,
            left = inout(reg) left,
            la = out(reg) _,
            lb = out(reg) _,
            n = out(reg) _,
            c = out(reg) _,
            options(nostack),
        );
    }
    *bits = waiting as u32;
    (8 * (groups - left), end as usize - start as usize)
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

    /// Four at once give what the portable kernel gives for each windowed signal, and leave the
    /// hash right.
    #[test]
    fn four_autocorrelations_match_the_portable_ones() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(23);
        let bytes: Vec<u8> = (0..40_000).map(|_| rng.next() as u8).collect();
        for max_lag in 1u32..=13 {
            let four = autocorrelation_four(max_lag).unwrap();
            let portable = lpc::autocorrelation_kernel(max_lag);
            for (case, n) in [1usize, 2, 15, 16, 17, 192, 255, 256, 257, 700, 1365, 4096, 4608].into_iter().enumerate() {
                for parts in [1usize, 2, 3] {
                    let bits = [16, 24, 32][(case + parts) % 3];
                    let data: [Vec<i32>; 4] = std::array::from_fn(|i| signal(n, bits, i, &mut rng));
                    let window: Vec<f32> = (0..n).map(|_| (rng.next() % 1000) as f32 / 999.0).collect();
                    let half = n / parts / 2;
                    let (len, pieces) = match parts {
                        1 => (n, [&window[..], &[][..]]),
                        _ => (2 * half, [&window[..half], &window[n - half..]]),
                    };
                    let job = lpc::Four { signals: std::array::from_fn(|i| &data[i][n - len..]), two: false, window: pieces };
                    let want: Vec<[f64; 36]> = job
                        .signals
                        .iter()
                        .map(|signal| {
                            let whole = pieces.concat();
                            let windowed: Vec<f64> = signal.iter().zip(&whole).map(|(&x, &w)| f64::from(x as f32 * w)).collect();
                            let mut autoc = [0.0; 36];
                            portable(&windowed, max_lag.min(len as u32), &mut autoc);
                            autoc
                        })
                        .collect();
                    for (before, hashed, ahead) in [(0usize, 0usize, 0usize), (5, 1000, n), (0, 16_384, n), (64, 24_576, 3 * n), (33, 39_000, 0)] {
                        let mut md5 = md5::Md5::new();
                        md5.update(&bytes[..before]);
                        let mut deferred = md5.defer(&bytes[before..before + hashed]);
                        let mut got = [[0.0; MAX_LPC_ORDER + 1]; 4];
                        four(&job, &mut got, ahead, if hashed == 0 { None } else { Some(&mut deferred) });
                        drop(deferred);
                        let mut whole = md5::Md5::new();
                        whole.update(&bytes[..before + hashed]);
                        assert_eq!(md5.finalize(), whole.finalize(), "hash: lag {max_lag} length {n} parts {parts}");
                        for (i, (got, want)) in got.iter().zip(&want).enumerate() {
                            for lag in 0..(max_lag as usize).min(len) {
                                assert_eq!(got[lag].to_bits(), want[lag].to_bits(), "signal {i} length {n} parts {parts} lag {lag} of {max_lag}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn four_predictors_match_the_plain_ones() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(41);
        for case in 0..60 {
            for max_order in [1usize, 2, 6, 8, 12, 32] {
                let mut autoc = [[0.0; MAX_LPC_ORDER + 1]; 4];
                for (i, autoc) in autoc.iter_mut().enumerate() {
                    let data = windowed(500, (case + i) % 9, &mut rng);
                    lpc::autocorrelation_kernel(33)(&data, 33, autoc);
                }
                match case {
                    0 => autoc[2] = [0.0; MAX_LPC_ORDER + 1],
                    1 => autoc[3] = [1.0; MAX_LPC_ORDER + 1],
                    _ => {}
                }
                let mut rows = [[[0.0; 4]; MAX_LPC_ORDER]; MAX_LPC_ORDER];
                let mut errors = [[0.0; 4]; MAX_LPC_ORDER];
                let ok = lp_coefficients_of_four(&autoc, max_order, &mut rows, &mut errors);
                assert_eq!(ok, case > 1);
                if !ok {
                    continue;
                }
                for i in 0..4 {
                    let mut lp = [[0f32; MAX_LPC_ORDER]; MAX_LPC_ORDER];
                    let mut error = [0.0; MAX_LPC_ORDER];
                    let mut reached = max_order as u32;
                    lpc::compute_lp_coefficients(&autoc[i], &mut reached, &mut lp, &mut error);
                    assert_eq!(reached as usize, max_order);
                    for row in 0..max_order {
                        assert_eq!(errors[row][i].to_bits(), error[row].to_bits(), "signal {i} order {}", row + 1);
                        for j in 0..=row {
                            assert_eq!(((-rows[row][j][i]) as f32).to_bits(), lp[row][j].to_bits(), "signal {i} order {}", row + 1);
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
                                pairs_avx2,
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

                // the one that goes with the MD5
                if bits <= 25 {
                    let mut want = [0f32; 5];
                    let order = fixed::compute_best_predictor_wide(&data, 4, n as u32, &mut want);
                    let bytes: Vec<u8> = (0..3000).map(|_| rng.next() as u8).collect();
                    let mut plain = md5::Md5::new();
                    plain.update(&bytes);
                    let hash = plain.finalize();
                    for version in 0..4 {
                        let mut got = [1f32; 5];
                        let mut md5 = md5::Md5::new();
                        let mut deferred = md5.defer(&bytes);
                        let found = match version {
                            0 => fixed_compute_best_predictor_hashing(&data, 4, n as u32, &mut got, bits, None),
                            1 => fixed_compute_best_predictor_hashing(&data, 4, n as u32, &mut got, bits, Some(&mut deferred)),
                            // SAFETY: AVX2 is there (`no_avx2`).
                            2 => unsafe { fixed_avx2::fixed_best_predictor_hashing::<true>(&data, 4, n as u32, &mut got, bits, Some(&mut deferred)) },
                            _ if bits > 23 => continue,
                            // SAFETY: as above.
                            _ => unsafe { fixed_avx2::fixed_best_predictor_hashing::<false>(&data, 4, n as u32, &mut got, bits, Some(&mut deferred)) },
                        };
                        drop(deferred);
                        assert_eq!((found, got.map(f32::to_bits)), (order, want.map(f32::to_bits)), "bits {bits} case {case} version {version}");
                        assert_eq!(md5.finalize(), hash);
                    }
                }

                // the AVX2 ones too where the processor takes the others
                for wide in [false, true] {
                    let mut want = [0f32; 5];
                    let mut got = [1f32; 5];
                    let portable = if wide { fixed::compute_best_predictor_wide } else { fixed::compute_best_predictor };
                    let order = portable(&data, 4, n as u32, &mut want);
                    // SAFETY: AVX2 is there (`no_avx2`).
                    let found = unsafe {
                        if wide {
                            fixed_avx2::fixed_best_predictor_64(&data, 4, n as u32, &mut got)
                        } else {
                            fixed_avx2::fixed_best_predictor_32(&data, 4, n as u32, &mut got)
                        }
                    };
                    assert_eq!((found, got.map(f32::to_bits)), (order, want.map(f32::to_bits)), "bits {bits} case {case}");
                }

                // their residuals
                for order in 0..=4u32 {
                    let mut want = vec![0i32; n];
                    let mut got = vec![1i32; n];
                    fixed::compute_residual(&data, 4, n as u32, order, &mut want);
                    fixed_compute_residual(&data, 4, n as u32, order, &mut got);
                    assert_eq!(got, want, "bits {bits} case {case} order {order}");

                    // and with the MD5, of more than there is time for and of less
                    for len in [1000usize, 200] {
                        let bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
                        let (mut plain, mut md5) = (md5::Md5::new(), md5::Md5::new());
                        plain.update(&bytes);
                        let mut deferred = md5.defer(&bytes);
                        got.fill(1);
                        fixed_compute_residual_hashing(&data, 4, n as u32, order, &mut got, &mut deferred);
                        drop(deferred);
                        assert_eq!(got, want, "bits {bits} case {case} order {order}");
                        assert_eq!(md5.finalize(), plain.finalize());
                    }
                }

                // the input: its range and the split into two channels
                for shift in [0u32, 1, 8, 31] {
                    assert_eq!(sample_range(&data, shift), frame::sample_range(&data, shift), "bits {bits} case {case}");
                    let frames = data.len() / 2;
                    let (mut want_l, mut want_r) = (vec![0i32; frames], vec![0i32; frames]);
                    let (mut got_l, mut got_r) = (vec![1i32; frames], vec![1i32; frames]);
                    let range = frame::deinterleave_stereo(&data[..2 * frames], shift, &mut want_l, &mut want_r);
                    assert_eq!(range, frame::sample_range(&data[..2 * frames], shift));
                    assert_eq!(deinterleave_stereo(&data[..2 * frames], shift, &mut got_l, &mut got_r), range);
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
                for (bps, max_limit) in [8u32, 16, 24, 32].into_iter().flat_map(|bps| [(bps, 8), (bps, 6), (bps, 5), (bps, 3)]) {
                    let residual = signal(residual_samples as usize, bps, rng.below(3), &mut rng);
                    let max_limit = blocksize.trailing_zeros().min(max_limit);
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
                        // and the parameters picked from them
                        let mut from = 0;
                        for order in (min_order..=max_order).rev() {
                            for limit in [15, 31] {
                                let (mut a, mut b) = (([0u32; 256], 7), ([0u32; 256], 7));
                                let ok = frame::set_partitioned_rice(&want[from..], residual_samples, predictor_order, limit, order, &mut a.0, &mut a.1);
                                assert_eq!(set_partitioned_rice(&want[from..], residual_samples, predictor_order, limit, order, &mut b.0, &mut b.1), ok);
                                assert!(!ok || a == b, "blocksize {blocksize} order {predictor_order} bps {bps} partition order {order}");
                            }
                            from += 1 << order;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn residual_and_sums_match_the_portable_ones() {
        if no_avx2() {
            return;
        }
        let mut rng = Rng(0x5a5a_1234_9876);
        for (blocksize, partition_order) in [(4096usize, 6u32), (4096, 3), (4608, 5), (192, 0), (1152, 4)] {
            for order in 1..=32usize {
                for bps in [8u32, 16, 17] {
                    let data = signal(blocksize + 2, bps.min(16), rng.below(3), &mut rng);
                    let mut coeff = [0i32; MAX_LPC_ORDER];
                    coeff[..order].iter_mut().for_each(|c| *c = rng.below(1024) as i32 - 512);
                    let (at, n) = (order + 2, blocksize - order);
                    let (mut want, mut got) = (vec![0i32; n], vec![1i32; n]);
                    let (mut want_sums, mut got_sums) = (vec![0u64; 128], vec![0u64; 128]);
                    let mut forms = SignalForms::default();
                    let (from, to) = (partition_order / 2, partition_order);
                    let did = residual_and_sums(
                        &data, at, n as u32, &coeff, order as u32, 10, &mut got, &mut forms, bps, from..=to, &mut got_sums,
                    );
                    assert_eq!(did, (blocksize >> to) >= order + 8, "block {blocksize} order {order} bits {bps}");
                    if did {
                        lpc::compute_residual_from_qlp_coefficients(&data, at, n as u32, &coeff, order as u32, 10, &mut want, &mut SignalForms::default());
                        frame::precompute_partition_info_sums(&want, &mut want_sums, n as u32, order as u32, from, to, bps);
                        assert_eq!(got, want, "block {blocksize} order {order} bits {bps}");
                        assert_eq!(got_sums, want_sums, "block {blocksize} order {order} bits {bps}");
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
        // two symbols and four of just the most bits there may be, and of a few more or less
        for parameter in [0u32, 1, 5, 11, 12, 20, 25] {
            for total in 50..=62 {
                for (count, at) in [(2usize, 0usize), (2, 4), (2, 6), (4, 0), (4, 4)] {
                    let Some(high) = u32::checked_sub(total, count as u32 * (parameter + 1)) else { continue };
                    let mut vals = [0i32; 24];
                    vals[8 + at + count - 1] = ((high as i64) << parameter >> 1) as i32;
                    let (mut plain, mut fast) = (BitWriter::new(), BitWriter::new());
                    fast.set_rice_kernel(Some(write_rice));
                    for writer in [&mut plain, &mut fast] {
                        assert!(writer.write_raw_uint32(5, 7));
                        writer.write_rice_signed_block(&vals, parameter);
                        writer.zero_pad_to_byte_boundary();
                    }
                    assert!(plain.bytes() == fast.bytes(), "parameter {parameter}, {count} of {total} bits at {at}");
                }
            }
        }
        // a length that 32 bits don't hold
        assert_eq!(write_rice(&[i32::MIN; 8], 0, &mut [0u8; 64], &mut 0, &mut 0), (0, 0));
        assert_eq!(write_rice(&[i32::MIN + 1; 8], 0, &mut [0u8; 64], &mut 0, &mut 0), (0, 0));
        // no room, no symbols
        let (mut accum, mut bits) = (0u64, 0u32);
        assert_eq!(write_rice(&[1; 64], 3, &mut [0u8; 35], &mut accum, &mut bits), (0, 0));
        assert_eq!(write_rice(&[1; 64], 3, &mut [0u8; 36], &mut accum, &mut bits).0, 8);
    }
}
