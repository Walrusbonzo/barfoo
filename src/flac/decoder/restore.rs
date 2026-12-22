// Ported from libFLAC (the restore functions of src/libFLAC/fixed.c and src/libFLAC/lpc.c, and
// the bit-width estimates FLAC__lpc_max_prediction_before_shift_bps and
// FLAC__lpc_max_residual_bps).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Turning a residual back into samples: the fixed predictors and linear prediction.
//!
//! The functions for samples of up to 32 bits work in place: on entry the slice holds the
//! warm-up samples followed by the residual, on return it holds the signal. The functions for
//! 33-bit samples (the side channel of 32-bit stereo) read a separate residual.
//!
//! All arithmetic wraps, as the C code's does on every platform libFLAC supports, so damaged
//! input cannot make these functions panic.

use std::cell::Cell;

/// Undoes a fixed predictor of the given order (0 to 4) in place, for samples of up to 32 bits.
///
/// libFLAC has a 32-bit and a 64-bit version of this (`FLAC__fixed_restore_signal` and
/// `..._wide`), chosen by sample width. The 64-bit one truncates its result to 32 bits, and
/// truncation commutes with addition and with multiplication by a constant, so the two agree
/// whenever both are defined and one wrapping version serves for both.
///
/// A fixed predictor of order n is n differences in a row, so it is undone by n running sums.
/// That gives the same values modulo 2^32 as the C code's `residual + 3*data[i-1] - ...` forms,
/// with a dependency chain of one addition per sample instead of a multiply and three adds.
pub fn fixed_restore(data: &mut [i32], order: usize) {
    if order == 0 || order > 4 || data.len() <= order {
        return;
    }
    let (warm, rest) = data.split_at_mut(order);
    match order {
        1 => {
            let mut s0 = warm[0];
            for x in rest {
                s0 = s0.wrapping_add(*x);
                *x = s0;
            }
        }
        2 => {
            let mut s0 = warm[1];
            let mut s1 = warm[1].wrapping_sub(warm[0]);
            for x in rest {
                s1 = s1.wrapping_add(*x);
                s0 = s0.wrapping_add(s1);
                *x = s0;
            }
        }
        3 => {
            let mut s0 = warm[2];
            let mut s1 = warm[2].wrapping_sub(warm[1]);
            let mut s2 = s1.wrapping_sub(warm[1].wrapping_sub(warm[0]));
            for x in rest {
                s2 = s2.wrapping_add(*x);
                s1 = s1.wrapping_add(s2);
                s0 = s0.wrapping_add(s1);
                *x = s0;
            }
        }
        _ => {
            let d10 = warm[1].wrapping_sub(warm[0]);
            let d21 = warm[2].wrapping_sub(warm[1]);
            let d32 = warm[3].wrapping_sub(warm[2]);
            let e2 = d21.wrapping_sub(d10);
            let e3 = d32.wrapping_sub(d21);
            let mut s0 = warm[3];
            let mut s1 = d32;
            let mut s2 = e3;
            let mut s3 = e3.wrapping_sub(e2);
            for x in rest {
                s3 = s3.wrapping_add(*x);
                s2 = s2.wrapping_add(s3);
                s1 = s1.wrapping_add(s2);
                s0 = s0.wrapping_add(s1);
                *x = s0;
            }
        }
    }
}

/// Undoes a fixed predictor for 33-bit samples (`FLAC__fixed_restore_signal_wide_33bit`).
/// `data` starts with `order` warm-up samples; `residual` holds the values for the rest.
pub fn fixed_restore_33bit(residual: &[i32], data: &mut [i64], order: usize) {
    if order > 4 || data.len() < order {
        return;
    }
    let (warm, rest) = data.split_at_mut(order);
    let mut h = [0i64; 4];
    for (slot, &w) in h.iter_mut().zip(warm.iter().rev()) {
        *slot = w;
    }
    for (x, &r) in rest.iter_mut().zip(residual) {
        let r = i64::from(r);
        let v = match order {
            0 => r,
            1 => r.wrapping_add(h[0]),
            2 => r.wrapping_add(h[0].wrapping_mul(2)).wrapping_sub(h[1]),
            3 => r
                .wrapping_add(h[0].wrapping_mul(3))
                .wrapping_sub(h[1].wrapping_mul(3))
                .wrapping_add(h[2]),
            _ => r
                .wrapping_add(h[0].wrapping_mul(4))
                .wrapping_sub(h[1].wrapping_mul(6))
                .wrapping_add(h[2].wrapping_mul(4))
                .wrapping_sub(h[3]),
        };
        *x = v;
        h = [v, h[0], h[1], h[2]];
    }
}

