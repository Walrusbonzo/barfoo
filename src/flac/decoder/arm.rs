// Written for this crate. What it computes is `FLAC__lpc_restore_signal` and
// `FLAC__lpc_restore_signal_wide` of libFLAC (src/libFLAC/lpc.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Undoing linear prediction with NEON, for two channels at a time.
//!
//! Every sample waits for the one before it, so one channel cannot be done several samples at
//! a time. But two channels can go side by side, one in each half of a 64-bit vector, and then
//! each multiplication serves both. The last `N` samples stay in registers, which take turns:
//! after `N` samples the oldest is where it was, so the loop does `N` at a time and nothing is
//! moved.
//!
//! Wrapping addition does not care about order, so the results are those of the scalar code
//! for any input, including damaged streams whose values overflow.

use std::arch::aarch64::*;

/// A channel for [`lpc_restore_pair`]: as many warm-up samples as there are coefficients, then
/// the residual.
pub(super) struct Channel<'a> {
    pub data: &'a mut [i32],
    pub coefficients: &'a [i32],
    pub shift: u32,
}

/// The highest order done here. Above it there are no registers left.
pub(super) const MAX_ORDER: usize = 12;

/// Samples `from..to` in scalar code.
fn plain(channel: &mut Channel<'_>, wide: bool, from: usize, to: usize) {
    for i in from.max(channel.coefficients.len())..to {
        let mut sum = 0i64;
        for (j, &c) in channel.coefficients.iter().enumerate() {
            sum = sum.wrapping_add(i64::from(c).wrapping_mul(i64::from(channel.data[i - 1 - j])));
        }
        let prediction = if wide { (sum >> (channel.shift & 63)) as i32 } else { (sum as i32) >> (channel.shift & 31) };
        channel.data[i] = channel.data[i].wrapping_add(prediction);
    }
}

/// Undoes the predictions of two channels, of orders up to [`MAX_ORDER`], in place. `wide`
/// says that the sums are of 64 bits.
pub(super) fn lpc_restore_pair(mut channels: [Channel<'_>; 2], wide: bool) {
    let order = channels[0].coefficients.len().max(channels[1].coefficients.len());
    assert!((1..=MAX_ORDER).contains(&order));
    // Up to the order: the vector loop wants that many samples before its first for both.
    let order = order.next_multiple_of(2);
    let done = {
        let length = channels[0].data.len().min(channels[1].data.len());
        for channel in &mut channels {
            plain(channel, wide, 0, order.min(length));
        }
        macro_rules! by_order {
            ($($n:literal)*) => {
                match (order, wide) {
                    $(($n, false) => pair::<$n, false>(&mut channels), ($n, true) => pair::<$n, true>(&mut channels),)*
                    _ => unreachable!(),
                }
            };
        }
        by_order!(2 4 6 8 10 12)
    };
    for channel in &mut channels {
        let to = channel.data.len();
        plain(channel, wide, done, to);
    }
}

/// The vector loop, from sample `N` on. Returns where it stopped.
#[inline(never)]
fn pair<const N: usize, const WIDE: bool>(channels: &mut [Channel<'_>; 2]) -> usize {
    let [a, b] = channels;
    let length = a.data.len().min(b.data.len());
    if length < 2 * N {
        return N.min(length);
    }
    let coefficient = |channel: &Channel<'_>, j: usize| channel.coefficients.get(j).copied().unwrap_or(0);
    let two = |a: i32, b: i32| -> int32x2_t {
        // SAFETY: NEON is always there, and the array is two samples.
        unsafe { vld1_s32([a, b].as_ptr()) }
    };
    let c: [int32x2_t; N] = std::array::from_fn(|j| two(coefficient(a, j), coefficient(b, j)));
    // The sample before the first is `h[N - 1]`, the one before that `h[N - 2]`, and so on.
    let mut h: [int32x2_t; N] = std::array::from_fn(|i| two(a.data[i], b.data[i]));
    let mask = if WIDE { 63 } else { 31 };
    let right = [-i64::from(a.shift & mask), -i64::from(b.shift & mask)];
    let steps = length / N;
    let (a, b) = (a.data.as_mut_ptr(), b.data.as_mut_ptr());
    // SAFETY: NEON is always there. `at` is below `steps * N`, which is at most `length`, so
    // each sample read or written is inside both channels' data.
    unsafe {
        let right = vld1q_s64(right.as_ptr());
        let narrow_right = vmovn_s64(right);
        for step in 1..steps {
            // Sample `$s` of the step.
            macro_rules! sample {
                ($($s:literal)*) => {
                    $(if $s < N {
                        let at = step * N + $s;
                        let residual = vld1_lane_s32::<1>(b.add(at), vld1_dup_s32(a.add(at)));
                        // The newest sample's product last, as the others don't have to wait.
                        let prediction = if WIDE {
                            let mut sum = vmull_s32(c[N - 1], h[$s % N]);
                            for j in (0..N - 1).rev() {
                                sum = vmlal_s32(sum, c[j], h[($s + N - 1 - j) % N]);
                            }
                            vmovn_s64(vshlq_s64(sum, right))
                        } else {
                            let mut sum = vmul_s32(c[N - 1], h[$s % N]);
                            for j in (0..N - 1).rev() {
                                sum = vmla_s32(sum, c[j], h[($s + N - 1 - j) % N]);
                            }
                            vshl_s32(sum, narrow_right)
                        };
                        let new = vadd_s32(residual, prediction);
                        h[$s % N] = new;
                        vst1_lane_s32::<0>(a.add(at), new);
                        vst1_lane_s32::<1>(b.add(at), new);
                    })*
                };
            }
            sample!(0 1 2 3 4 5 6 7 8 9 10 11);
        }
    }
    steps * N
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_match_the_plain_loop() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut value = |bits: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            match seed % 16 {
                0 => i32::MAX >> (32 - bits),
                1 => i32::MIN >> (32 - bits),
                _ => (seed >> 20) as i32 >> (32 - bits),
            }
        };
        for round in 0..6000 {
            let mut below = |n: usize| (value(32) as u32 >> 1) as usize % n;
            let (wide, bits, precision) = (round % 2 == 0, [10, 16, 24, 32][below(4)], [12, 15, 32][below(3)]);
            let orders = [1 + below(MAX_ORDER), 1 + below(MAX_ORDER)];
            let lengths = orders.map(|o| if round % 3 == 0 { o + 1 + below(60) } else { 200 });
            let shifts = [below(if wide { 64 } else { 32 }) as u32, below(if wide { 64 } else { 32 }) as u32];
            let coefficients = orders.map(|o| (0..o).map(|_| value(precision)).collect::<Vec<i32>>());
            let mut got = lengths.map(|n| (0..n).map(|_| value(bits)).collect::<Vec<i32>>());
            let mut want = got.clone();
            for i in 0..2 {
                let mut channel = Channel { data: &mut want[i], coefficients: &coefficients[i], shift: shifts[i] };
                plain(&mut channel, wide, 0, lengths[i]);
            }
            let [a, b] = &mut got;
            lpc_restore_pair(
                [
                    Channel { data: a, coefficients: &coefficients[0], shift: shifts[0] },
                    Channel { data: b, coefficients: &coefficients[1], shift: shifts[1] },
                ],
                wide,
            );
            assert_eq!(got, want, "orders {orders:?}, lengths {lengths:?}, shifts {shifts:?}, wide {wide}");
        }
    }
}
