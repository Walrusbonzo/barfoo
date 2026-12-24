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

//! Kernels for ARM's 64-bit processors, all of which have NEON, so nothing is checked at run
//! time. They give exactly what the portable kernels give. The compiler vectorises most of
//! those for NEON well enough; here is what it does not find, or what needs another layout.

use std::arch::aarch64::*;
use std::arch::asm;

use super::super::fixed;
use super::super::lpc::{self, FormState, SignalForms, MAX_LPC_ORDER};
use super::super::md5;
use super::frame::{self, Arrangement, Kernels};

/// Puts the NEON kernels into `kernels`.
pub fn install(kernels: &mut Kernels, max_lpc_order: u32) {
    kernels.lpc_compute_autocorrelation_pair = autocorrelation_pair(max_lpc_order + 1);
    kernels.autocorrelation_arrangement = arrangement;
    kernels.lpc_compute_autocorrelation_four = autocorrelation_four(max_lpc_order + 1);
    kernels.fixed_compute_best_predictor = fixed_compute_best_predictor;
    kernels.fixed_compute_best_predictor_wide = fixed_compute_best_predictor_wide;
    kernels.lpc_compute_residual_from_qlp_coefficients = residual;
    kernels.lpc_compute_residual_from_qlp_coefficients_16bit = residual;
    kernels.lpc_compute_lp_coefficients_four = Some(lpc::compute_lp_coefficients_of_four);
    kernels.precompute_partition_info_sums = precompute_partition_info_sums;
    kernels.set_partitioned_rice = Some(set_partitioned_rice);
    kernels.write_rice = Some(write_rice);
}

/// Four samples.
#[inline(always)]
fn load(values: &[i32; 4]) -> int32x4_t {
    // SAFETY: the pointer is to four readable samples, and the load needs no alignment.
    unsafe { vld1q_s32(values.as_ptr()) }
}

// ---------------------------------------------------------------------------------------
// The fixed predictors
// ---------------------------------------------------------------------------------------

/// The sums of the absolute residuals of the five fixed predictors over `data[4..]`, as four
/// partial sums of 32 bits for each predictor (which wrap, as those of the portable
/// [`fixed::total_errors_32`] do). The samples left over after the last whole vector are not
/// included; the second value is how many were.
///
/// The residual of order k is the difference of two neighbouring residuals of order k - 1, so
/// each order takes one subtraction from the one below, whose last vector is kept.
#[inline(always)]
fn fixed_error_sums(data: &[i32]) -> ([uint32x4_t; 5], usize) {
    let (warm, rest) = data.split_first_chunk::<4>().unwrap();
    let vectors = rest.as_chunks::<4>().0;
    // SAFETY: NEON is always there.
    unsafe {
        let zero = vdupq_n_s32(0);
        let mut sums = [zero; 5];
        // The residuals of orders 0 to 3 at the four samples before: only the last of each
        // matters, and that one uses no sample before `data`.
        let mut before = [load(warm); 4];
        for k in 1..4 {
            before[k] = vsubq_s32(before[k - 1], vextq_s32::<3>(zero, before[k - 1]));
        }
        for vector in vectors {
            let mut residual = load(vector);
            sums[0] = vabaq_s32(sums[0], residual, zero);
            for k in 0..4 {
                let next = vsubq_s32(residual, vextq_s32::<3>(before[k], residual));
                before[k] = residual;
                residual = next;
                sums[k + 1] = vabaq_s32(sums[k + 1], residual, zero);
            }
        }
        (sums.map(|s| vreinterpretq_u32_s32(s)), vectors.len() * 4)
    }
}

/// [`fixed::compute_best_predictor`].
fn fixed_compute_best_predictor(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    let (sums, done) = fixed_error_sums(data);
    let rest = fixed::total_errors_32(&data[done..]);
    // SAFETY: NEON is always there.
    let errors = std::array::from_fn(|k| u64::from(unsafe { vaddvq_u32(sums[k]) }.wrapping_add(rest[k])));
    fixed::best_predictor_for_errors(errors, data_len, bits)
}

/// [`fixed::compute_best_predictor_wide`].
fn fixed_compute_best_predictor_wide(signal: &[i32], at: usize, data_len: u32, bits: &mut [f32; 5]) -> u32 {
    let data = &signal[at - 4..at + data_len as usize];
    // A residual is below 2^(bits + 4) in magnitude where that is below 2^31, and at most
    // 2^31 anyway (the residuals are 32-bit). So a 32-bit partial sum can take this many
    // vectors before it could overflow: 2^(27 - bits) of them, or one.
    let vectors = 1usize << 27u32.saturating_sub(fixed::magnitude_bits(data)).min(16);
    let mut errors = [0u64; 5];
    let mut done = 0;
    while data.len() - done >= 8 {
        let (sums, len) = fixed_error_sums(&data[done..(done + 4 * vectors + 4).min(data.len())]);
        for (error, sum) in errors.iter_mut().zip(sums) {
            // SAFETY: NEON is always there.
            *error += unsafe { vaddlvq_u32(sum) };
        }
        done += len;
    }
    let rest = fixed::total_errors_64(&data[done..]);
    for (error, rest) in errors.iter_mut().zip(rest) {
        *error = error.wrapping_add(rest);
    }
    fixed::best_predictor_for_errors(errors, data_len, bits)
}

// ---------------------------------------------------------------------------------------
// Residual of a linear predictor
// ---------------------------------------------------------------------------------------

/// Makes `forms.halves` from `signal`, if every sample fits in 16 bits.
fn make_halves(signal: &[i32], forms: &mut SignalForms) {
    forms.halves.resize(signal.len(), 0);
    let mut outside = 0u32;
    for (half, &v) in forms.halves.iter_mut().zip(signal) {
        *half = v as i16;
        outside |= (v ^ (v >> 31)) as u32;
    }
    forms.narrow = if outside < 1 << 15 { FormState::Made } else { FormState::Impossible };
}