/// `FLAC__bitmath_silog2`: the number of bits a signed value needs, with libFLAC's quirks.
fn silog2(v: i64) -> u32 {
    if v == 0 {
        return 0;
    }
    if v == -1 {
        return 2;
    }
    let v = if v < 0 { -(v + 1) } else { v };
    (63 - (v as u64).leading_zeros()) + 2
}

/// `FLAC__lpc_max_prediction_value_before_shift`.
fn max_prediction_value_before_shift(subframe_bps: u32, coefficients: &[i32]) -> u64 {
    let max_abs_sample = 1u64 << (subframe_bps.max(1) - 1).min(63);
    let mut abs_sum = 0u32;
    for &c in coefficients {
        abs_sum = abs_sum.wrapping_add(c.unsigned_abs());
    }
    max_abs_sample.wrapping_mul(u64::from(abs_sum))
}

/// Whether libFLAC decodes this predictor with 32-bit arithmetic (`FLAC__lpc_restore_signal`)
/// rather than 64-bit (`FLAC__lpc_restore_signal_wide`): both the prediction before the shift
/// and the residual must fit in 32 bits for samples of `subframe_bps` bits (1 to 32).
pub fn lpc_fits_32bit(subframe_bps: u32, coefficients: &[i32], shift: u32) -> bool {
    let before_shift = max_prediction_value_before_shift(subframe_bps, coefficients);
    let prediction_bps = silog2(before_shift as i64);
    // FLAC__lpc_max_residual_bps: the prediction after the shift, rounded away from zero.
    let max_abs_sample = 1u64 << (subframe_bps.max(1) - 1).min(63);
    let after_shift = ((before_shift as i64).wrapping_neg() >> (shift & 63)).wrapping_neg() as u64;
    let residual_bps = silog2(max_abs_sample.wrapping_add(after_shift) as i64);
    residual_bps <= 32 && prediction_bps <= 32
}

// Linear prediction: the shapes of the loops.
//
// Each sample is `residual + (sum of coefficient * earlier sample) >> shift`, and the sample
// just computed is an input to the next, so the loop cannot run faster than one multiply, two
// adds and a shift per sample. The loops below are written to reach that bound for small
// orders and to stay close to it for large ones:
//
// - The products that do not involve the newest sample are summed one sample ahead and carried
//   in a variable (`older`). The compiler cannot then fold the newest product into the middle
//   of the sum, which it otherwise does, lengthening the chain from sample to sample.
// - The newest few samples are carried in variables rather than read back from the slice: a
//   load that follows the store of the same sample takes several cycles, and a wide load over
//   several recent stores waits for them to leave the store buffer.
// - Samples further back are read from the slice. With enough of them the compiler vectorises
//   that part of the sum; the loops are shaped so that it does this where measurement showed
//   it to pay (on x86-64 with AVX2, and for the baseline instruction set, on a Zen 4).
//
// All of them compute exactly the same wrapping sums as the plain loop in the tests.

/// `a = b; b = c; ...; last = new`: moves a list of variables one step along.
macro_rules! shift_in {
    ($new:expr; $last:ident) => { $last = $new; };
    ($new:expr; $a:ident, $b:ident $(, $rest:ident)*) => { $a = $b; shift_in!($new; $b $(, $rest)*); };
}

/// A predictor of fixed order with every earlier sample in a variable. The list names, oldest
/// first, a variable, a coefficient and the coefficient's index for each term but the newest.
macro_rules! lpc_in_registers {
    ($name:ident, $ty:ty, $n:literal; $($h:ident $c:ident $j:literal),+) => {
        #[inline(always)]
        fn $name(data: &mut [i32], coefficients: &[i32], shift: u32) {
            let Ok(coefficients) = <&[i32; $n]>::try_from(coefficients) else { return };
            let Some((warm, rest)) = data.split_first_chunk_mut::<$n>() else { return };
            let c0 = coefficients[0] as $ty;
            $( let $c = coefficients[$j] as $ty; let mut $h = warm[$n - 1 - $j] as $ty; )+
            let mut newest = warm[$n - 1] as $ty;
            let mut older: $ty = 0;
            $( older = older.wrapping_add($c.wrapping_mul($h)); )+
            for x in rest.iter_mut() {
                let sum = older.wrapping_add(c0.wrapping_mul(newest));
                let value = ((*x as $ty).wrapping_add(sum >> shift)) as i32;
                *x = value;
                shift_in!(newest; $($h),+);
                newest = value as $ty;
                older = 0;
                $( older = older.wrapping_add($c.wrapping_mul($h)); )+
            }
        }
    };
}

