// The arithmetic is that of the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd), as
// in mod.rs; this way of doing it is barfoo's own.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! Blocks on 32-bit ARM: a block is read first and then predicted, two channels at a time, as `arm` does
//! it on small cores.

use super::fast::*;
use super::*;
use crate::flac::neon::*;
pub use super::neon::{output, wide_matrix, wide_output};
use super::neon::columns_of_pair;

/// Channels of a substream that the loops take at most: all that Atmos has.
pub const CHANNELS: usize = ROW;

/// Whether to use what is here. `BARFOO_MLP=plain` forces the portable code, for testing.
pub fn usable() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| std::env::var_os("BARFOO_MLP").is_none_or(|v| v != "plain"))
}

/// There is only one way.
pub fn wide() -> bool {
    false
}

/// The table for a kind and a number of low bits, by the next nine bits: the six lowest bits of an entry
/// are how many the residual takes, low ones included, and the rest is what those read as a number lack
/// to be the residual. Made when first needed, as only a few ever are.
fn codes(kind: usize, low: u32) -> &'static [i32; 512] {
    static ALL: [[std::sync::OnceLock<Box<[i32; 512]>>; 26]; 4] = [const { [const { std::sync::OnceLock::new() }; 26] }; 4];
    ALL[kind & 3][low as usize].get_or_init(|| {
        Box::new(std::array::from_fn(|i| {
            let entry = bits::table(kind)[i];
            let len = entry as u32 & 63;
            ((entry as i32 >> 8) - (i as i32 >> (9 - len))) << (low + 6) | (len + low) as i32
        }))
    })
}

/// How many bits are sure to be there wherever a word is loaded.
const WHOLE: u32 = 25;

/// How a channel's residuals are read.
#[derive(Clone, Copy)]
struct Reading {
    /// None for those that can have more than `WHOLE` bits.
    codes: Option<&'static [i32; 512]>,
    table: &'static bits::Table,
    low: u32,
    add: i32,
    quantiser: u32,
}

/// What a substream's headers say, as the loops want it.
pub struct Plan {
    readings: [Option<Reading>; CHANNELS],
    /// By pair of channels: the coefficients, so that all sums are to be shifted by 16, and the masks.
    a: [[[i32; 2]; 8]; CHANNELS / 2],
    b: [[[i32; 2]; 4]; CHANNELS / 2],
    masks: [[i32; 2]; CHANNELS / 2],
    /// The higher orders of each pair.
    orders: [[usize; 2]; CHANNELS / 2],
}

/// Rows of a pair of channels, the block before's last ones first.
type Pair = [[i32; 2]; MAX_UNIT + 16];
const BEFORE: usize = 8;

/// Until a row is predicted `outputs` holds its residuals.
#[repr(C, align(64))]
pub struct Work {
    outputs: [Pair; CHANNELS / 2],
    errors: [Pair; CHANNELS / 2],
}

/// The last rows of `Work`'s arrays of a substream's last block.
pub struct Past {
    outputs: [[[i32; 2]; BEFORE]; CHANNELS / 2],
    errors: [[[i32; 2]; BEFORE]; CHANNELS / 2],
}

impl Plan {
    fn make(&mut self, s: &Part) {
        *self = Plan { readings: [None; CHANNELS], a: Default::default(), b: Default::default(), masks: Default::default(), orders: Default::default() };
        for (k, (ch, quantiser)) in s.channels.iter().zip(s.quantiser).enumerate() {
            let low = ch.lsbs - quantiser;
            // Numbers are stored from the middle of their range.
            let middle = match (ch.huffman, low) {
                (0, 0) => 0,
                (0, _) => 1 << (low - 1),
                (kind, _) => ((4i64 << low) >> kind) as i32,
            };
            let most = low + if ch.huffman > 0 { 9 } else { 0 };
            self.readings[k] = Some(Reading {
                codes: (most <= WHOLE).then(|| codes(ch.huffman, low)),
                table: bits::table(ch.huffman),
                low,
                add: ch.offset.wrapping_sub(middle),
                quantiser: *quantiser,
            });
            let (pair, side) = (k / 2, k % 2);
            self.masks[pair][side] = -1 << quantiser;
            // From 8 to 15 where there is a filter.
            let shift = 16 - ch.shifts[(ch.orders[0] == 0) as usize].min(16);
            for (to, v) in self.a[pair].iter_mut().zip(ch.a) {
                to[side] = v << shift;
            }
            for (to, v) in self.b[pair].iter_mut().zip(ch.b) {
                to[side] = v << shift;
            }
            for (to, order) in self.orders[pair].iter_mut().zip(ch.orders) {
                *to = (*to).max(order);
            }
        }
    }
}