/// [`lpc::compute_residual_from_qlp_coefficients`] for samples and coefficients of 16 bits.
/// Processors multiply twice as many of those at a time as numbers of 32 bits. `halves` is the
/// `ORDER` samples before the first of `data`, then `data`, whose length is a multiple of 8.
#[inline(always)]
fn residual_halves<const ORDER: usize>(halves: &[i16], data: &[i32], c: &[i32; MAX_LPC_ORDER], shift: u32, out: &mut [i32]) {
    assert!(halves.len() == ORDER + data.len() && out.len() == data.len() && data.len() % 8 == 0);
    // SAFETY: NEON is always there. With `at` below `data.len()`, a multiple of 8, the eight
    // samples from `at` on are inside `data` and `out`, and those from `at` to `at + ORDER - 1`
    // on inside `halves`.
    unsafe {
        let c: [int16x8_t; ORDER] = std::array::from_fn(|j| vdupq_n_s16(c[j] as i16));
        let right = vdupq_n_s32(-(shift as i32));
        for at in (0..data.len()).step_by(8) {
            let (mut low, mut high) = (vdupq_n_s32(0), vdupq_n_s32(0));
            for j in 0..ORDER {
                let samples = vld1q_s16(halves.as_ptr().add(at + ORDER - 1 - j));
                low = vmlal_s16(low, vget_low_s16(samples), vget_low_s16(c[j]));
                high = vmlal_high_s16(high, samples, c[j]);
            }
            let (from, to) = (data.as_ptr().add(at), out.as_mut_ptr().add(at));
            vst1q_s32(to, vsubq_s32(vld1q_s32(from), vshlq_s32(low, right)));
            vst1q_s32(to.add(4), vsubq_s32(vld1q_s32(from.add(4)), vshlq_s32(high, right)));
        }
    }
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
    let (n, order) = (data_len as usize, order as usize);
    let end = at + n;
    let whole = n / 8 * 8;
    let mut done = 0;
    if whole > 0 && (0..32).contains(&lp_quantization) && qlp_coeff[..order].iter().all(|&c| i32::from(c as i16) == c) {
        if forms.len != end {
            forms.reset();
            forms.len = end;
        }
        if forms.narrow == FormState::NotMade {
            make_halves(&signal[..end], forms);
        }
        if forms.narrow == FormState::Made {
            let halves = &forms.halves[at - order..at + whole];
            let (data, out, shift) = (&signal[at..at + whole], &mut residual[..whole], lp_quantization as u32);
            macro_rules! by_order {
                ($($n:literal)*) => {
                    match order {
                        $($n => {
                            residual_halves::<$n>(halves, data, qlp_coeff, shift, out);
                            done = whole;
                        })*
                        _ => {}
                    }
                };
            }
            by_order!(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32);
        }
    }
    if done < n {
        let (at, left) = (at + done, (n - done) as u32);
        lpc::compute_residual_from_qlp_coefficients_inline(
            signal, at, left, qlp_coeff, order as u32, lp_quantization, &mut residual[done..n],
        );
    }
}

// ---------------------------------------------------------------------------------------
// Autocorrelation
// ---------------------------------------------------------------------------------------

/// One step of an autocorrelation: adds to the sum of every lag the product of the newest
/// sample, `window[N - 1]`, with the sample that lag before it, two lags to a vector. The
/// products are exact, so that a fused multiply-add gives what the portable kernel does.
#[inline(always)]
fn autocorrelation_step<const V: usize, const N: usize>(acc: &mut [float64x2_t; V], window: &[f64; N]) {
    // SAFETY: NEON is always there, and `V` vectors of two are the `N` doubles of the window.
    unsafe {
        let newest = vdupq_n_f64(window[N - 1]);
        for v in 0..V {
            acc[v] = vfmaq_f64(acc[v], vld1q_f64(window.as_ptr().add(2 * v)), newest);
        }
    }
}

/// How many steps of a pair of autocorrelations go before each of the eight groups of an MD5
/// block's steps, when `available` steps are left and `blocks` blocks are waiting: as many as
/// spread the blocks over the steps there are, within limits, so that neither holds the other
/// up for long.
#[inline]
fn steps_per_group(available: usize, blocks: usize) -> usize {
    (available / (8 * blocks.max(1))).clamp(3, 8)
}

/// [`lpc::AutocorrelationPairFn`] with `V` vectors of two running sums for each signal. The
/// autocorrelations use the vector side of the processor and MD5 the integer side: while
/// `md5` has whole blocks waiting, the eight groups of a block's steps ([`md5::groups`]) go
/// between the steps of this, a few to each group, and the processor runs both at once.
fn autocorrelation_pair_vectors<const V: usize, const N: usize>(
    a: &lpc::Windowed,
    b: &lpc::Windowed,
    lag: u32,
    autoc_a: &mut [f64],
    autoc_b: &mut [f64],
    md5: Option<&mut md5::Deferred<'_>>,
) {
    const { assert!(N == 2 * V) };
    debug_assert!(lag as usize <= N);
    let (a, b) = (a.signal(), b.signal());
    // SAFETY: NEON is always there, and the loads are of two doubles of `N`.
    let vectors = |data: &[f64]| -> [float64x2_t; V] {
        let sums = lpc::autocorrelation_head::<N>(data);
        std::array::from_fn(|v| unsafe { vld1q_f64(sums[2 * v..2 * v + 2].as_ptr()) })
    };
    let (mut acc_a, mut acc_b) = (vectors(a), vectors(b));
    let windows = |data: &[f64]| (data.len() + 1).saturating_sub(N);
    let common = windows(a).min(windows(b));
    let mut done = 0;
    // (A macro, not a closure: the sums must stay in registers through every copy of the loop.)
    macro_rules! steps {
        ($from:expr, $to:expr) => {
            let both = a[$from..$to + N - 1].windows(N).zip(b[$from..$to + N - 1].windows(N));
            for (window_a, window_b) in both {
                autocorrelation_step::<V, N>(&mut acc_a, window_a.try_into().unwrap());
                autocorrelation_step::<V, N>(&mut acc_b, window_b.try_into().unwrap());
            }
        };
    }
    if let Some(md5) = md5 {
        let (blocks, mut state) = md5.waiting();
        let unit = steps_per_group(common, blocks.len());
        let mut taken = 0;
        while done + 8 * unit <= common {
            let Some(block) = blocks.get(taken) else { break };
            let mut words = state;
            macro_rules! then_group {
                ($($group:ident)*) => {
                    $(
                        steps!(done, done + unit);
                        done += unit;
                        md5::groups::$group(&mut words, block);
                    )*
                };
            }
            then_group!(group_0 group_1 group_2 group_3 group_4 group_5 group_6 group_7);
            for (state, word) in state.iter_mut().zip(words) {
                *state = state.wrapping_add(word);
            }
            taken += 1;
        }
        md5.taken(taken, state);
    }
    if common > done {
        steps!(done, common);
    }
    for (data, acc, autoc) in [(a, &mut acc_a, autoc_a), (b, &mut acc_b, autoc_b)] {
        for window in data[common.min(data.len())..].windows(N) {
            autocorrelation_step::<V, N>(acc, window.try_into().unwrap());
        }
        let mut sums = [0.0f64; N];
        for (lanes, acc) in sums.chunks_exact_mut(2).zip(acc) {
            // SAFETY: `lanes` is two writable doubles, and the store needs no alignment.
            unsafe { vst1q_f64(lanes.as_mut_ptr(), *acc) };
        }
        for (j, a) in autoc[..lag as usize].iter_mut().enumerate() {
            *a = sums[N - 1 - j];
        }
    }
}

/// The kernel for two signals and an encoder whose largest lag is `max_lag`, where there are
/// registers for both.
fn autocorrelation_pair(max_lag: u32) -> Option<lpc::AutocorrelationPairFn> {
    match max_lag {
        0..=8 => Some(autocorrelation_pair_vectors::<4, 8>),
        9..=10 => Some(autocorrelation_pair_vectors::<5, 10>),
        11..=12 => Some(autocorrelation_pair_vectors::<6, 12>),
        13..=14 => Some(autocorrelation_pair_vectors::<7, 14>),
        15..=16 => Some(autocorrelation_pair_vectors::<8, 16>),
        _ => None,
    }
}

