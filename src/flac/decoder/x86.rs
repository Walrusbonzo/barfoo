// Vector kernels for the decoder on x86-64. The arithmetic is that of FLAC__lpc_restore_signal
// and FLAC__lpc_restore_signal_wide in src/libFLAC/lpc.c; the method is not libFLAC's.
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Hand-written vector code for undoing linear prediction, two or four channels at a time:
//! AVX2 throughout, and AVX-512 for one case that AVX2 has too few registers for.
//!
//! # Why several channels
//!
//! Each sample is `residual + (sum of coefficient * earlier sample) >> shift`, and the newest
//! of those earlier samples is the one just computed. However the sum is arranged, a sample
//! cannot be finished sooner than a multiply, two additions and a shift after the one before
//! it: six cycles. The scalar loops in `restore.rs` already run close to that. A vector
//! register does not make the chain shorter, but the channels of a frame are separate chains,
//! and one vector instruction can advance two of them: one channel lives in the low half of
//! each 256-bit register and another in the high half. A second pair of channels in a second
//! set of registers fills cycles that the first pair spends waiting. On the processor this was
//! written on (a Zen 4), a pair takes about as long as one channel does in the scalar code,
//! and four channels take about a third longer than a pair while the sums fit in the
//! registers.
//!
//! # The transposed form
//!
//! The usual way keeps the last `order` samples and forms their dot product with the
//! coefficients for every sample. Here the sums are kept instead. `acc[m]` is what is known
//! so far of the sum for the sample `m` places ahead, and when a sample `x` is known it is
//! multiplied by every coefficient at once and each product is added to the sum of the later
//! sample it belongs to:
//!
//! ```text
//! acc[m + 1 + j] += coefficient[j] * x        for every j, x being the sample at place m
//! ```
//!
//! Only the product with `coefficient[0]` is in the chain from one sample to the next, and it
//! is done on its own; the other products have a sample period or more to arrive. The samples
//! are taken in blocks (four at a time with 32-bit sums, two with 64-bit sums), so that the
//! sums stay put in their registers while a block is worked through and move along by a whole
//! register at its end. That needs the coefficients laid out once for each place in the block
//! (`taps`).
//!
//! The sums are the same sums of the same products as in the scalar code, taken in a different
//! order, and wrapping addition does not care about order, so the results are identical for
//! any input, including damaged streams whose values overflow.
//!
//! # Safety
//!
//! Every function here that uses AVX2 is marked `#[target_feature(enable = "avx2")]`. The
//! only callers are the copy of the frame decoder that is itself compiled with AVX2 enabled
//! (and reached only after `is_x86_feature_detected!` said so) and the tests, which ask the
//! processor first. Memory is touched only through slices and fixed-size array references.
//! There are three `unsafe` blocks outside the tests: the unaligned load and the unaligned
//! store of four `i32`s through such a reference, and the call of the AVX-512 loop, which is
//! made only after the processor has been asked for AVX-512F and AVX-512BW.

use std::arch::x86_64::*;

use super::restore;

/// Loads four samples.
#[inline(always)]
fn load4(v: &[i32; 4]) -> __m128i {
    // SAFETY: `v` is a valid reference to 16 readable bytes, the load is unaligned, and SSE2
    // is part of the x86-64 baseline.
    unsafe { _mm_loadu_si128(v.as_ptr().cast()) }
}

/// Stores four samples.
#[inline(always)]
fn store4(v: &mut [i32; 4], x: __m128i) {
    // SAFETY: `v` is a valid exclusive reference to 16 writable bytes, the store is
    // unaligned, and SSE2 is part of the x86-64 baseline.
    unsafe { _mm_storeu_si128(v.as_mut_ptr().cast(), x) }
}

/// The four values of `values` from `at` on, or zeros if there are not four.
#[inline(always)]
fn four_at(values: &[i32], at: usize) -> __m128i {
    match values.get(at..).and_then(|tail| tail.first_chunk::<4>()) {
        Some(four) => load4(four),
        None => load4(&[0; 4]),
    }
}

/// The largest predictor order.
const MAX_ORDER: usize = 32;

/// One channel whose prediction is to be undone: `data` starts with one warm-up sample per
/// coefficient, followed by the residual.
pub(super) struct Channel<'a> {
    pub data: &'a mut [i32],
    pub coefficients: &'a [i32],
    pub shift: u32,
}

/// The plain loop over `data[from..to]` with 32-bit arithmetic.
#[inline(always)]
fn plain_narrow(data: &mut [i32], coefficients: &[i32], shift: u32, from: usize, to: usize) {
    let order = coefficients.len();
    if from < order || to > data.len() {
        return;
    }
    for i in from..to {
        let mut sum = 0i32;
        for (&c, &h) in coefficients.iter().zip(data[i - order..i].iter().rev()) {
            sum = sum.wrapping_add(c.wrapping_mul(h));
        }
        data[i] = data[i].wrapping_add(sum >> shift);
    }
}

/// The plain loop over `data[from..to]` with 64-bit arithmetic.
#[inline(always)]
fn plain_wide(data: &mut [i32], coefficients: &[i32], shift: u32, from: usize, to: usize) {
    let order = coefficients.len();
    if from < order || to > data.len() {
        return;
    }
    for i in from..to {
        let mut sum = 0i64;
        for (&c, &h) in coefficients.iter().zip(data[i - order..i].iter().rev()) {
            sum = sum.wrapping_add(i64::from(c).wrapping_mul(i64::from(h)));
        }
        data[i] = i64::from(data[i]).wrapping_add(sum >> shift) as i32;
    }
}