/// A predictor of order `N` with the newest samples in variables (the list, as above, for
/// terms 1 to K - 1) and the rest read from the slice.
macro_rules! lpc_hybrid {
    ($name:ident, $ty:ty, $k:literal; $($h:ident $c:ident $j:literal),+) => {
        #[inline(always)]
        fn $name<const N: usize>(data: &mut [i32], coefficients: &[i32], shift: u32) {
            let Ok(coefficients) = <&[i32; N]>::try_from(coefficients) else { return };
            if N <= $k || data.len() <= N {
                return;
            }
            let cells = Cell::from_mut(data).as_slice_of_cells();
            let c0 = coefficients[0] as $ty;
            $( let $c = coefficients[$j] as $ty; let mut $h = cells[N - 1 - $j].get() as $ty; )+
            let mut newest = cells[N - 1].get() as $ty;
            let mut older: $ty = 0;
            for j in $k..N {
                older = older.wrapping_add((coefficients[j] as $ty).wrapping_mul(cells[N - 1 - j].get() as $ty));
            }
            $( older = older.wrapping_add($c.wrapping_mul($h)); )+
            for w in cells.windows(N + 1) {
                let sum = older.wrapping_add(c0.wrapping_mul(newest));
                let value = ((w[N].get() as $ty).wrapping_add(sum >> shift)) as i32;
                w[N].set(value);
                shift_in!(newest; $($h),+);
                newest = value as $ty;
                // The terms from the slice for the next sample: term j is w[N - j].
                let mut from_slice: $ty = 0;
                for j in $k..N {
                    from_slice = from_slice.wrapping_add((coefficients[j] as $ty).wrapping_mul(w[N - j].get() as $ty));
                }
                older = from_slice;
                $( older = older.wrapping_add($c.wrapping_mul($h)); )+
            }
        }
    };
}

/// A predictor of order 5 to 12 as four terms in variables and a block of eight from the
/// slice, the coefficients beyond the order being zero. The fixed block of eight is what the
/// compiler vectorises most readily.
macro_rules! lpc_block_of_eight {
    ($name:ident, $ty:ty) => {
        #[inline(always)]
        fn $name(data: &mut [i32], coefficients: &[i32], shift: u32) {
            const SPAN: usize = 12;
            let order = coefficients.len();
            if !(4..=SPAN).contains(&order) || data.len() <= order {
                return;
            }
            // The first samples, until twelve earlier ones exist.
            let head = SPAN.min(data.len());
            for i in order..head {
                let mut sum: $ty = 0;
                for (j, &c) in coefficients.iter().enumerate() {
                    sum = sum.wrapping_add((c as $ty).wrapping_mul(data[i - 1 - j] as $ty));
                }
                data[i] = ((data[i] as $ty).wrapping_add(sum >> shift)) as i32;
            }
            if data.len() <= SPAN {
                return;
            }
            // Coefficients 4 to 11 in the order of the samples in the slice, oldest first.
            let mut block = [0i32; 8];
            for j in 4..order {
                block[SPAN - 1 - j] = coefficients[j];
            }
            let block = block;
            #[inline(always)]
            fn dot(block: &[i32; 8], samples: &[Cell<i32>]) -> $ty {
                let Ok(samples) = <&[Cell<i32>; 8]>::try_from(samples) else { return 0 };
                let mut products = [0 as $ty; 8];
                for j in 0..8 {
                    products[j] = (block[j] as $ty).wrapping_mul(samples[j].get() as $ty);
                }
                let mut sum: $ty = 0;
                for p in products {
                    sum = sum.wrapping_add(p);
                }
                sum
            }
            let cells = Cell::from_mut(data).as_slice_of_cells();
            let (c0, c1, c2, c3) =
                (coefficients[0] as $ty, coefficients[1] as $ty, coefficients[2] as $ty, coefficients[3] as $ty);
            let mut newest = cells[SPAN - 1].get() as $ty;
            let mut h1 = cells[SPAN - 2].get() as $ty;
            let mut h2 = cells[SPAN - 3].get() as $ty;
            let mut h3 = cells[SPAN - 4].get() as $ty;
            let mut older = dot(&block, &cells[..8])
                .wrapping_add(c3.wrapping_mul(h3))
                .wrapping_add(c2.wrapping_mul(h2))
                .wrapping_add(c1.wrapping_mul(h1));
            for w in cells.windows(SPAN + 1) {
                let sum = older.wrapping_add(c0.wrapping_mul(newest));
                let value = ((w[SPAN].get() as $ty).wrapping_add(sum >> shift)) as i32;
                w[SPAN].set(value);
                shift_in!(newest; h3, h2, h1);
                newest = value as $ty;
                older = dot(&block, &w[1..9])
                    .wrapping_add(c3.wrapping_mul(h3))
                    .wrapping_add(c2.wrapping_mul(h2))
                    .wrapping_add(c1.wrapping_mul(h1));
            }
        }
    };
}