/// The rows of zeros before a signal: as many as the largest lag of [`autocorrelation_four`] needs.
const ROWS_BEFORE: usize = 16;
/// The most rows windowed at a time. They stay in the first-level cache.
const ROWS: usize = 256;

/// Windows samples `from..from + rows.len()` of two signals into `rows`, side by side, under one
/// piece of the window, which starts at the first of them. As [`lpc::window_data`] does it: a
/// product in 32 bits, then widened.
fn window_piece(signals: [&[i32]; 2], from: usize, window: &[f32], rows: &mut [[f64; 2]]) {
    let n = rows.len();
    let window = &window[..n];
    let [a, b] = signals.map(|signal| &signal[from..from + n]);
    let fours = rows.as_chunks_mut::<4>().0.iter_mut().zip(window.as_chunks::<4>().0);
    for ((rows, window), (a, b)) in fours.zip(a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0)) {
        // SAFETY: NEON is always there, and all of these are arrays of the size loaded or stored.
        unsafe {
            let w = vld1q_f32(window.as_ptr());
            let a = vmulq_f32(vcvtq_f32_s32(load(a)), w);
            let b = vmulq_f32(vcvtq_f32_s32(load(b)), w);
            let (first, last) = (vzip1q_f32(a, b), vzip2q_f32(a, b));
            vst1q_f64(rows[0].as_mut_ptr(), vcvt_f64_f32(vget_low_f32(first)));
            vst1q_f64(rows[1].as_mut_ptr(), vcvt_high_f64_f32(first));
            vst1q_f64(rows[2].as_mut_ptr(), vcvt_f64_f32(vget_low_f32(last)));
            vst1q_f64(rows[3].as_mut_ptr(), vcvt_high_f64_f32(last));
        }
    }
    for at in n / 4 * 4..n {
        rows[at] = [f64::from(a[at] as f32 * window[at]), f64::from(b[at] as f32 * window[at])];
    }
}

/// Two of the signals of an [`lpc::AutocorrelationFourFn`], for lags below `L`.
///
/// With two signals side by side a vector holds the running sums of one lag for both, so there
/// are as many as lags. The samples of the last `L` steps stay in registers too, and each step
/// loads only its own: the registers take turns, so the loop is written out `L` times.
///
/// The additions to each sum are those of the portable kernel, in the same order; the zeros
/// before the signals add nothing.
#[inline(always)]
fn autocorrelation_two_lags<const L: usize>(signals: [&[i32]; 2], window: [&[f32]; 2]) -> [float64x2_t; L] {
    const { assert!(L <= ROWS_BEFORE && L <= 13) };
    let mut rows = [[0.0f64; 2]; ROWS_BEFORE + ROWS];
    // SAFETY: NEON is always there.
    let mut acc = [unsafe { vdupq_n_f64(0.0) }; L];
    let split = window[0].len();
    let total = split + window[1].len();
    let most = ROWS / L * L;
    let row = |row: &[f64; 2]| {
        // SAFETY: NEON is always there, and this is two doubles.
        unsafe { vld1q_f64(row.as_ptr()) }
    };

    // (A macro, not a closure: the sums must stay in registers.)
    macro_rules! turns {
        ($next:ident, $kept:ident: $($turn:literal)*) => {
            $(
                if $turn < L {
                    $kept[$turn] = row(&$next[$turn]);
                    for lag in 0..L {
                        // SAFETY: NEON is always there.
                        acc[lag] = unsafe { vfmaq_f64(acc[lag], $kept[$turn], $kept[($turn + L - lag) % L]) };
                    }
                }
            )*
        };
    }

    let mut from = 0;
    while from < total {
        if from > 0 {
            // every chunk but the last is `most` long
            rows.copy_within(most..most + ROWS_BEFORE, 0);
        }
        let n = most.min(total - from);
        let (head, tail) = rows[ROWS_BEFORE..ROWS_BEFORE + n].split_at_mut(split.saturating_sub(from).min(n));
        let after = from + head.len();
        if !head.is_empty() {
            window_piece(signals, from, &window[0][from..], head);
        }
        if !tail.is_empty() {
            window_piece(signals, after, &window[1][after - split..], tail);
        }

        // `kept[i]` is the row `L - i` before the next.
        let before: &[[f64; 2]; L] = rows[ROWS_BEFORE - L..ROWS_BEFORE].try_into().unwrap();
        let mut kept: [float64x2_t; L] = std::array::from_fn(|i| row(&before[i]));
        for next in rows[ROWS_BEFORE..ROWS_BEFORE + n].as_chunks::<L>().0 {
            turns!(next, kept: 0 1 2 3 4 5 6 7 8 9 10 11 12);
        }
        for last in ROWS_BEFORE + n / L * L..ROWS_BEFORE + n {
            let window: &[[f64; 2]; L] = rows[last + 1 - L..last + 1].try_into().unwrap();
            let newest = row(&window[L - 1]);
            for lag in 0..L {
                // SAFETY: NEON is always there.
                acc[lag] = unsafe { vfmaq_f64(acc[lag], newest, row(&window[L - 1 - lag])) };
            }
        }
        from += n;
    }
    acc
}

/// [`lpc::AutocorrelationFourFn`] for lags below `L`: two and two. It leaves the MD5 alone: see
/// [`arrangement`].
fn autocorrelation_four_lags<const L: usize>(
    four: &lpc::Four<'_>,
    autoc: &mut [[f64; MAX_LPC_ORDER + 1]; 4],
    _ahead: usize,
    _md5: Option<&mut md5::Deferred<'_>>,
) {
    let pairs = if four.two { 1 } else { 2 };
    for (pair, autoc) in autoc.as_chunks_mut::<2>().0.iter_mut().enumerate().take(pairs) {
        let acc = autocorrelation_two_lags::<L>([four.signals[2 * pair], four.signals[2 * pair + 1]], four.window);
        for (lag, sums) in acc.iter().enumerate() {
            // SAFETY: NEON is always there.
            unsafe {
                autoc[0][lag] = vgetq_lane_f64::<0>(*sums);
                autoc[1][lag] = vgetq_lane_f64::<1>(*sums);
            }
        }
    }
}

/// How the autocorrelations go best on the core this runs on. Only a larger core with few lags to
/// work out gains from the MD5 being woven in, which the pair kernel does.
fn arrangement(max_lag: u32) -> Arrangement {
    if max_lag <= 9 && !super::super::in_order() {
        Arrangement { four: false, two: false, md5: true }
    } else {
        Arrangement { four: true, two: true, md5: false }
    }
}