/// Where the coefficients sit in [`Start::taps`]: coefficient `j` is at `TAPS_ORIGIN + j`.
const TAPS_ORIGIN: usize = 4;

/// What a vector loop needs to start one channel at sample `from`. `T` is the type of the
/// sums, `i32` or `i64`.
struct Start<T> {
    /// The first coefficient: the one in the chain from sample to sample.
    first: i32,
    /// The other coefficients, coefficient `j` at `TAPS_ORIGIN + j`, among zeros.
    taps: [i32; TAPS_ORIGIN + MAX_ORDER + 4],
    /// `acc[m]`: the terms of the sum for sample `from + m` that involve only samples before
    /// `from`. So `acc[0]` is the complete sum for sample `from`.
    acc: [T; MAX_ORDER + 4],
    shift: u32,
}

macro_rules! start_from_history {
    ($ty:ty) => {
        impl Start<$ty> {
            /// `data[from - order..from]` must hold finished samples.
            fn new(data: &[i32], from: usize, coefficients: &[i32], shift: u32) -> Self {
                let order = coefficients.len().min(MAX_ORDER);
                let mut start = Start {
                    first: coefficients.first().copied().unwrap_or(0),
                    taps: [0; TAPS_ORIGIN + MAX_ORDER + 4],
                    acc: [0; MAX_ORDER + 4],
                    shift,
                };
                let Some(history) = from.checked_sub(order).and_then(|begin| data.get(begin..from)) else {
                    return start;
                };
                for j in 1..order {
                    start.taps[TAPS_ORIGIN + j] = coefficients[j];
                }
                // Term j of the sum for sample `from + m` is coefficient j times sample
                // `from + m - 1 - j`, which is history[order + m - 1 - j] when j is m or more.
                for m in 0..order {
                    let mut acc: $ty = 0;
                    for j in m..order {
                        acc = acc.wrapping_add(
                            <$ty>::from(coefficients[j]).wrapping_mul(<$ty>::from(history[order + m - 1 - j])),
                        );
                    }
                    start.acc[m] = acc;
                }
                start
            }
        }
    };
}
start_from_history!(i32);
start_from_history!(i64);