/// Order 1 has no older terms.
macro_rules! lpc_order_1 {
    ($name:ident, $ty:ty) => {
        #[inline(always)]
        fn $name(data: &mut [i32], coefficients: &[i32], shift: u32) {
            let (Some(&c0), Some((&mut first, rest))) = (coefficients.first(), data.split_first_mut()) else { return };
            let c0 = c0 as $ty;
            let mut newest = first as $ty;
            for x in rest.iter_mut() {
                let value = ((*x as $ty).wrapping_add(c0.wrapping_mul(newest) >> shift)) as i32;
                *x = value;
                newest = value as $ty;
            }
        }
    };
}

macro_rules! lpc_family {
    ($ty:ty; $o1:ident $o2:ident $o3:ident $o4:ident $o5:ident $o6:ident $o7:ident $o8:ident;
     $hybrid4:ident $block:ident) => {
        lpc_order_1!($o1, $ty);
        lpc_in_registers!($o2, $ty, 2; h1 c1 1);
        lpc_in_registers!($o3, $ty, 3; h2 c2 2, h1 c1 1);
        lpc_in_registers!($o4, $ty, 4; h3 c3 3, h2 c2 2, h1 c1 1);
        lpc_in_registers!($o5, $ty, 5; h4 c4 4, h3 c3 3, h2 c2 2, h1 c1 1);
        lpc_in_registers!($o6, $ty, 6; h5 c5 5, h4 c4 4, h3 c3 3, h2 c2 2, h1 c1 1);
        lpc_in_registers!($o7, $ty, 7; h6 c6 6, h5 c5 5, h4 c4 4, h3 c3 3, h2 c2 2, h1 c1 1);
        lpc_in_registers!($o8, $ty, 8; h7 c7 7, h6 c6 6, h5 c5 5, h4 c4 4, h3 c3 3, h2 c2 2, h1 c1 1);
        lpc_hybrid!($hybrid4, $ty, 4; h3 c3 3, h2 c2 2, h1 c1 1);
        lpc_block_of_eight!($block, $ty);
    };
}

lpc_family!(i32; narrow_1 narrow_2 narrow_3 narrow_4 narrow_5 narrow_6 narrow_7 narrow_8;
    narrow_hybrid4 narrow_block);
lpc_family!(i64; wide_1 wide_2 wide_3 wide_4 wide_5 wide_6 wide_7 wide_8;
    wide_hybrid4 wide_block);
lpc_hybrid!(wide_hybrid5, i64, 5; h4 c4 4, h3 c3 3, h2 c2 2, h1 c1 1);

/// Calls `$hybrid::<N>` for the order at hand, 13 to 32.
macro_rules! high_orders {
    ($hybrid:ident, $data:expr, $coefficients:expr, $shift:expr; $($n:literal)*) => {
        match $coefficients.len() {
            $($n => $hybrid::<$n>($data, $coefficients, $shift),)*
            _ => {}
        }
    };
}