/// Read the residuals of `rows` rows, from the bit `at` of `data` on. Gives where the next one is.
///
/// Words are loaded from where each residual begins. A window that is kept would need 64 bits, whose
/// shifts are several instructions each.
///
/// # Safety
/// Readable bytes for all residuals, and eight more.
unsafe fn read(readings: &[Option<Reading>], bypass: u32, data: *const u8, mut at: usize, outputs: &mut [Pair; CHANNELS / 2], bypassed: &mut [i32], rows: usize) -> usize {
    let word = |at: usize| u32::from_be(data.add(at / 8).cast::<u32>().read_unaligned()) << (at % 8);
    // The next `n` bits, at most 32.
    let next = |at: usize, n: u32| {
        let two = u64::from_be(data.add(at / 8).cast::<u64>().read_unaligned()) << (at % 8);
        (two >> 1 >> (63 - n)) as u32
    };
    for row in 0..rows {
        if bypass > 0 {
            bypassed[row] = next(at, bypass) as i32;
            at += bypass as usize;
        }
        for (k, r) in readings.iter().enumerate() {
            let Some(r) = r else { break };
            let v = if let Some(codes) = r.codes {
                let window = word(at);
                let entry = codes[(window >> 23) as usize];
                let n = entry as u32 & 63;
                at += n as usize;
                ((window >> 1 >> (31 - (n & 31))) as i32).wrapping_add(entry >> 6)
            } else {
                let entry = r.table[(word(at) >> 23) as usize];
                at += entry as usize & 63;
                let low = next(at, r.low);
                at += r.low as usize;
                ((entry as i32 >> 8) << r.low).wrapping_add(low as i32)
            };
            outputs[k / 2][BEFORE + row][k % 2] = v.wrapping_add(r.add) << r.quantiser;
        }
    }
    at
}

/// Predict `rows` rows of a pair of channels, from `A` past outputs and `B` past errors.
unsafe fn predict<const A: usize, const B: usize>(a: &[[i32; 2]; 8], b: &[[i32; 2]; 4], mask: &[i32; 2], outputs: &mut Pair, errors: &mut Pair, rows: usize) {
    let load = |v: &[i32; 2]| vld1_s32(v.as_ptr());
    let a: [int32x2_t; A] = std::array::from_fn(|i| load(&a[i]));
    let b: [int32x2_t; B] = std::array::from_fn(|i| load(&b[i]));
    let mask = load(mask);
    let (outputs, errors) = (outputs.as_mut_ptr().add(BEFORE), errors.as_mut_ptr().add(BEFORE));
    // The next prediction waits for the last ones: those stay in registers, and are multiplied last.
    let (mut output, mut error) = (load(&*outputs.sub(1)), load(&*errors.sub(1)));
    for row in 0..rows {
        let (to, to_error) = (outputs.add(row), errors.add(row));
        let mut sum = vdupq_n_s64(0);
        for i in (1..A).rev() {
            sum = vmlal_s32(sum, load(&*to.sub(i + 1)), a[i]);
        }
        for i in (1..B).rev() {
            sum = vmlal_s32(sum, load(&*to_error.sub(i + 1)), b[i]);
        }
        if B > 0 {
            sum = vmlal_s32(sum, error, b[0]);
        }
        if A > 0 {
            sum = vmlal_s32(sum, output, a[0]);
        }
        let predicted = vshrn_n_s64::<16>(sum);
        output = vadd_s32(load(&*to), vand_s32(predicted, mask));
        error = vsub_s32(output, predicted);
        vst1_s32((*to).as_mut_ptr(), output);
        vst1_s32((*to_error).as_mut_ptr(), error);
    }
}

type Predict = unsafe fn(&[[i32; 2]; 8], &[[i32; 2]; 4], &[i32; 2], &mut Pair, &mut Pair, usize);
/// `predict` by the orders.
static WAYS: [[Predict; 5]; 9] = {
    macro_rules! ways {
        ($($a:literal)*) => { [$([predict::<$a, 0>, predict::<$a, 1>, predict::<$a, 2>, predict::<$a, 3>, predict::<$a, 4>]),*] };
    }
    ways!(0 1 2 3 4 5 6 7 8)
};

