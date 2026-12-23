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

use super::super::fixed;
use super::super::lpc::{self, FormState, SignalForms, MAX_LPC_ORDER};
use super::super::md5;
use super::frame::Kernels;

/// Puts the NEON kernels into `kernels`.
pub fn install(kernels: &mut Kernels, max_lpc_order: u32) {
    kernels.lpc_compute_autocorrelation_pair = autocorrelation_pair(max_lpc_order + 1);
    kernels.fixed_compute_best_predictor = fixed_compute_best_predictor;
    kernels.fixed_compute_best_predictor_wide = fixed_compute_best_predictor_wide;
    kernels.lpc_compute_residual_from_qlp_coefficients = residual;
    kernels.lpc_compute_residual_from_qlp_coefficients_16bit = residual;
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
/// to the caller. It works as the one in `x86.rs` does.
fn write_rice(vals: &[i32], parameter: u32, out: &mut [u8], accum: &mut u64, bits: &mut u32) -> (usize, usize) {
    if parameter >= RICE_MAX_SYMBOL_BITS {
        return (0, 0);
    }
    debug_assert!(*bits < 8);
    // Each group needs room for its bytes and for the word that is stored whole.
    let groups = (vals.len() / 8).min(out.len().saturating_sub(8) / RICE_GROUP_MAX_BYTES);
    let (mut acc, mut waiting, mut pos) = (*accum, *bits, 0usize);
    let mut symbols = 0;
    // SAFETY: NEON is always there. The stores: a pair is at most 56 bits, as each symbol is
    // checked against RICE_MAX_SYMBOL_BITS, and at most 7 were waiting, so each of a group's
    // four pairs moves `pos` on by at most 7. `groups` was chosen so that eight bytes from
    // there on are always inside `out`.
    unsafe {
        let right = vdupq_n_s32(-(parameter as i32));
        let stop_bit = vdupq_n_u32(1 << parameter);
        let low_mask = vdupq_n_u32((1 << parameter) - 1);
        let low_and_stop_bits = vdupq_n_u32(parameter + 1);
        for group in vals.as_chunks::<8>().0.iter().take(groups) {
            // fold signed to unsigned; actual formula is: negative(v)? -2v-1 : 2v
            let fold = |v: int32x4_t| vreinterpretq_u32_s32(veorq_s32(vaddq_s32(v, v), vshrq_n_s32::<31>(v)));
            let folded = [fold(vld1q_s32(group.as_ptr())), fold(vld1q_s32(group.as_ptr().add(4)))];
            let length = folded.map(|f| vaddq_u32(vshlq_u32(f, right), low_and_stop_bits));
            if vmaxvq_u32(vmaxq_u32(length[0], length[1])) > RICE_MAX_SYMBOL_BITS {
                break;
            }
            let mut pairs = [0u64; 4];
            let mut lengths = [0u64; 4];
            for half in 0..2 {
                let code = vreinterpretq_u64_u32(vbslq_u32(low_mask, folded[half], stop_bit));
                // Two symbols to a 64-bit lane: the first (the low half) moved up by the length
                // of the second, the second below it.
                let second_length = vreinterpretq_s64_u64(vshrq_n_u64::<32>(vreinterpretq_u64_u32(length[half])));
                let first = vandq_u64(code, vdupq_n_u64(0xffff_ffff));
                let pair = vsraq_n_u64::<32>(vshlq_u64(first, second_length), code);
                vst1q_u64(pairs.as_mut_ptr().add(2 * half), pair);
                vst1q_u64(lengths.as_mut_ptr().add(2 * half), vpaddlq_u32(length[half]));
            }
            for (&pair, &length) in pairs.iter().zip(&lengths) {
                // at most 7 bits waiting and 56 new ones
                acc = (acc << length) | pair;
                waiting += length as u32;
                // the waiting bits at the top of a word, as the bytes of the stream
                let word = (acc << (64 - waiting)).to_be_bytes();
                debug_assert!(length <= 2 * u64::from(RICE_MAX_SYMBOL_BITS) && pos + 8 <= out.len());
                out.as_mut_ptr().add(pos).cast::<[u8; 8]>().write_unaligned(word);
                pos += (waiting / 8) as usize;
                waiting &= 7;
            }
            symbols += 8;
        }
    }
    *accum = acc;
    *bits = waiting;
    (symbols, pos)
}

#[cfg(test)]
mod tests {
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