/// The kernel for four signals and lags below `max_lag`: 13 lags take 26 of the 32 registers.
fn autocorrelation_four(max_lag: u32) -> Option<lpc::AutocorrelationFourFn> {
    match max_lag {
        0..=5 => Some(autocorrelation_four_lags::<5>),
        6..=7 => Some(autocorrelation_four_lags::<7>),
        8..=9 => Some(autocorrelation_four_lags::<9>),
        10..=11 => Some(autocorrelation_four_lags::<11>),
        12..=13 => Some(autocorrelation_four_lags::<13>),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Rice coding
// ---------------------------------------------------------------------------------------

/// [`frame::precompute_partition_info_sums`]. Eight sums in 32 bits run through a partition, which
/// is less work than 64 bits for each residual; where they could overflow, the portable routine
/// does it.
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
    let order = predictor_order as usize;
    let wrap = bps + frame::MAX_EXTRA_RESIDUAL_BPS < 32 - (step.max(1) as u32).ilog2();
    let done = step >= 16 && step % 8 == 0 && order <= step && {
        let sums = &mut sums[..partitions];
        if wrap { partition_sums::<true>(residual, sums, step, order) } else { partition_sums::<false>(residual, sums, step, order) }
    };
    if !done {
        frame::precompute_partition_info_sums_inline(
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
    let (mut sums, mut partitions) = (sums, partitions);
    for _ in min_partition_order..max_partition_order {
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
#[inline(always)]
fn partition_sums<const WRAP: bool>(residual: &[i32], sums: &mut [u64], step: usize, order: usize) -> bool {
    assert!(residual.len() + order >= sums.len() * step);
    // SAFETY: NEON is always there.
    unsafe {
        let zero = vdupq_n_s32(0);
        let mut any = vdupq_n_u32(0);
        let mut at = 0;
        for (partition, sum) in sums.iter_mut().enumerate() {
            let end = (partition + 1) * step - order;
            // Only the first has any over eight.
            let mut first = 0u32;
            while (end - at) % 8 != 0 {
                let x = residual[at].unsigned_abs();
                any = vorrq_u32(any, vdupq_n_u32(x));
                first = first.wrapping_add(x);
                at += 1;
            }
            let (mut a, mut b) = (vsetq_lane_u32::<0>(first, vdupq_n_u32(0)), vdupq_n_u32(0));
            for eight in residual[at..end].as_chunks::<8>().0 {
                let (x, y) = (vld1q_s32(eight.as_ptr()), vld1q_s32(eight.as_ptr().add(4)));
                if WRAP {
                    a = vabaq_u32_s32(a, x, zero);
                    b = vabaq_u32_s32(b, y, zero);
                } else {
                    let (x, y) = (vreinterpretq_u32_s32(vabsq_s32(x)), vreinterpretq_u32_s32(vabsq_s32(y)));
                    any = vorrq_u32(any, vorrq_u32(x, y));
                    a = vaddq_u32(a, x);
                    b = vaddq_u32(b, y);
                }
            }
            *sum = if WRAP { u64::from(vaddvq_u32(vaddq_u32(a, b))) } else { vaddlvq_u32(a) + vaddlvq_u32(b) };
            at = end;
        }
        // The first partition has up to seven more in one lane.
        WRAP || u64::from(vmaxvq_u32(any)) * 2 * (step as u64 / 8 + 7) <= u64::from(u32::MAX)
    }
}

/// `vabaq_s32` for sums without a sign.
#[inline(always)]
fn vabaq_u32_s32(sum: uint32x4_t, a: int32x4_t, b: int32x4_t) -> uint32x4_t {
    // SAFETY: NEON is always there.
    unsafe { vreinterpretq_u32_s32(vabaq_s32(vreinterpretq_s32_u32(sum), a, b)) }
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
        if let Some(total) = rice_parameters(&sums[..partitions], samples, first, rice_parameter_limit, &mut parameters[..partitions]) {
            *bits = total;
            return true;
        }
    }
    frame::set_partitioned_rice(sums, residual_samples, predictor_order, rice_parameter_limit, partition_order, parameters, bits)
}

/// None if a sum has more than 31 bits: twice each has to fit in 32.
#[inline(always)]
fn rice_parameters(sums: &[u64], samples: u32, first: u32, limit: u32, parameters: &mut [u32]) -> Option<u32> {
    // SAFETY: NEON is always there, and the loads and stores are of arrays of their size.
    unsafe {
        let most = vdupq_n_u32(limit - 1);
        let mut divisor = vsetq_lane_u32::<0>(0x40000 / first, vdupq_n_u32(0x40000 / samples));
        let mut count = vsetq_lane_u32::<0>(first, vdupq_n_u32(samples));
        let (mut total, mut all) = (vdupq_n_u64(0), vdupq_n_u64(0));
        for (sums, parameters) in sums.as_chunks::<4>().0.iter().zip(parameters.as_chunks_mut::<4>().0) {
            let (low, high) = (vld1q_u64(sums.as_ptr()), vld1q_u64(sums.as_ptr().add(2)));
            all = vorrq_u64(all, vorrq_u64(low, high));
            let sum = vuzp1q_u32(vreinterpretq_u32_u64(low), vreinterpretq_u32_u64(high));
            // One less, but not less than 0.
            let less = vqsubq_u32(sum, vdupq_n_u32(1));
            let scaled = vshrn_n_u64::<18>(vmull_u32(vget_low_u32(less), vget_low_u32(divisor)));
            let scaled = vshrn_high_n_u64::<18>(scaled, vmull_high_u32(less, divisor));
            // How many bits that has.
            let parameter = vminq_u32(vsubq_u32(vdupq_n_u32(32), vclzq_u32(scaled)), most);
            vst1q_u32(parameters.as_mut_ptr(), parameter);
            let variable = vshlq_u32(vaddq_u32(sum, sum), vnegq_s32(vreinterpretq_s32_u32(parameter)));
            let fixed = vmlaq_u32(vsubq_u32(count, vshrq_n_u32::<1>(count)), parameter, count);
            total = vpadalq_u32(vpadalq_u32(total, variable), fixed);
            divisor = vdupq_n_u32(0x40000 / samples);
            count = vdupq_n_u32(samples);
        }
        if (vgetq_lane_u64::<0>(all) | vgetq_lane_u64::<1>(all)) >> 31 != 0 {
            return None;
        }
        let total = vaddvq_u64(total)
            + u64::from(frame::ENTROPY_CODING_METHOD_TYPE_LEN + frame::PARTITIONED_RICE_ORDER_LEN)
            + sums.len() as u64 * u64::from(frame::PARTITIONED_RICE_PARAMETER_LEN);
        Some(total.min(u64::from(u32::MAX)) as u32)
    }
}

/// The most bits appended to the stream in one go: with the up to 7 that were waiting they fit in
/// a 64-bit word.
const RICE_APPEND_MAX_BITS: u32 = 56;
/// The most bytes a group of eight symbols can advance the output: four pairs, each going out with
/// up to 7 bits that were waiting.
const RICE_GROUP_MAX_BYTES: usize = 4 * 7;
/// Up to this parameter four symbols nearly always fit in one append.
const RICE_FOURS_MAX_PARAMETER: u32 = 10;

/// A [`RiceKernel`](super::super::bitwriter::RiceKernel): writes the symbols eight at a time, as
/// long as no pair of them is longer than [`RICE_APPEND_MAX_BITS`], and leaves the rest to the
/// caller.
///
/// It works as the one in `x86.rs` does: a symbol is a number, a one followed by the value's low
/// bits, and a length. These are joined two and two, and those again if the result is short enough,
/// as each append waits for the one before it.
fn write_rice(vals: &[i32], parameter: u32, out: &mut [u8], accum: &mut u64, bits: &mut u32) -> (usize, usize) {
    // With parameter 0 the smallest number's length is 2^32, which 32 bits don't hold.
    if parameter + 1 >= RICE_APPEND_MAX_BITS / 2 || parameter == 0 && vals.contains(&i32::MIN) {
        return (0, 0);
    }
    assert!(*bits < 8);
    // Each group needs room for its bytes and for the word that is stored whole.
    let groups = (vals.len() / 8).min(out.len().saturating_sub(8) / RICE_GROUP_MAX_BYTES);
    let start = out.as_mut_ptr();
    let mut at = Rice { out: start, acc: *accum, waiting: u64::from(*bits) };
    let mut done = 0;
    while done < groups {
        let rest = &vals[8 * done..8 * groups];
        // SAFETY: `rest` is whole groups, and `groups` was chosen so that there is room for
        // RICE_GROUP_MAX_BYTES of each and the 8 bytes of the last store. The parameter is less
        // than 27.
        unsafe {
            if parameter <= RICE_FOURS_MAX_PARAMETER {
                done += rice_fours(rest, parameter, &mut at);
                // The one that stopped it may do as pairs.
                if done == groups || rice_pairs(&vals[8 * done..8 * done + 8], parameter, &mut at) == 0 {
                    break;
                }
                done += 1;
            } else {
                done += rice_pairs(rest, parameter, &mut at);
                break;
            }
        }
    }
    *accum = at.acc;
    *bits = at.waiting as u32;
    (8 * done, at.out as usize - start as usize)
}

/// Where the Rice writer is: `waiting` bits of `acc`, fewer than 8, go before what comes next.
struct Rice {
    out: *mut u8,
    acc: u64,
    waiting: u64,
}

/// The lines of a list of instructions.
macro_rules! straight {
    ([$($line:literal)*]) => { concat!($($line, "\n"),*) };
}
/// The lines of two lists by turns, and then what is left of the longer one.
macro_rules! woven {
    ([$a:literal $($more_a:literal)*] [$b:literal $($more_b:literal)*]) => {
        concat!($a, "\n", $b, "\n", woven!([$($more_a)*] [$($more_b)*]))
    };
    ([$($a:literal)*] []) => { straight!([$($a)*]) };
    ([] [$($b:literal)*]) => { straight!([$($b)*]) };
}

/// A function that writes the groups of eight in `vals` and says how many it wrote: it stops at one
/// with a longer append than there may be.
///
/// `prepare` makes the numbers and lengths of a group, `check` leaves (`b.hi 5f`) if one is too long
/// and moves them to general registers, and `append` writes them. A group is appended while the next
/// is prepared, with the instructions by turns: cores that run them in the order given can then
/// do two at a time, and don't wait for results. (A Cortex-A55 takes a fifth less time so than with
/// the one after the other, and an A76 gains as well.)
///
/// # Safety
///
/// `vals` must be whole groups, `at.out` have room for RICE_GROUP_MAX_BYTES of each and 8 bytes
/// more, and the parameter be below 31. NEON is always there.
macro_rules! rice_writer {
    ($name:ident, prepare: $prepare:tt, check: $check:tt, append: $append:tt, more: [$($more:ident)*]) => {
        unsafe fn $name(vals: &[i32], parameter: u32, at: &mut Rice) -> usize {
            let groups = vals.len() / 8;
            if groups == 0 {
                return 0;
            }
            let mut left = groups;
            // SAFETY: reads eight values for each group, and writes what the caller has made room
            // for: an append is at most RICE_APPEND_MAX_BITS, which is checked, and at most 7 bits
            // were waiting, so it moves `out` on by at most 7 bytes.
            unsafe {
                asm!(
                    straight!($prepare),
                    straight!($check),
                    ".p2align 4",
                    "2:",
                    "subs {left}, {left}, #1",
                    "b.eq 4f",
                    woven!($prepare $append),
                    straight!($check),
                    "b 2b",
                    "4:",
                    straight!($append),
                    "5:",
                    x0 = out(vreg) _,
                    x1 = out(vreg) _,
                    l0 = out(vreg) _,
                    l1 = out(vreg) _,
                    t0 = out(vreg) _,
                    t1 = out(vreg) _,
                    u0 = out(vreg) _,
                    u1 = out(vreg) _,
                    right = in(vreg) vdupq_n_s32(-(parameter as i32)),
                    not_low = in(vreg) vdupq_n_u32(!((1 << parameter) - 1)),
                    stop_bit = in(vreg) vdupq_n_u32(1 << parameter),
                    low_and_stop_bits = in(vreg) vdupq_n_u32(parameter + 1),
                    first = in(vreg) vdupq_n_u64(0xffff_ffff),
                    most = const RICE_APPEND_MAX_BITS,
                    vals = inout(reg) vals.as_ptr() => _,
                    out = inout(reg) at.out,
                    acc = inout(reg) at.acc,
                    w = inout(reg) at.waiting,
                    left = inout(reg) left,
                    la = out(reg) _,
                    lb = out(reg) _,
                    na = out(reg) _,
                    nb = out(reg) _,
                    c = out(reg) _,
                    d = out(reg) _,
                    $($more = out(reg) _,)*
                    options(nostack),
                );
            }
            groups - left
        }
    };
}

rice_writer! {
    rice_fours,
    prepare: [
        "ldp {x0:q}, {x1:q}, [{vals}], #32"
        // fold signed to unsigned; actual formula is: negative(v)? -2v-1 : 2v
        "sshr {t0:v}.4s, {x0:v}.4s, #31"
        "sshr {t1:v}.4s, {x1:v}.4s, #31"
        "add {x0:v}.4s, {x0:v}.4s, {x0:v}.4s"
        "add {x1:v}.4s, {x1:v}.4s, {x1:v}.4s"
        "eor {x0:v}.16b, {x0:v}.16b, {t0:v}.16b"
        "eor {x1:v}.16b, {x1:v}.16b, {t1:v}.16b"
        // {l0}, {l1}: the lengths, {x0}, {x1}: the numbers
        "ushl {l0:v}.4s, {x0:v}.4s, {right:v}.4s"
        "ushl {l1:v}.4s, {x1:v}.4s, {right:v}.4s"
        "bit {x0:v}.16b, {stop_bit:v}.16b, {not_low:v}.16b"
        "bit {x1:v}.16b, {stop_bit:v}.16b, {not_low:v}.16b"
        "add {l0:v}.4s, {l0:v}.4s, {low_and_stop_bits:v}.4s"
        "add {l1:v}.4s, {l1:v}.4s, {low_and_stop_bits:v}.4s"
        // Two symbols to a 64-bit lane: the first (the low half) moved up by the length of the
        // second, the second below it.
        "ushr {t0:v}.2d, {l0:v}.2d, #32"
        "ushr {t1:v}.2d, {l1:v}.2d, #32"
        "and {u0:v}.16b, {x0:v}.16b, {first:v}.16b"
        "and {u1:v}.16b, {x1:v}.16b, {first:v}.16b"
        "uaddlp {l0:v}.2d, {l0:v}.4s"
        "uaddlp {l1:v}.2d, {l1:v}.4s"
        "ushl {u0:v}.2d, {u0:v}.2d, {t0:v}.2d"
        "ushl {u1:v}.2d, {u1:v}.2d, {t1:v}.2d"
        "usra {u0:v}.2d, {x0:v}.2d, #32"
        "usra {u1:v}.2d, {x1:v}.2d, #32"
        // Likewise the two pairs of a register. If a length is right then so are those it was made of,
        // and the numbers.
        "addp {t0:v}.2d, {l0:v}.2d, {l1:v}.2d"
        "trn2 {x0:v}.2d, {l0:v}.2d, {l1:v}.2d"
        "trn1 {t1:v}.2d, {u0:v}.2d, {u1:v}.2d"
        "trn2 {x1:v}.2d, {u0:v}.2d, {u1:v}.2d"
        "ushl {t1:v}.2d, {t1:v}.2d, {x0:v}.2d"
        "fmov {la}, {t0:d}"
        "mov {lb}, {t0:v}.d[1]"
        "orr {t1:v}.16b, {t1:v}.16b, {x1:v}.16b"
    ],
    check: [
        "cmp {la}, #{most}"
        "b.hi 5f"
        "cmp {lb}, #{most}"
        "b.hi 5f"
        "fmov {na}, {t1:d}"
        "mov {nb}, {t1:v}.d[1]"
    ],
    // `acc` keeps old bits above the `w` that wait: the shift that puts those at the top of a word
    // takes the others out.
    append: [
        "lsl {acc}, {acc}, {la}"
        "add {w:w}, {w:w}, {la:w}"
        "orr {acc}, {acc}, {na}"
        "neg {c:w}, {w:w}"
        "lsl {c}, {acc}, {c}"
        "rev {c}, {c}"
        "str {c}, [{out}]"
        "add {out}, {out}, {w}, lsr #3"
        "and {w:w}, {w:w}, #7"
        "lsl {acc}, {acc}, {lb}"
        "add {w:w}, {w:w}, {lb:w}"
        "orr {acc}, {acc}, {nb}"
        "neg {d:w}, {w:w}"
        "lsl {d}, {acc}, {d}"
        "rev {d}, {d}"
        "str {d}, [{out}]"
        "add {out}, {out}, {w}, lsr #3"
        "and {w:w}, {w:w}, #7"
    ],
    more: []
}

rice_writer! {
    rice_pairs,
    prepare: [
        "ldp {x0:q}, {x1:q}, [{vals}], #32"
        // fold signed to unsigned; actual formula is: negative(v)? -2v-1 : 2v
        "cmlt {t0:v}.4s, {x0:v}.4s, #0"
        "cmlt {t1:v}.4s, {x1:v}.4s, #0"
        "add {x0:v}.4s, {x0:v}.4s, {x0:v}.4s"
        "add {x1:v}.4s, {x1:v}.4s, {x1:v}.4s"
        "eor {x0:v}.16b, {x0:v}.16b, {t0:v}.16b"
        "eor {x1:v}.16b, {x1:v}.16b, {t1:v}.16b"
        // {l0}, {l1}: the lengths, {x0}, {x1}: the numbers
        "ushl {l0:v}.4s, {x0:v}.4s, {right:v}.4s"
        "ushl {l1:v}.4s, {x1:v}.4s, {right:v}.4s"
        "bit {x0:v}.16b, {stop_bit:v}.16b, {not_low:v}.16b"
        "bit {x1:v}.16b, {stop_bit:v}.16b, {not_low:v}.16b"
        "add {l0:v}.4s, {l0:v}.4s, {low_and_stop_bits:v}.4s"
        "add {l1:v}.4s, {l1:v}.4s, {low_and_stop_bits:v}.4s"
        // Two symbols to a 64-bit lane: the first (the low half) moved up by the length of the
        // second, the second below it.
        "rev64 {t0:v}.4s, {l0:v}.4s"
        "rev64 {t1:v}.4s, {l1:v}.4s"
        "and {u0:v}.16b, {x0:v}.16b, {first:v}.16b"
        "and {u1:v}.16b, {x1:v}.16b, {first:v}.16b"
        "uaddlp {l0:v}.2d, {l0:v}.4s"
        "uaddlp {l1:v}.2d, {l1:v}.4s"
        "ushl {u0:v}.2d, {u0:v}.2d, {t0:v}.2d"
        "ushl {u1:v}.2d, {u1:v}.2d, {t1:v}.2d"
        "usra {u0:v}.2d, {x0:v}.2d, #32"
        "usra {u1:v}.2d, {x1:v}.2d, #32"
        // (two lengths may add up to more than 32 bits)
        "uqxtn {t0:v}.2s, {l0:v}.2d"
        "uqxtn2 {t0:v}.4s, {l1:v}.2d"
        "umaxv {t0:s}, {t0:v}.4s"
    ],
    check: [
        "fmov {la:w}, {t0:s}"
        "fmov {na}, {u0:d}"
        "cmp {la:w}, #{most}"
        "b.hi 5f"
        "fmov {la}, {l0:d}"
        "mov {lb}, {l0:v}.d[1]"
        "mov {nb}, {u0:v}.d[1]"
        "fmov {lc}, {l1:d}"
        "fmov {nc}, {u1:d}"
        "mov {ld}, {l1:v}.d[1]"
        "mov {nd}, {u1:v}.d[1]"
    ],
    append: [
        "lsl {acc}, {acc}, {la}"
        "add {w:w}, {w:w}, {la:w}"
        "orr {acc}, {acc}, {na}"
        "neg {c:w}, {w:w}"
        "lsl {c}, {acc}, {c}"
        "rev {c}, {c}"
        "str {c}, [{out}]"
        "add {out}, {out}, {w}, lsr #3"
        "and {w:w}, {w:w}, #7"
        "lsl {acc}, {acc}, {lb}"
        "add {w:w}, {w:w}, {lb:w}"
        "orr {acc}, {acc}, {nb}"
        "neg {d:w}, {w:w}"
        "lsl {d}, {acc}, {d}"
        "rev {d}, {d}"
        "str {d}, [{out}]"
        "add {out}, {out}, {w}, lsr #3"
        "and {w:w}, {w:w}, #7"
        "lsl {acc}, {acc}, {lc}"
        "add {w:w}, {w:w}, {lc:w}"
        "orr {acc}, {acc}, {nc}"
        "neg {c:w}, {w:w}"
        "lsl {c}, {acc}, {c}"
        "rev {c}, {c}"
        "str {c}, [{out}]"
        "add {out}, {out}, {w}, lsr #3"
        "and {w:w}, {w:w}, #7"
        "lsl {acc}, {acc}, {ld}"
        "add {w:w}, {w:w}, {ld:w}"
        "orr {acc}, {acc}, {nd}"
        "neg {d:w}, {w:w}"
        "lsl {d}, {acc}, {d}"
        "rev {d}, {d}"
        "str {d}, [{out}]"
        "add {out}, {out}, {w}, lsr #3"
        "and {w:w}, {w:w}, #7"
    ],
    more: [lc ld nc nd]
}

#[cfg(test)]
mod tests {
    use super::super::super::bitwriter::BitWriter;
    use super::*;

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
    }

    #[test]
    fn fixed_predictors_match_the_portable_ones() {
        let mut rng = Rng(0x9e37_79b9);
        for len in (0..40).chain([255, 256, 1000, 4096]) {
            for bits in [1, 8, 16, 22, 23, 24, 28, 32] {
                let signal: Vec<i32> = (0..len + 7).map(|_| rng.sample(bits)).collect();
                let (mut a, mut b) = ([0f32; 5], [0f32; 5]);
                let n = len as u32;
                assert_eq!(
                    fixed_compute_best_predictor(&signal, 7, n, &mut a),
                    fixed::compute_best_predictor(&signal, 7, n, &mut b),
                    "{len} samples of {bits} bits"
                );
                assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits));
                assert_eq!(
                    fixed_compute_best_predictor_wide(&signal, 7, n, &mut a),
                    fixed::compute_best_predictor_wide(&signal, 7, n, &mut b),
                    "{len} samples of {bits} bits, wide"
                );
                assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits));
            }
        }
    }

    #[test]
    fn residuals_match_the_portable_ones() {
        let mut rng = Rng(0x1234_5678_9abc);
        for order in 1..=MAX_LPC_ORDER {
            for len in [0, 1, 7, 8, 9, 16, 100, 4096 - order] {
                for (bits, precision) in [(8, 5), (16, 12), (16, 16), (17, 15), (24, 15), (16, 18)] {
                    let signal: Vec<i32> = (0..order + len).map(|_| rng.sample(bits)).collect();
                    let c: [i32; MAX_LPC_ORDER] = std::array::from_fn(|_| rng.sample(precision));
                    let shift = (rng.next() % 16) as i32;
                    let mut forms = SignalForms::default();
                    let (mut a, mut b) = (vec![0; len], vec![0; len]);
                    // Twice, the second time from the layout made for the first.
                    for _ in 0..2 {
                        residual(&signal, order, len as u32, &c, order as u32, shift, &mut a, &mut forms);
                        lpc::compute_residual_from_qlp_coefficients_inline(&signal, order, len as u32, &c, order as u32, shift, &mut b);
                        assert_eq!(a, b, "order {order}, {len} samples of {bits} bits");
                    }
                }
            }
        }
    }

    #[test]
    fn autocorrelations_match_and_so_does_the_hash() {
        let mut rng = Rng(0xfeed_beef);
        let audio: Vec<u8> = (0..9000).map(|_| rng.next() as u8).collect();
        for max_lag in 1..=16u32 {
            let pair = autocorrelation_pair(max_lag).unwrap();
            let single = lpc::autocorrelation_kernel(max_lag);
            for (len_a, len_b) in [(0, 0), (1, 3), (15, 16), (17, 300), (4096, 4096), (2048, 1024), (1000, 4097)] {
                let mut windowed = |len: usize| {
                    let mut w = lpc::Windowed::new(len);
                    w.fill(false, |out| {
                        for (i, o) in out[..len].iter_mut().enumerate() {
                            *o = f64::from(rng.sample(24) as f32 * (0.5f32 - 0.5 * (i as f32 * 0.013).cos()));
                        }
                        len
                    });
                    w
                };
                let (a, b) = (windowed(len_a), windowed(len_b));
                for bytes in [0, 64, 100, 9000] {
                    let mut want = md5::Md5::new();
                    want.update(&audio[..bytes]);
                    let mut hash = md5::Md5::new();
                    let (mut got, mut plain) = ([[0f64; 33]; 2], [[0f64; 33]; 2]);
                    let mut deferred = hash.defer(&audio[..bytes]);
                    let (x, y) = got.split_at_mut(1);
                    pair(&a, &b, max_lag, &mut x[0], &mut y[0], Some(&mut deferred));
                    drop(deferred);
                    single(a.signal(), max_lag, &mut plain[0]);
                    single(b.signal(), max_lag, &mut plain[1]);
                    assert_eq!(got.map(|g| g.map(f64::to_bits)), plain.map(|g| g.map(f64::to_bits)), "lag {max_lag}, {len_a} and {len_b}");
                    assert_eq!(hash.finalize(), want.finalize());
                }
            }
        }
    }

    #[test]
    fn partition_sums_and_parameters_match_the_portable_ones() {
        let mut rng = Rng(0x51ab);
        for blocksize in [16u32, 192, 1152, 4096] {
            for predictor_order in [0u32, 1, 4, 12] {
                let samples = blocksize - predictor_order;
                for bps in [1u32, 8, 16, 24, 32] {
                    // as loud as may be, and quieter towards the end
                    for quiet in [0, 1] {
                        let residual: Vec<i32> = (0..samples).map(|i| rng.sample(bps) >> (quiet * i * 20 / blocksize)).collect();
                        let max_order = frame::get_max_rice_partition_order_from_blocksize_limited_max_and_predictor_order(
                            blocksize.trailing_zeros().min(8),
                            blocksize,
                            predictor_order,
                        );
                        let (mut want, mut got) = (vec![0u64; 512], vec![1u64; 512]);
                        frame::precompute_partition_info_sums(&residual, &mut want, samples, predictor_order, 0, max_order, bps);
                        precompute_partition_info_sums(&residual, &mut got, samples, predictor_order, 0, max_order, bps);
                        let len = (2 << max_order) - 1;
                        assert_eq!(got[..len], want[..len], "block {blocksize} order {predictor_order} bits {bps}");
                        let mut from = 0;
                        for order in (0..=max_order).rev() {
                            for limit in [15, 31] {
                                let (mut a, mut b) = (([0u32; 256], 7), ([0u32; 256], 7));
                                let ok = frame::set_partitioned_rice(&want[from..], samples, predictor_order, limit, order, &mut a.0, &mut a.1);
                                assert_eq!(set_partitioned_rice(&want[from..], samples, predictor_order, limit, order, &mut b.0, &mut b.1), ok);
                                assert!(!ok || a == b, "block {blocksize} order {predictor_order} bits {bps} partition order {order}");
                            }
                            from += 1 << order;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn four_predictors_match_the_plain_ones() {
        let mut rng = Rng(41);
        for case in 0..40 {
            for max_order in [1usize, 2, 6, 8, 12, 32] {
                let autoc: [[f64; MAX_LPC_ORDER + 1]; 4] = std::array::from_fn(|_| {
                    let data: Vec<f64> = (0..500).map(|_| f64::from(rng.sample(16) as f32 * 0.3)).collect();
                    let mut autoc = [0.0; MAX_LPC_ORDER + 1];
                    match case {
                        0 => {}
                        _ => lpc::autocorrelation_kernel(33)(&data, 33, &mut autoc),
                    }
                    autoc
                });
                let mut rows = [[[0.0; 4]; MAX_LPC_ORDER]; MAX_LPC_ORDER];
                let mut errors = [[0.0; 4]; MAX_LPC_ORDER];
                let ok = lpc::compute_lp_coefficients_of_four(&autoc, max_order, &mut rows, &mut errors);
                assert_eq!(ok, case > 0);
                for i in (0..4).filter(|_| ok) {
                    let mut lp = [[0f32; MAX_LPC_ORDER]; MAX_LPC_ORDER];
                    let mut error = [0.0; MAX_LPC_ORDER];
                    let mut reached = max_order as u32;
                    lpc::compute_lp_coefficients(&autoc[i], &mut reached, &mut lp, &mut error);
                    for row in 0..max_order {
                        assert_eq!(errors[row][i].to_bits(), error[row].to_bits());
                        for j in 0..=row {
                            assert_eq!(((-rows[row][j][i]) as f32).to_bits(), lp[row][j].to_bits());
                        }
                    }
                }
            }
        }
    }

    /// Four at once give what the portable kernel gives for each windowed signal, and leave the
    /// hash right.
    #[test]
    fn four_autocorrelations_match_and_so_does_the_hash() {
        let mut rng = Rng(23);
        let audio: Vec<u8> = (0..40_000).map(|_| rng.next() as u8).collect();
        for max_lag in 1u32..=13 {
            let four = autocorrelation_four(max_lag).unwrap();
            let single = lpc::autocorrelation_kernel(max_lag);
            for (case, n) in [1usize, 2, 15, 16, 17, 192, 255, 256, 257, 700, 1365, 4096, 4608].into_iter().enumerate() {
                for parts in [1usize, 2, 3] {
                    let bits = [16, 24, 32][(case + parts) % 3];
                    let data: [Vec<i32>; 4] = std::array::from_fn(|_| (0..n).map(|_| rng.sample(bits)).collect());
                    let window: Vec<f32> = (0..n).map(|_| (rng.next() % 1000) as f32 / 999.0).collect();
                    let half = n / parts / 2;
                    let (len, pieces) = match parts {
                        1 => (n, [&window[..], &[][..]]),
                        _ => (2 * half, [&window[..half], &window[n - half..]]),
                    };
                    let job = lpc::Four { signals: std::array::from_fn(|i| &data[i][n - len..]), two: false, window: pieces };
                    let whole = pieces.concat();
                    let want = job.signals.map(|signal| {
                        let windowed: Vec<f64> = signal.iter().zip(&whole).map(|(&x, &w)| f64::from(x as f32 * w)).collect();
                        let mut autoc = [0.0; 36];
                        single(&windowed, max_lag.min(len as u32), &mut autoc);
                        autoc
                    });
                    for (before, bytes, ahead) in [(0usize, 0usize, 0usize), (5, 1000, n), (0, 16_384, n), (64, 24_576, 3 * n), (33, 39_000, 0)] {
                        let mut md5 = md5::Md5::new();
                        md5.update(&audio[..before]);
                        let mut deferred = md5.defer(&audio[before..before + bytes]);
                        let mut got = [[0.0; MAX_LPC_ORDER + 1]; 4];
                        four(&job, &mut got, ahead, if bytes == 0 { None } else { Some(&mut deferred) });
                        drop(deferred);
                        let mut plain = md5::Md5::new();
                        plain.update(&audio[..before + bytes]);
                        assert_eq!(md5.finalize(), plain.finalize(), "hash: lag {max_lag} length {n} parts {parts}");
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
    fn rice_kernel_at_its_limits() {
        // two symbols and four of just the most bits there may be, and of a few more or less
        for parameter in [0u32, 1, 5, 10, 11, 20, 25] {
            for total in 50..=62 {
                for (count, at) in [(2usize, 0usize), (2, 2), (2, 4), (2, 6), (4, 0), (4, 4)] {
                    let Some(high) = u32::checked_sub(total, count as u32 * (parameter + 1)) else { continue };
                    for group in 0..3 {
                        let mut vals = [0i32; 24];
                        vals[8 * group + at + count - 1] = ((high as i64) << parameter >> 1) as i32;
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
        }
        // lengths, and sums of two, that 32 bits don't hold
        for vals in [[i32::MIN; 8], [i32::MIN + 1; 8], [i32::MAX; 8]] {
            for parameter in [0, 1] {
                assert_eq!(write_rice(&vals, parameter, &mut [0u8; 64], &mut 0, &mut 0), (0, 0));
            }
        }
        // no room, no symbols
        assert_eq!(write_rice(&[1; 64], 3, &mut [0u8; 35], &mut 0, &mut 0), (0, 0));
        assert_eq!(write_rice(&[1; 64], 3, &mut [0u8; 36], &mut 0, &mut 0).0, 8);
    }

    #[test]
    fn rice_kernel_writes_the_same_bits() {
        let mut rng = Rng(0x0dd_ba11);
        for parameter in 0..=30 {
            for spread in [parameter.max(1), parameter + 2, (parameter + 5).min(31), 32] {
                let vals: Vec<i32> = (0..203).map(|_| rng.sample(spread.clamp(1, 32))).collect();
                for waiting in 0..8 {
                    let mut out = vec![0u8; 900];
                    let (mut acc, mut bits) = (rng.next() & ((1 << waiting) - 1), waiting);
                    let mut want: Vec<bool> = (0..waiting).rev().map(|i| acc >> i & 1 != 0).collect();
                    let (symbols, pos) = write_rice(&vals, parameter, &mut out, &mut acc, &mut bits);
                    for &v in &vals[..symbols] {
                        let folded = ((v << 1) ^ (v >> 31)) as u32;
                        want.extend((0..folded >> parameter).map(|_| false));
                        want.push(true);
                        want.extend((0..parameter).rev().map(|i| folded >> i & 1 != 0));
                    }
                    assert_eq!(want.len(), pos * 8 + bits as usize);
                    let whole = (0..pos * 8).map(|i| out[i / 8] >> (7 - i % 8) & 1 != 0);
                    let got: Vec<bool> = whole.chain((0..bits).rev().map(|i| acc >> i & 1 != 0)).collect();
                    assert_eq!(got, want, "parameter {parameter}");
                }
            }
        }
    }
}