/// The samples of every channel from `from` on, in fours, and how many fours all of them have.
#[inline(always)]
fn in_fours<'a, 'c, const P: usize>(
    channels: &'a mut [[Channel<'c>; 2]; P],
    from: usize,
) -> ([[&'a mut [[i32; 4]]; 2]; P], usize) {
    let fours = channels
        .each_mut()
        .map(|pair| pair.each_mut().map(|channel| channel.data.get_mut(from..).unwrap_or_default().as_chunks_mut::<4>().0));
    let count = fours.iter().flatten().map(|channel| channel.len()).min().unwrap_or(0);
    (fours, count)
}

/// The vector loop for `P` pairs of channels with 32-bit sums. `R` registers for each pair
/// hold the sums of the next `4 * R` samples, of which a block of four touches those up to
/// `order + 3` places ahead: the orders may be up to `4 * R - 4`. Works on every channel
/// from `from` on in fours and returns the index it stopped at.
#[target_feature(enable = "avx2")]
#[inline(never)]
fn narrow_loop<const P: usize, const R: usize>(
    channels: &mut [[Channel<'_>; 2]; P],
    from: usize,
    starts: &[[Start<i32>; 2]; P],
) -> usize {
    let zero = _mm256_setzero_si256();
    // Element 0 of each half is the one that counts in `first`, `shift` and `sum`.
    let mut first = [zero; P];
    let mut shift = [zero; P];
    let mut sum = [zero; P];
    let mut acc = [[zero; R]; P];
    // taps[p][s][k]: what the sample at place s of a block is multiplied by for the sums in
    // register k. Element e of register k is the sum 4k + e places from the block's start, so
    // it takes coefficient 4k + e - s - 1; the first coefficient is left out (its slot is 0).
    let mut taps = [[[zero; R]; 4]; P];
    for p in 0..P {
        let [a, b] = &starts[p];
        first[p] = _mm256_setr_epi32(a.first, 0, 0, 0, b.first, 0, 0, 0);
        shift[p] = _mm256_setr_epi32(a.shift as i32, 0, 0, 0, b.shift as i32, 0, 0, 0);
        sum[p] = _mm256_setr_epi32(a.acc[0], 0, 0, 0, b.acc[0], 0, 0, 0);
        for k in 0..R {
            acc[p][k] = _mm256_set_m128i(four_at(&b.acc, 4 * k), four_at(&a.acc, 4 * k));
            for s in 0..4 {
                let at = TAPS_ORIGIN + 4 * k - s - 1;
                taps[p][s][k] = _mm256_set_m128i(four_at(&b.taps, at), four_at(&a.taps, at));
            }
        }
    }

    let (fours, count) = in_fours(channels, from);
    for block in 0..count {
        let mut residual = [zero; P];
        for p in 0..P {
            residual[p] = _mm256_set_m128i(load4(&fours[p][1][block]), load4(&fours[p][0][block]));
        }
        // The block's samples as they are found: element 0 of each half is one of them.
        let mut samples = [[zero; 4]; P];
        // One sample of every channel: the one at place `$s` of the block. (A macro, used
        // four times, because the compiler does not always unroll a loop this large, and
        // everything here depends on the sums staying in registers.)
        macro_rules! step {
            ($s:literal, $residual:expr, $gathered:expr) => {
                for p in 0..P {
                    // The sample's residual and its sum, both in element 0 of each half.
                    let x = _mm256_add_epi32($residual(residual[p]), _mm256_srav_epi32(sum[p], shift[p]));
                    // The chain: the next sample's sum is what has been gathered for it so
                    // far plus the newest sample times the first coefficient. (The low 32
                    // bits of the 64-bit product are the wrapping product.)
                    sum[p] = _mm256_add_epi32($gathered(&acc[p]), _mm256_mul_epu32(x, first[p]));
                    // Off the chain: the newest sample times every other coefficient, each
                    // product added to the sum of the sample it belongs to. The last two
                    // samples of a block reach nothing in the first register.
                    let newest = _mm256_shuffle_epi32::<0>(x);
                    for k in $s / 2..R {
                        acc[p][k] = _mm256_add_epi32(acc[p][k], _mm256_mullo_epi32(newest, taps[p][$s][k]));
                    }
                    samples[p][$s] = x;
                }
            };
        }
        // Two samples side by side in elements 0 and 1, to free a register.
        macro_rules! join {
            ($first:literal, $second:literal) => {
                for p in 0..P {
                    samples[p][$first] = _mm256_unpacklo_epi32(samples[p][$first], samples[p][$second]);
                }
            };
        }
        step!(0, |r| r, |acc: &[__m256i; R]| _mm256_srli_si256::<4>(acc[0]));
        step!(1, |r| _mm256_srli_si256::<4>(r), |acc: &[__m256i; R]| _mm256_srli_si256::<8>(acc[0]));
        join!(0, 1);
        step!(2, |r| _mm256_srli_si256::<8>(r), |acc: &[__m256i; R]| _mm256_srli_si256::<12>(acc[0]));
        step!(3, |r| _mm256_srli_si256::<12>(r), |acc: &[__m256i; R]| acc[1]);
        join!(2, 3);
        for p in 0..P {
            let out = _mm256_unpacklo_epi64(samples[p][0], samples[p][2]);
            store4(&mut fours[p][0][block], _mm256_castsi256_si128(out));
            store4(&mut fours[p][1][block], _mm256_extracti128_si256::<1>(out));
            // The next block's sums are one register along.
            let sums = acc[p];
            acc[p] = std::array::from_fn(|k| if k + 1 < R { sums[k + 1] } else { zero });
        }
    }
    from + 4 * count
}

/// The vector loop for `P` pairs of channels with 64-bit sums. A register holds two sums of
/// each channel, and the samples are taken in blocks of two: the orders may be up to
/// `2 * R - 2`. The shifts must be at most 32.
#[target_feature(enable = "avx2")]
#[inline(never)]
fn wide_loop<const P: usize, const R: usize>(
    channels: &mut [[Channel<'_>; 2]; P],
    from: usize,
    starts: &[[Start<i64>; 2]; P],
) -> usize {
    let zero = _mm256_setzero_si256();
    // The signed multiply reads the low half of each 64-bit element, so a coefficient needs
    // no sign extension. Element 0 of each half is the one that counts in `first`, `shift`
    // and `sum`.
    let mut first = [zero; P];
    let mut shift = [zero; P];
    let mut sum = [zero; P];
    let mut acc = [[zero; R]; P];
    // taps[p][s][k] as in the 32-bit loop, with two sums to a register: element e of register
    // k takes coefficient 2k + e - s - 1.
    let mut taps = [[[zero; R]; 2]; P];
    for p in 0..P {
        let [a, b] = &starts[p];
        first[p] = _mm256_setr_epi32(a.first, 0, 0, 0, b.first, 0, 0, 0);
        shift[p] = _mm256_setr_epi64x(i64::from(a.shift), 0, i64::from(b.shift), 0);
        sum[p] = _mm256_setr_epi64x(a.acc[0], 0, b.acc[0], 0);
        for k in 0..R {
            acc[p][k] = _mm256_setr_epi64x(a.acc[2 * k], a.acc[2 * k + 1], b.acc[2 * k], b.acc[2 * k + 1]);
            for s in 0..2 {
                let at = TAPS_ORIGIN + 2 * k - s - 1;
                taps[p][s][k] =
                    _mm256_setr_epi32(a.taps[at], 0, a.taps[at + 1], 0, b.taps[at], 0, b.taps[at + 1], 0);
            }
        }
    }

    let (fours, count) = in_fours(channels, from);
    for block in 0..count {
        let mut residual = [zero; P];
        for p in 0..P {
            residual[p] = _mm256_set_m128i(load4(&fours[p][1][block]), load4(&fours[p][0][block]));
        }
        // The four samples as they are found: element 0 of each half is one of them.
        let mut samples = [[zero; 4]; P];
        // One sample of every channel: sample `$index` of the four, at place `$s` of its
        // block of two. (A macro for the same reason as in the 32-bit loop.)
        macro_rules! step {
            ($index:literal, $s:literal, $residual:expr, $gathered:expr) => {
                for p in 0..P {
                    // The sample is the residual plus the low 32 bits of the shifted sum.
                    // With a shift of at most 32 those bits all come from the sum itself, so
                    // a logical shift gives them as well as an arithmetic one would. Only
                    // element 0 of each half means anything; the multiplies below read
                    // nothing above it.
                    let x = _mm256_add_epi32($residual(residual[p]), _mm256_srlv_epi64(sum[p], shift[p]));
                    sum[p] = _mm256_add_epi64($gathered(&acc[p]), _mm256_mul_epi32(x, first[p]));
                    // Nothing reaches the first register: its two sums are this block's own.
                    let newest = _mm256_shuffle_epi32::<0>(x);
                    for k in 1..R {
                        acc[p][k] = _mm256_add_epi64(acc[p][k], _mm256_mul_epi32(newest, taps[p][$s][k]));
                    }
                    samples[p][$index] = x;
                }
            };
        }
        // The next block's sums are one register along.
        macro_rules! next_block {
            () => {
                for p in 0..P {
                    let sums = acc[p];
                    acc[p] = std::array::from_fn(|k| if k + 1 < R { sums[k + 1] } else { zero });
                }
            };
        }
        // Two samples side by side in elements 0 and 1, to free a register.
        macro_rules! join {
            ($first:literal, $second:literal) => {
                for p in 0..P {
                    samples[p][$first] = _mm256_unpacklo_epi32(samples[p][$first], samples[p][$second]);
                }
            };
        }
        step!(0, 0, |r| r, |acc: &[__m256i; R]| _mm256_srli_si256::<8>(acc[0]));
        step!(1, 1, |r| _mm256_srli_si256::<4>(r), |acc: &[__m256i; R]| acc[1]);
        next_block!();
        join!(0, 1);
        step!(2, 0, |r| _mm256_srli_si256::<8>(r), |acc: &[__m256i; R]| _mm256_srli_si256::<8>(acc[0]));
        step!(3, 1, |r| _mm256_srli_si256::<12>(r), |acc: &[__m256i; R]| acc[1]);
        next_block!();
        join!(2, 3);
        for p in 0..P {
            let out = _mm256_unpacklo_epi64(samples[p][0], samples[p][2]);
            store4(&mut fours[p][0][block], _mm256_castsi256_si128(out));
            store4(&mut fours[p][1][block], _mm256_extracti128_si256::<1>(out));
        }
    }
    from + 4 * count
}

/// True if this processor has the AVX-512 instructions that the loops for four channels in
/// one set of registers use.
#[inline]
pub(super) fn has_avx512() -> bool {
    std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512bw")
}

/// Four 128-bit values side by side in a 512-bit register, the first lowest.
#[target_feature(enable = "avx512f")]
#[inline]
fn side_by_side(values: [__m128i; 4]) -> __m512i {
    let low = _mm256_set_m128i(values[1], values[0]);
    let high = _mm256_set_m128i(values[3], values[2]);
    _mm512_inserti64x4::<1>(_mm512_castsi256_si512(low), high)
}

/// The samples of four channels from `from` on, in fours, and how many fours all of them have.
#[inline(always)]
fn four_in_fours<'a, 'c>(channels: &'a mut [Channel<'c>; 4], from: usize) -> ([&'a mut [[i32; 4]]; 4], usize) {
    let fours =
        channels.each_mut().map(|channel| channel.data.get_mut(from..).unwrap_or_default().as_chunks_mut::<4>().0);
    let count = fours.iter().map(|channel| channel.len()).min().unwrap_or(0);
    (fours, count)
}

/// [`wide_loop`] for four channels in 512-bit registers: each channel has a quarter of every
/// register, and with thirty-two registers no sum has to wait in memory, which is what holds
/// the two-pair loop back at high orders. The orders may be up to `2 * R - 2`; the shifts
/// must be at most 32.
#[target_feature(enable = "avx512f,avx512bw")]
#[inline(never)]
fn wide_loop_512<const R: usize>(channels: &mut [Channel<'_>; 4], from: usize, starts: &[Start<i64>; 4]) -> usize {
    let zero = _mm512_setzero_si512();
    let first = side_by_side(starts.each_ref().map(|start| _mm_cvtsi32_si128(start.first)));
    let shift = side_by_side(starts.each_ref().map(|start| _mm_set_epi64x(0, i64::from(start.shift))));
    let mut sum = side_by_side(starts.each_ref().map(|start| _mm_set_epi64x(0, start.acc[0])));
    let mut acc = [zero; R];
    let mut taps = [[zero; R]; 2];
    for k in 0..R {
        acc[k] = side_by_side(starts.each_ref().map(|start| _mm_set_epi64x(start.acc[2 * k + 1], start.acc[2 * k])));
        for s in 0..2 {
            let at = TAPS_ORIGIN + 2 * k - s - 1;
            taps[s][k] =
                side_by_side(starts.each_ref().map(|start| _mm_setr_epi32(start.taps[at], 0, start.taps[at + 1], 0)));
        }
    }

    let (fours, count) = four_in_fours(channels, from);
    let [fours_0, fours_1, fours_2, fours_3] = fours;
    for block in 0..count {
        let residual = side_by_side([
            load4(&fours_0[block]),
            load4(&fours_1[block]),
            load4(&fours_2[block]),
            load4(&fours_3[block]),
        ]);
        // As in `wide_loop`.
        macro_rules! step {
            ($s:literal, $residual:expr, $gathered:expr) => {{
                let x = _mm512_add_epi32($residual, _mm512_srlv_epi64(sum, shift));
                sum = _mm512_add_epi64($gathered, _mm512_mul_epi32(x, first));
                let newest = _mm512_shuffle_epi32::<0>(x);
                for k in 1..R {
                    acc[k] = _mm512_add_epi64(acc[k], _mm512_mul_epi32(newest, taps[$s][k]));
                }
                x
            }};
        }
        macro_rules! next_block {
            () => {
                let sums = acc;
                acc = std::array::from_fn(|k| if k + 1 < R { sums[k + 1] } else { zero });
            };
        }
        let x0 = step!(0, residual, _mm512_bsrli_epi128::<8>(acc[0]));
        let x1 = step!(1, _mm512_bsrli_epi128::<4>(residual), acc[1]);
        next_block!();
        let low = _mm512_unpacklo_epi32(x0, x1);
        let x2 = step!(0, _mm512_bsrli_epi128::<8>(residual), _mm512_bsrli_epi128::<8>(acc[0]));
        let x3 = step!(1, _mm512_bsrli_epi128::<12>(residual), acc[1]);
        next_block!();
        let out = _mm512_unpacklo_epi64(low, _mm512_unpacklo_epi32(x2, x3));
        store4(&mut fours_0[block], _mm512_castsi512_si128(out));
        store4(&mut fours_1[block], _mm512_extracti32x4_epi32::<1>(out));
        store4(&mut fours_2[block], _mm512_extracti32x4_epi32::<2>(out));
        store4(&mut fours_3[block], _mm512_extracti32x4_epi32::<3>(out));
    }
    from + 4 * count
}

/// The highest order the 64-bit vector loop takes: beyond it the sums no longer fit in the
/// registers and the scalar loops are faster.
pub(super) const WIDE_MAX_ORDER: usize = 18;

/// Up to this order, two pairs of channels side by side with 32-bit sums are quicker than
/// one pair after the other. Beyond it the sums of four channels do not fit in the sixteen
/// registers of AVX2. (Measured on a Zen 4, like the two limits below.)
const NARROW_FOUR_MAX_ORDER: usize = 16;

/// The same for 64-bit sums, which take twice the registers.
const WIDE_FOUR_MAX_ORDER: usize = 10;

/// True if undoing predictors of orders up to `order` in four channels at once
/// ([`lpc_restore_four`]) is quicker than two and two.
#[inline]
pub(super) fn four_at_once_pays(order: usize, wide: bool) -> bool {
    if wide {
        order <= WIDE_FOUR_MAX_ORDER || (order <= WIDE_MAX_ORDER && has_avx512())
    } else {
        order <= NARROW_FOUR_MAX_ORDER
    }
}

/// Undoes linear prediction in four channels at once, with 64-bit arithmetic if `wide` and
/// 32-bit if not. The loop is the one for two pairs in 256-bit registers, or, for 64-bit sums
/// of orders that one handles badly, the AVX-512 loop where the processor has it.
#[target_feature(enable = "avx2")]
pub(super) fn lpc_restore_four(channels: [[Channel<'_>; 2]; 2], wide: bool) {
    if wide {
        let order = channels.iter().flatten().map(|channel| channel.coefficients.len()).max().unwrap_or(0);
        lpc_restore_wide(channels, order > WIDE_FOUR_MAX_ORDER);
    } else {
        lpc_restore_narrow(channels);
    }
}

/// Undoes linear prediction in two channels at once.
#[target_feature(enable = "avx2")]
pub(super) fn lpc_restore_pair(channels: [Channel<'_>; 2], wide: bool) {
    if wide {
        lpc_restore_wide([channels], false);
    } else {
        lpc_restore_narrow([channels]);
    }
}

/// Undoes linear prediction in `P` pairs of channels at once with 32-bit arithmetic: the same
/// results as [`restore::lpc_restore`] on each. The shifts are 0 to 31.
#[target_feature(enable = "avx2")]
pub(super) fn lpc_restore_narrow<const P: usize>(mut channels: [[Channel<'_>; 2]; P]) {
    let len = channels[0][0].data.len();
    let mut from = 0;
    let mut suitable = P > 0;
    for channel in channels.iter_mut().flatten() {
        channel.shift &= 31;
        let order = channel.coefficients.len();
        from = from.max(order);
        suitable &= (1..=MAX_ORDER).contains(&order) && channel.data.len() == len;
    }
    if !suitable || len < from + 4 {
        // Nothing for the vector loop to do, or not channels it can take together.
        for channel in channels.iter_mut().flatten() {
            restore::lpc_restore(channel.data, channel.coefficients, channel.shift, true);
        }
        return;
    }
    // Bring the channels of lower order up to where the highest starts.
    let starts = channels.each_mut().map(|pair| {
        pair.each_mut().map(|channel| {
            plain_narrow(channel.data, channel.coefficients, channel.shift, channel.coefficients.len(), from);
            Start::<i32>::new(channel.data, from, channel.coefficients, channel.shift)
        })
    });
    let done = match from {
        0..=4 => narrow_loop::<P, 2>(&mut channels, from, &starts),
        5..=8 => narrow_loop::<P, 3>(&mut channels, from, &starts),
        9..=12 => narrow_loop::<P, 4>(&mut channels, from, &starts),
        13..=16 => narrow_loop::<P, 5>(&mut channels, from, &starts),
        17..=24 => narrow_loop::<P, 7>(&mut channels, from, &starts),
        _ => narrow_loop::<P, 9>(&mut channels, from, &starts),
    };
    for channel in channels.iter_mut().flatten() {
        plain_narrow(channel.data, channel.coefficients, channel.shift, done, len);
    }
}

/// Undoes linear prediction in `P` pairs of channels at once with 64-bit arithmetic: the same
/// results as [`restore::lpc_restore_wide`] on each. `wider` sends two pairs through the
/// AVX-512 loop on processors that have it.
#[target_feature(enable = "avx2")]
pub(super) fn lpc_restore_wide<const P: usize>(mut channels: [[Channel<'_>; 2]; P], wider: bool) {
    let len = channels[0][0].data.len();
    let mut from = 0;
    let mut suitable = P > 0;
    for channel in channels.iter_mut().flatten() {
        channel.shift &= 63;
        let order = channel.coefficients.len();
        from = from.max(order);
        suitable &= (1..=WIDE_MAX_ORDER).contains(&order) && channel.shift <= 32 && channel.data.len() == len;
    }
    if !suitable || len < from + 4 {
        for channel in channels.iter_mut().flatten() {
            restore::lpc_restore_wide(channel.data, channel.coefficients, channel.shift, true);
        }
        return;
    }
    let starts = channels.each_mut().map(|pair| {
        pair.each_mut().map(|channel| {
            plain_wide(channel.data, channel.coefficients, channel.shift, channel.coefficients.len(), from);
            Start::<i64>::new(channel.data, from, channel.coefficients, channel.shift)
        })
    });
    let done = 'done: {
        if P == 2 && wider && has_avx512() {
            let four = <&mut [Channel<'_>; 4]>::try_from(channels.as_flattened_mut());
            let four_starts = <&[Start<i64>; 4]>::try_from(starts.as_flattened());
            if let (Ok(four), Ok(starts)) = (four, four_starts) {
                // SAFETY: `wide_loop_512` needs AVX-512F and AVX-512BW beyond what this
                // function has, and `has_avx512` has just said that the processor has both.
                break 'done unsafe {
                    match from {
                        0..=4 => wide_loop_512::<3>(four, from, starts),
                        5..=6 => wide_loop_512::<4>(four, from, starts),
                        7..=8 => wide_loop_512::<5>(four, from, starts),
                        9..=10 => wide_loop_512::<6>(four, from, starts),
                        11..=12 => wide_loop_512::<7>(four, from, starts),
                        13..=14 => wide_loop_512::<8>(four, from, starts),
                        15..=16 => wide_loop_512::<9>(four, from, starts),
                        _ => wide_loop_512::<10>(four, from, starts),
                    }
                };
            }
        }
        match from {
            0..=4 => wide_loop::<P, 3>(&mut channels, from, &starts),
            5..=6 => wide_loop::<P, 4>(&mut channels, from, &starts),
            7..=8 => wide_loop::<P, 5>(&mut channels, from, &starts),
            9..=10 => wide_loop::<P, 6>(&mut channels, from, &starts),
            11..=12 => wide_loop::<P, 7>(&mut channels, from, &starts),
            13..=14 => wide_loop::<P, 8>(&mut channels, from, &starts),
            15..=16 => wide_loop::<P, 9>(&mut channels, from, &starts),
            _ => wide_loop::<P, 10>(&mut channels, from, &starts),
        }
    };
    for channel in channels.iter_mut().flatten() {
        plain_wide(channel.data, channel.coefficients, channel.shift, done, len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 32) as u32
        }

        fn signed(&mut self, bits: u32) -> i32 {
            (self.next() as i32) >> (32 - bits)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    /// The loops of lpc.c, written out plainly.
    fn reference(data: &mut [i32], c: &[i32], shift: u32, wide: bool) {
        for i in c.len()..data.len() {
            if wide {
                let mut sum = 0i64;
                for (j, &cj) in c.iter().enumerate() {
                    sum = sum.wrapping_add(i64::from(cj).wrapping_mul(i64::from(data[i - 1 - j])));
                }
                data[i] = i64::from(data[i]).wrapping_add(sum >> shift) as i32;
            } else {
                let mut sum = 0i32;
                for (j, &cj) in c.iter().enumerate() {
                    sum = sum.wrapping_add(cj.wrapping_mul(data[i - 1 - j]));
                }
                data[i] = data[i].wrapping_add(sum >> shift);
            }
        }
    }

    /// Runs one pair through the kernel and the reference and compares.
    fn check(a: &[i32], ca: &[i32], sa: u32, b: &[i32], cb: &[i32], sb: u32, wide: bool, what: &str) {
        let (mut want_a, mut want_b) = (a.to_vec(), b.to_vec());
        reference(&mut want_a, ca, sa, wide);
        reference(&mut want_b, cb, sb, wide);
        let (mut got_a, mut got_b) = (a.to_vec(), b.to_vec());
        let pair = [
            Channel { data: &mut got_a, coefficients: ca, shift: sa },
            Channel { data: &mut got_b, coefficients: cb, shift: sb },
        ];
        // SAFETY: the callers have checked that the processor has AVX2.
        unsafe {
            lpc_restore_pair(pair, wide);
        }
        let (oa, ob, len) = (ca.len(), cb.len(), a.len());
        assert_eq!(got_a, want_a, "first channel: orders {oa} and {ob}, length {len}, wide {wide}, {what}");
        assert_eq!(got_b, want_b, "second channel: orders {oa} and {ob}, length {len}, wide {wide}, {what}");
    }

    /// Runs four channels through the kernels for four and compares with the reference: once
    /// as two pairs in 256-bit registers, and once more in 512-bit registers if the processor
    /// has them.
    fn check_four(data: [&[i32]; 4], coefficients: [&[i32]; 4], shifts: [u32; 4], wide: bool, what: &str) {
        let mut want = data.map(|d| d.to_vec());
        for i in 0..4 {
            reference(&mut want[i], coefficients[i], shifts[i], wide);
        }
        for wider in [false, true] {
            if wider && !(wide && has_avx512()) {
                continue;
            }
            let mut got = data.map(|d| d.to_vec());
            let [g0, g1, g2, g3] = &mut got;
            let channels = [
                [
                    Channel { data: g0, coefficients: coefficients[0], shift: shifts[0] },
                    Channel { data: g1, coefficients: coefficients[1], shift: shifts[1] },
                ],
                [
                    Channel { data: g2, coefficients: coefficients[2], shift: shifts[2] },
                    Channel { data: g3, coefficients: coefficients[3], shift: shifts[3] },
                ],
            ];
            // SAFETY: the callers have checked that the processor has AVX2.
            unsafe {
                if wide {
                    lpc_restore_wide(channels, wider);
                } else {
                    lpc_restore_narrow(channels);
                }
            }
            let orders = coefficients.map(|c| c.len());
            for i in 0..4 {
                let length = data[i].len();
                assert_eq!(
                    got[i], want[i],
                    "channel {i} of four: orders {orders:?}, length {length}, wide {wide}, 512-bit {wider}, {what}"
                );
            }
        }
    }

    /// Values of every size, with the extremes well represented.
    fn varied(rng: &mut Lcg, len: usize, bits: u32) -> Vec<i32> {
        (0..len)
            .map(|_| match rng.below(16) {
                0 => i32::MAX >> (32 - bits),
                1 => i32::MIN >> (32 - bits),
                2 => 0,
                3 => -1,
                _ => rng.signed(bits),
            })
            .collect()
    }

    #[test]
    fn pairs_match_the_plain_loops_at_every_order() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut rng = Lcg(2026);
        for order_a in 1..=32usize {
            for order_b in 1..=32usize {
                let from = order_a.max(order_b);
                // Lengths around the start of the vector loop and around its step of four.
                let lengths = [from + 1, from + 3, from + 4, from + 5, from + 7, from + 8, from + 9, from + 63, 200];
                let length = lengths[(order_a * 7 + order_b) % lengths.len()];
                for wide in [false, true] {
                    // Music-like: small residual, 12 or 15-bit coefficients.
                    let precision = if wide { 15 } else { 12 };
                    let ca: Vec<i32> = (0..order_a).map(|_| rng.signed(precision)).collect();
                    let cb: Vec<i32> = (0..order_b).map(|_| rng.signed(precision)).collect();
                    let a: Vec<i32> = (0..length).map(|_| rng.signed(if wide { 20 } else { 10 })).collect();
                    let b: Vec<i32> = (0..length).map(|_| rng.signed(if wide { 20 } else { 10 })).collect();
                    let (sa, sb) = (rng.below(16) as u32, rng.below(16) as u32);
                    check(&a, &ca, sa, &b, &cb, sb, wide, "small values");
                }
            }
        }
    }

    #[test]
    fn pairs_wrap_as_the_plain_loops_do() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut rng = Lcg(77);
        for round in 0..3000 {
            let order_a = 1 + rng.below(32);
            let order_b = if round % 3 == 0 { order_a } else { 1 + rng.below(32) };
            let from = order_a.max(order_b);
            let length = from + 1 + rng.below(70);
            let wide = round % 2 == 0;
            // Coefficients and samples of any size up to the full 32 bits: every sum wraps.
            let coefficient_bits = [15, 16, 32][rng.below(3)];
            let sample_bits = [16, 24, 32][rng.below(3)];
            let ca = varied(&mut rng, order_a, coefficient_bits);
            let cb = varied(&mut rng, order_b, coefficient_bits);
            let a = varied(&mut rng, length, sample_bits);
            let b = varied(&mut rng, length, sample_bits);
            // Every shift each width allows (the stream format stops at 15).
            let limit = if wide { 64 } else { 32 };
            let (sa, sb) = (rng.below(limit) as u32, rng.below(limit) as u32);
            check(&a, &ca, sa, &b, &cb, sb, wide, "extreme values");
        }
    }

    #[test]
    fn pairs_at_the_limits_of_32_bit_prediction() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        // Every coefficient at one end of the 15-bit range and every sample at one end of the
        // sample range: the largest sums a stream can ask for, in both arithmetic widths.
        for order in 1..=32usize {
            for (coefficient, sample) in [(16383, 32767), (-16384, -32768), (16383, -32768), (-16384, 32767)] {
                for bits in [16u32, 17, 24, 32] {
                    let sample = if bits == 16 { sample } else { (i64::from(sample) << (bits - 16)).min(i64::from(i32::MAX)) as i32 };
                    let ca = vec![coefficient; order];
                    let cb: Vec<i32> = (0..order).map(|j| if j % 2 == 0 { coefficient } else { -coefficient }).collect();
                    let a = vec![sample; order + 41];
                    let b: Vec<i32> = (0..order + 41).map(|i| if i % 3 == 0 { sample } else { !sample }).collect();
                    for shift in [0, 1, 14, 15] {
                        check(&a, &ca, shift, &b, &cb, 15 - shift, false, "limits");
                        check(&a, &ca, shift, &b, &cb, 15 - shift, true, "limits");
                    }
                }
            }
        }
    }

    #[test]
    fn a_fixed_predictor_can_ride_as_one_of_the_pair() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut rng = Lcg(5);
        let fixed: [&[i32]; 4] = [&[1], &[2, -1], &[3, -3, 1], &[4, -6, 4, -1]];
        for (index, coefficients) in fixed.iter().enumerate() {
            let order = index + 1;
            for bits in [8, 16, 24, 32] {
                for length in [order + 4, order + 6, 37, 300] {
                    let other_order = 1 + rng.below(12);
                    if length < other_order + 4 {
                        continue;
                    }
                    let other: Vec<i32> = (0..other_order).map(|_| rng.signed(15)).collect();
                    let a = varied(&mut rng, length, bits);
                    let b = varied(&mut rng, length, bits);
                    let mut want = a.clone();
                    restore::fixed_restore(&mut want, order);
                    for wide in [false, true] {
                        let (mut got, mut partner) = (a.clone(), b.clone());
                        let mut want_partner = b.clone();
                        reference(&mut want_partner, &other, 9, wide);
                        let pair = [
                            Channel { data: &mut got, coefficients, shift: 0 },
                            Channel { data: &mut partner, coefficients: &other, shift: 9 },
                        ];
                        // SAFETY: the processor has AVX2 (checked above).
                        unsafe {
                            lpc_restore_pair(pair, wide);
                        }
                        assert_eq!(got, want, "fixed order {order}, {bits} bits, length {length}, wide {wide}");
                        assert_eq!(partner, want_partner, "partner of fixed order {order}, wide {wide}");
                    }
                }
            }
        }
    }

    #[test]
    fn fours_match_the_plain_loops() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut rng = Lcg(404);
        for round in 0..4000 {
            // Orders spread over the whole range, with rounds where all four are the same or
            // all are small, as in real streams.
            let top = [4, 8, 12, 16, 18, 32][round % 6];
            let orders: [usize; 4] = match round % 5 {
                0 => [1 + rng.below(top); 4],
                _ => [1 + rng.below(top), 1 + rng.below(top), 1 + rng.below(top), 1 + rng.below(top)],
            };
            let from = orders.iter().copied().max().unwrap_or(1);
            let length = from + [1, 3, 4, 5, 7, 8, 9, 12, 13, 31, 64, 67][rng.below(12)];
            let wide = round % 2 == 0;
            let extreme = round % 3 == 0;
            let coefficient_bits = if extreme { [15, 16, 32][rng.below(3)] } else if wide { 15 } else { 12 };
            let sample_bits = if extreme { [16, 24, 32][rng.below(3)] } else if wide { 20 } else { 10 };
            let coefficients = orders.map(|order| varied(&mut rng, order, coefficient_bits));
            let data = [(); 4].map(|_| varied(&mut rng, length, sample_bits));
            let limit = if !extreme { 16 } else if wide { 64 } else { 32 };
            let shifts = [(); 4].map(|_| rng.below(limit) as u32);
            check_four(
                [&data[0], &data[1], &data[2], &data[3]],
                [&coefficients[0], &coefficients[1], &coefficients[2], &coefficients[3]],
                shifts,
                wide,
                if extreme { "extreme values" } else { "small values" },
            );
        }
    }

    #[test]
    fn fours_that_the_vector_loop_does_not_take() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut rng = Lcg(31);
        // Unequal lengths and too few samples: every channel must still come out right.
        for lengths in [[40, 40, 40, 41], [9, 9, 9, 9], [33, 20, 33, 33], [2, 2, 2, 2]] {
            for wide in [false, true] {
                let coefficients = [(); 4].map(|_| {
                    let order = 1 + rng.below(8);
                    varied(&mut rng, order, 15)
                });
                let coefficients = if lengths[0] == 2 { coefficients.map(|c| c[..1].to_vec()) } else { coefficients };
                let data = lengths.map(|length| varied(&mut rng, length, 24));
                check_four(
                    [&data[0], &data[1], &data[2], &data[3]],
                    [&coefficients[0], &coefficients[1], &coefficients[2], &coefficients[3]],
                    [3, 14, 0, 9],
                    wide,
                    "left to the scalar code",
                );
            }
        }
    }

    #[test]
    fn pairs_that_the_vector_loop_does_not_take() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut rng = Lcg(9);
        // Too short for a single step of four, unequal lengths, and orders the 64-bit loop
        // leaves to the scalar code: the results must still be right.
        for (order_a, order_b, len_a, len_b) in
            [(1, 1, 2, 2), (8, 3, 9, 9), (8, 3, 11, 11), (4, 4, 30, 31), (20, 2, 64, 64), (32, 32, 33, 33)]
        {
            for wide in [false, true] {
                let ca: Vec<i32> = (0..order_a).map(|_| rng.signed(15)).collect();
                let cb: Vec<i32> = (0..order_b).map(|_| rng.signed(15)).collect();
                let a = varied(&mut rng, len_a, 24);
                let b = varied(&mut rng, len_b, 24);
                check(&a, &ca, 13, &b, &cb, 14, wide, "left to the scalar code");
            }
        }
    }
}