/// Read and predict a block, and put its samples into the columns.
///
/// # Safety
/// `usable()`, `bits` over what `Fast::load` was given, and `rows` from `done` on within a unit.
pub unsafe fn read_and_predict(s: Part, which: usize, fast: &mut Fast, bits: &mut Bits, done: usize, rows: usize) {
    let n = s.channels.len();
    let (plan, work, past) = (&mut fast.plans[which], &mut fast.work, &mut fast.past[which]);
    if s.changed {
        plan.make(&s);
    }
    if s.fresh {
        *past = Past { outputs: Default::default(), errors: Default::default() };
    }
    for (k, ch) in s.channels.iter_mut().enumerate() {
        // A header gave this channel its past errors.
        if std::mem::take(&mut ch.given) {
            for (i, v) in ch.errors.iter().enumerate() {
                past.errors[k / 2][BEFORE - 1 - i][k % 2] = *v;
            }
        }
    }
    let pairs = n.div_ceil(2);
    for p in 0..pairs {
        work.outputs[p][..BEFORE].copy_from_slice(&past.outputs[p]);
        work.errors[p][..BEFORE].copy_from_slice(&past.errors[p]);
    }
    let at = read(&plan.readings, s.bypass, fast.data.as_ptr(), bits.at(), &mut work.outputs, &mut fast.bypassed, rows);
    bits.go_to(at);
    for p in 0..pairs {
        let (outputs, errors) = (&mut work.outputs[p], &mut work.errors[p]);
        let [a, b] = plan.orders[p];
        WAYS[a][b](&plan.a[p], &plan.b[p], &plan.masks[p], outputs, errors, rows);
        past.outputs[p].copy_from_slice(&outputs[rows..rows + BEFORE]);
        past.errors[p].copy_from_slice(&errors[rows..rows + BEFORE]);
    }
    for (p, to) in fast.columns[s.min..s.min + n].chunks_mut(2).enumerate() {
        columns_of_pair(work.outputs[p][BEFORE..].as_ptr().cast(), to, done, rows);
    }
}

/// `matrix` with `N` terms, not none, and with a bypassed bit or without.
unsafe fn matrix_of<const N: usize, const BIT: bool>(m: &Matrix, from: &[*const i32; TERMS], to: *mut i32, rows: usize, mask: i32, bits: *const i32) {
    let coeffs: [int32x2_t; N] = std::array::from_fn(|i| vdup_n_s32(m.coeffs[i]));
    let (mask, down, one) = (vdupq_n_s32(mask), vdupq_n_s32(-(m.bit as i32)), vdupq_n_s32(1));
    for row in (0..rows).step_by(4) {
        let (mut a, mut b) = (vdupq_n_s64(0), vdupq_n_s64(0));
        for i in 0..N {
            let v = vld1q_s32(from[i].add(row));
            a = vmlal_s32(a, vget_low_s32(v), coeffs[i]);
            b = vmlal_s32(b, vget_high_s32(v), coeffs[i]);
        }
        let mut v = vandq_s32(vcombine_s32(vshrn_n_s64::<14>(a), vshrn_n_s64::<14>(b)), mask);
        if BIT {
            v = vaddq_s32(v, vandq_s32(vshlq_s32(vld1q_s32(bits.add(row)), down), one));
        }
        vst1q_s32(to.add(row), v);
    }
}

/// Work out a matrix on `rows` rows: `from` are the terms' columns, `to` its own, and `bits` the
/// bypassed bits. Up to three rows more are written.
///
/// # Safety
/// Room for that in all columns.
pub unsafe fn matrix(m: &Matrix, from: &[*const i32; TERMS], to: *mut i32, rows: usize, mask: i32, bits: *const i32) {
    macro_rules! ways {
        ($($n:literal)*) => {
            match (m.terms, m.bit != NO_BIT) {
                $(($n, false) => matrix_of::<$n, false>(m, from, to, rows, mask, bits),
                ($n, true) => matrix_of::<$n, true>(m, from, to, rows, mask, bits),)*
                (_, bit) => {
                    for row in 0..rows {
                        *to.add(row) = if bit { *bits.add(row) >> m.bit & 1 } else { 0 };
                    }
                }
            }
        };
    }
    ways!(1 2 3 4 5 6 7 8 9 10)
}

/// Give `channels` their past from where the loops keep it, or take it from them.
pub fn move_past(channels: &mut [Channel], past: &mut Past, back: bool) {
    for (k, ch) in channels.iter_mut().enumerate() {
        for (kept, own) in [(&mut past.outputs[k / 2], &mut ch.outputs[..]), (&mut past.errors[k / 2], &mut ch.errors[..])] {
            for (i, v) in own.iter_mut().enumerate() {
                let kept = &mut kept[BEFORE - 1 - i][k % 2];
                if back { *kept = *v } else { *v = *kept }
            }
        }
    }
}