/// Undoes linear prediction in place with 32-bit arithmetic (`FLAC__lpc_restore_signal`).
/// `data` starts with one warm-up sample per coefficient; `coefficients[0]` applies to the
/// newest sample; `shift` is 0 to 31.
///
/// `vector` says that this copy of the code is compiled for a processor with wide vector
/// multiplies (AVX2); it only picks between loop shapes that give the same result.
#[inline(always)]
pub fn lpc_restore(data: &mut [i32], coefficients: &[i32], shift: u32, vector: bool) {
    let shift = shift & 31;
    match coefficients.len() {
        1 => narrow_1(data, coefficients, shift),
        2 => narrow_2(data, coefficients, shift),
        3 => narrow_3(data, coefficients, shift),
        4 => narrow_4(data, coefficients, shift),
        5 => narrow_5(data, coefficients, shift),
        6 => narrow_6(data, coefficients, shift),
        7 => narrow_7(data, coefficients, shift),
        8 if vector => narrow_hybrid4::<8>(data, coefficients, shift),
        8 => narrow_8(data, coefficients, shift),
        9 if vector => narrow_hybrid4::<9>(data, coefficients, shift),
        10 if vector => narrow_hybrid4::<10>(data, coefficients, shift),
        11 if vector => narrow_hybrid4::<11>(data, coefficients, shift),
        12 if vector => narrow_hybrid4::<12>(data, coefficients, shift),
        9..=12 => narrow_block(data, coefficients, shift),
        _ => high_orders!(narrow_hybrid4, data, coefficients, shift;
            13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32),
    }
}

/// Undoes linear prediction in place with 64-bit arithmetic (`FLAC__lpc_restore_signal_wide`).
/// The arguments are as for [`lpc_restore`], with `shift` 0 to 63.
#[inline(always)]
pub fn lpc_restore_wide(data: &mut [i32], coefficients: &[i32], shift: u32, vector: bool) {
    let shift = shift & 63;
    match coefficients.len() {
        1 => wide_1(data, coefficients, shift),
        2 => wide_2(data, coefficients, shift),
        3 => wide_3(data, coefficients, shift),
        4 => wide_4(data, coefficients, shift),
        5 => wide_5(data, coefficients, shift),
        6 => wide_6(data, coefficients, shift),
        7 => wide_7(data, coefficients, shift),
        8 => wide_8(data, coefficients, shift),
        9..=12 if vector => wide_block(data, coefficients, shift),
        9 => wide_hybrid5::<9>(data, coefficients, shift),
        10 => wide_hybrid5::<10>(data, coefficients, shift),
        11 => wide_hybrid5::<11>(data, coefficients, shift),
        12 => wide_hybrid5::<12>(data, coefficients, shift),
        _ => high_orders!(wide_hybrid4, data, coefficients, shift;
            13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32),
    }
}

/// Undoes linear prediction for 33-bit samples (`FLAC__lpc_restore_signal_wide_33bit`).
/// `data` starts with one warm-up sample per coefficient; `residual` holds the values for the
/// rest.
pub fn lpc_restore_33bit(residual: &[i32], data: &mut [i64], coefficients: &[i32], shift: u32) {
    let order = coefficients.len();
    let shift = shift & 63;
    if order == 0 || data.len() < order {
        return;
    }
    let cells = Cell::from_mut(data).as_slice_of_cells();
    for (w, &r) in cells.windows(order + 1).zip(residual) {
        let (history, target) = w.split_at(order);
        let mut sum = 0i64;
        for (c, h) in coefficients.iter().zip(history.iter().rev()) {
            sum = sum.wrapping_add(i64::from(*c).wrapping_mul(h.get()));
        }
        target[0].set(i64::from(r).wrapping_add(sum >> shift));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }

        fn signed(&mut self, bits: u32) -> i32 {
            ((self.next() << 1) as i32) >> (32 - bits)
        }
    }

    /// The C code's fixed predictors, written the way fixed.c writes them.
    fn fixed_reference(data: &mut [i32], order: usize) {
        for i in order..data.len() {
            let r = data[i];
            let d = |k: usize| data[i - k];
            data[i] = match order {
                0 => r,
                1 => r.wrapping_add(d(1)),
                2 => r.wrapping_add(d(1).wrapping_mul(2)).wrapping_sub(d(2)),
                3 => r.wrapping_add(d(1).wrapping_mul(3)).wrapping_sub(d(2).wrapping_mul(3)).wrapping_add(d(3)),
                _ => r
                    .wrapping_add(d(1).wrapping_mul(4))
                    .wrapping_sub(d(2).wrapping_mul(6))
                    .wrapping_add(d(3).wrapping_mul(4))
                    .wrapping_sub(d(4)),
            };
        }
    }

    #[test]
    fn fixed_running_sums_equal_the_c_formulas() {
        let mut rng = Lcg(3);
        for order in 0..=4 {
            for bits in [8, 16, 24, 32] {
                for len in [order, order + 1, order + 2, 17, 300] {
                    let input: Vec<i32> = (0..len).map(|_| rng.signed(bits)).collect();
                    let mut want = input.clone();
                    fixed_reference(&mut want, order);
                    let mut got = input.clone();
                    fixed_restore(&mut got, order);
                    assert_eq!(got, want, "order {order}, {bits} bits, length {len}");

                    // The 33-bit version on the same numbers agrees modulo 2^32.
                    let mut wide: Vec<i64> = input.iter().map(|&v| i64::from(v)).collect();
                    fixed_restore_33bit(&input[order.min(len)..], &mut wide, order);
                    let narrowed: Vec<i32> = wide.iter().map(|&v| v as i32).collect();
                    assert_eq!(narrowed, want, "33-bit, order {order}");
                }
            }
        }
    }

    fn lpc_reference(data: &mut [i32], c: &[i32], shift: u32, wide: bool) {
        for i in c.len()..data.len() {
            let r = data[i];
            if wide {
                let mut sum = 0i64;
                for (j, &cj) in c.iter().enumerate() {
                    sum = sum.wrapping_add(i64::from(cj).wrapping_mul(i64::from(data[i - 1 - j])));
                }
                data[i] = i64::from(r).wrapping_add(sum >> shift) as i32;
            } else {
                let mut sum = 0i32;
                for (j, &cj) in c.iter().enumerate() {
                    sum = sum.wrapping_add(cj.wrapping_mul(data[i - 1 - j]));
                }
                data[i] = r.wrapping_add(sum >> shift);
            }
        }
    }

    #[test]
    fn lpc_matches_the_plain_loop_at_every_order() {
        let mut rng = Lcg(11);
        for order in 1..=32usize {
            for shift in [0u32, 5, 14, 15] {
                let c: Vec<i32> = (0..order).map(|_| rng.signed(12)).collect();
                for len in [order, order + 1, order + 5, 12, 13, 14, 40, 400] {
                    if len < order {
                        continue;
                    }
                    let input: Vec<i32> = (0..len).map(|_| rng.signed(14)).collect();
                    for wide in [false, true] {
                        let mut want = input.clone();
                        lpc_reference(&mut want, &c, shift, wide);
                        for vector in [false, true] {
                            let mut got = input.clone();
                            if wide {
                                lpc_restore_wide(&mut got, &c, shift, vector);
                            } else {
                                lpc_restore(&mut got, &c, shift, vector);
                            }
                            assert_eq!(got, want, "order {order}, shift {shift}, length {len}, wide {wide}, {vector}");
                        }
                    }
                    let mut want = input.clone();
                    lpc_reference(&mut want, &c, shift, true);
                    let mut wide: Vec<i64> = input.iter().map(|&v| i64::from(v)).collect();
                    lpc_restore_33bit(&input[order..], &mut wide, &c, shift);
                    // With small coefficients and samples the 64-bit sums cannot wrap, and the
                    // signal may legitimately grow past 32 bits, so compare while it fits.
                    for (i, (&w, &v)) in wide.iter().zip(&want).enumerate() {
                        if w != i64::from(w as i32) {
                            break;
                        }
                        assert_eq!(w as i32, v, "33-bit, order {order}, index {i}");
                    }
                }
            }
        }
    }

    #[test]
    fn width_estimates() {
        assert_eq!(silog2(0), 0);
        assert_eq!(silog2(-1), 2);
        assert_eq!(silog2(1), 2);
        assert_eq!(silog2(-8), 4);
        assert_eq!(silog2(8), 5);
        assert_eq!(silog2(-9), 5);
        // 16-bit samples, coefficients summing to 2^15 in magnitude: the prediction is 2^30 at
        // most, which needs 32 bits by silog2's count, so it still fits.
        assert!(lpc_fits_32bit(16, &[16384, -16384], 14));
        // Twice that does not.
        assert!(!lpc_fits_32bit(16, &[16384, -16384, 16384, -16384], 14));
        // 24-bit samples with 15-bit coefficients: 2^23 * 2^15 needs 40 bits.
        assert!(!lpc_fits_32bit(24, &[16383, -16384], 14));
        assert!(!lpc_fits_32bit(17, &[30000, 30000], 0));
        assert!(lpc_fits_32bit(17, &[1, 1], 0));
        // The prediction fits but the residual estimate (sample plus prediction) does not.
        assert!(!lpc_fits_32bit(31, &[1], 0));
        assert!(lpc_fits_32bit(31, &[1], 1));
        // For 32-bit samples the residual estimate alone is 33 bits: always the 64-bit path.
        assert!(!lpc_fits_32bit(32, &[0], 0));
    }
}
