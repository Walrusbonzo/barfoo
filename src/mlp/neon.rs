// The arithmetic is that of the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd), as
// in mod.rs; this way of doing it is barfoo's own.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! What 64-bit and 32-bit ARM do alike.

use super::fast::*;
use super::*;
use crate::flac::neon::*;

#[inline(always)]
pub unsafe fn copy(from: *const i32, to: *mut i32, vectors: usize) {
    for i in (0..vectors).step_by(4) {
        // Both ways two registers at a time.
        let four = from.add(4 * i).cast::<[i32; 16]>().read_unaligned();
        to.add(4 * i).cast::<[i32; 16]>().write_unaligned(four);
    }
}

/// Take rows of one or two samples apart into columns, from place `done` on. Up to seven more
/// than `rows` are written, which don't count.
pub unsafe fn columns_of_pair(from: *const i32, to: &mut [[i32; COLUMN]], done: usize, rows: usize) {
    let mut columns = to.iter_mut().map(|c| c[done..done + rows.next_multiple_of(8)].as_mut_ptr());
    let Some(first) = columns.next() else { return };
    let second = columns.next();
    let mut row = 0;
    while row < rows {
        let from = from.add(2 * row);
        let (a, b) = (vld1q_s32(from), vld1q_s32(from.add(4)));
        let (c, d) = (vld1q_s32(from.add(8)), vld1q_s32(from.add(12)));
        vst1q_s32(first.add(row), vuzp1q_s32(a, b));
        vst1q_s32(first.add(row + 4), vuzp1q_s32(c, d));
        if let Some(second) = second {
            vst1q_s32(second.add(row), vuzp2q_s32(a, b));
            vst1q_s32(second.add(row + 4), vuzp2q_s32(c, d));
        }
        row += 8;
    }
}

/// Whether an instruction saturated since `forget_saturation`.
#[inline(always)]
unsafe fn saturated() -> bool {
    #[cfg(target_arch = "aarch64")]
    let state: u64;
    #[cfg(target_arch = "aarch64")]
    std::arch::asm!("mrs {}, fpsr", out(reg) state, options(nostack, preserves_flags));
    #[cfg(target_arch = "arm")]
    let state: u32;
    #[cfg(target_arch = "arm")]
    std::arch::asm!("vmrs {}, fpscr", out(reg) state, options(nostack, preserves_flags));
    state >> 27 & 1 != 0
}
#[inline(always)]
unsafe fn forget_saturation() {
    #[cfg(target_arch = "aarch64")]
    std::arch::asm!("msr fpsr, xzr", options(nostack, preserves_flags));
    // The same register says how to round there: the rest stays as it is.
    #[cfg(target_arch = "arm")]
    std::arch::asm!("vmrs {0}, fpscr", "bic {0}, {0}, #0x8000000", "vmsr fpscr, {0}", out(reg) _, options(nostack, preserves_flags));
}

/// Shift the samples of `N` columns to where they belong, by the number beside each, and put them
/// side by side. Gives each channel's samples folded together, and says whether all are in range.
///
/// # Safety
/// Whole vectors in the columns, and room for `SPARE` more in `out`.
pub unsafe fn output<const N: usize>(from: &[(*const i32, i32); MAX_CHANNELS], rows: usize, out: *mut i32, folds: &mut [u32; MAX_CHANNELS]) -> bool {
    if from[..N].iter().any(|f| f.1 < 0) {
        shifted::<N, true>(from, rows, out, folds)
    } else {
        shifted::<N, false>(from, rows, out, folds)
    }
}

/// `output`, where some shifts are to the right (`DOWN`) or none.
unsafe fn shifted<const N: usize, const DOWN: bool>(from: &[(*const i32, i32); MAX_CHANNELS], rows: usize, out: *mut i32, folds: &mut [u32; MAX_CHANNELS]) -> bool {
    // The shift up to the top of 32 bits saturates where a sample is out of range, and that is
    // kept in a register: not in the compiler's sight, but it can't move loads and stores past
    // either of these.
    forget_saturation();
    let zero = vdupq_n_s32(0);
    let (mut fold, mut shift) = ([zero; N], [zero; N]);
    for i in 0..N {
        shift[i] = vdupq_n_s32(from[i].1 + 8);
    }
    let mut row = 0;
    while row < rows {
        let out = out.add(row * N);
        macro_rules! load {
            ($i:literal) => {
                if $i < N {
                    let mut x = vld1q_s32(from[$i].0.add(row));
                    if rows - row < 4 {
                        x = vandq_s32(x, vreinterpretq_s32_u32(vcltq_s32(vld1q_s32([0, 1, 2, 3].as_ptr()), vdupq_n_s32((rows - row) as i32))));
                    }
                    let mut x = vqshlq_s32(x, shift[$i]);
                    if DOWN {
                        // The bits that a shift to the right loses.
                        x = vandq_s32(x, vdupq_n_s32(-1 << 8));
                    }
                    fold[$i] = veorq_s32(fold[$i], x);
                    x
                } else {
                    zero
                }
            };
        }
        match N {
            1 => vst1q_s32(out, load!(0)),
            2 => {
                let (a, b) = (load!(0), load!(1));
                vst1q_s32(out, vzip1q_s32(a, b));
                vst1q_s32(out.add(4), vzip2q_s32(a, b));
            }
            3 => vst3q_s32(out, int32x4x3_t(load!(0), load!(1), load!(2))),
            _ => {
                let (a, b, c, d) = (load!(0), load!(1), load!(2), load!(3));
                let (e, f) = (vtrn1q_s32(a, b), vtrn1q_s32(c, d));
                let (g, h) = (vtrn2q_s32(a, b), vtrn2q_s32(c, d));
                let (v, w) = (load!(4), load!(5));
                if N > 6 {
                    let (x, y) = (load!(6), load!(7));
                    let (i, j) = (vtrn1q_s32(v, w), vtrn1q_s32(x, y));
                    let (k, l) = (vtrn2q_s32(v, w), vtrn2q_s32(x, y));
                    macro_rules! store {
                        ($i:literal, $how:ident, $a:expr, $b:expr, $c:expr, $d:expr) => {
                            vst1q_s32(out.add($i * N), vreinterpretq_s32_s64($how(vreinterpretq_s64_s32($a), vreinterpretq_s64_s32($b))));
                            vst1q_s32(out.add($i * N + 4), vreinterpretq_s32_s64($how(vreinterpretq_s64_s32($c), vreinterpretq_s64_s32($d))));
                        };
                    }
                    store!(0, vtrn1q_s64, e, f, i, j);
                    store!(1, vtrn1q_s64, g, h, k, l);
                    store!(2, vtrn2q_s64, e, f, i, j);
                    store!(3, vtrn2q_s64, g, h, k, l);
                    row += 4;
                    continue;
                }
                let (r, s) = (vzip1q_s32(v, w), vzip2q_s32(v, w));
                // From the first row to the last: with five channels each overwrites what the one
                // before had too much.
                macro_rules! store {
                    ($i:literal, $how:ident, $a:expr, $b:expr, $two:expr) => {
                        vst1q_s32(out.add($i * N), vreinterpretq_s32_s64($how(vreinterpretq_s64_s32($a), vreinterpretq_s64_s32($b))));
                        if N > 4 {
                            vst1_s32(out.add($i * N + 4), $two);
                        }
                    };
                }
                store!(0, vtrn1q_s64, e, f, vget_low_s32(r));
                store!(1, vtrn1q_s64, g, h, vget_high_s32(r));
                store!(2, vtrn2q_s64, e, f, vget_low_s32(s));
                store!(3, vtrn2q_s64, g, h, vget_high_s32(s));
            }
        }
        row += 4;
    }
    let saturated = saturated();
    for i in 0..N {
        let v = veor_s32(vget_low_s32(fold[i]), vget_high_s32(fold[i]));
        folds[i] = (vget_lane_s32::<0>(v) ^ vget_lane_s32::<1>(v)) as u32 >> 8;
    }
    // That something saturated can be a sample that the shift would have
    // brought back into range by losing its upper bits, so look again without.
    !saturated || again::<N>(from, rows, out, folds)
}

/// `output`, sample by sample.
#[cold]
unsafe fn again<const N: usize>(from: &[(*const i32, i32); MAX_CHANNELS], rows: usize, out: *mut i32, folds: &mut [u32; MAX_CHANNELS]) -> bool {
    let mut good = true;
    for (i, (from, shift)) in from[..N].iter().enumerate() {
        folds[i] = 0;
        for row in 0..rows {
            let x = *from.add(row) << (*shift).max(0) >> (-shift).max(0);
            folds[i] ^= x as u32;
            good &= (-1 << 23..1 << 23).contains(&x);
            *out.add(row * N + i) = x << 8;
        }
    }
    good
}

/// `wide_matrix` with `N` terms, whose numbers change over the access unit if it is `MOVING`.
unsafe fn wide_matrix_of<const N: usize, const MOVING: bool>(m: &WideMatrix, rows: usize) {
    // The sums of eight rows, two in a vector.
    macro_rules! sums {
        ($by:expr, $at:expr) => {{
            let mut sums = [vdupq_n_s64(0); 4];
            for i in 0..N {
                let (from, by) = (m.from[i].add($at), vld1q_dup_s32($by.as_ptr().add(i)));
                let (a, b) = (vld1q_s32(from), vld1q_s32(from.add(4)));
                sums[0] = vmlal_s32(sums[0], vget_low_s32(a), vget_low_s32(by));
                sums[1] = vmlal_high_s32(sums[1], a, by);
                sums[2] = vmlal_s32(sums[2], vget_low_s32(b), vget_low_s32(by));
                sums[3] = vmlal_high_s32(sums[3], b, by);
            }
            sums
        }};
    }
    let (mask, ones, down) = (vdupq_n_s32(m.mask), vdupq_n_s32(m.bits), vdupq_n_s32(-(m.bit as i32)));
    let mut part = m.part;
    for at in (0..rows).step_by(8) {
        let mut sums = sums!(m.coeffs, at);
        if MOVING {
            for (sum, change) in sums.iter_mut().zip(sums!(m.deltas, at)) {
                let parts = vcreate_u32(part as u64 | ((part + m.step) as u64) << 32);
                part += 2 * m.step;
                let change = vreinterpretq_u64_s64(vshrq_n_s64::<18>(change));
                let high = vshlq_n_u64::<32>(vmull_u32(vshrn_n_u64::<32>(change), parts));
                *sum = vaddq_s64(*sum, vreinterpretq_s64_u64(vmlal_u32(high, vmovn_u64(change), parts)));
            }
        }
        for (i, two) in sums.as_chunks::<2>().0.iter().enumerate() {
            let sum = vshrn_high_n_s64::<18>(vshrn_n_s64::<18>(two[0]), two[1]);
            let bits = vreinterpretq_s32_u32(vshlq_u32(vreinterpretq_u32_s32(vld1q_s32(m.bypassed.add(at + 4 * i))), down));
            vst1q_s32(m.to.add(at + 4 * i), vaddq_s32(vandq_s32(sum, mask), vandq_s32(bits, ones)));
        }
    }
}

/// Work out one of Atmos's matrices on `rows` rows. Up to seven more are written.
///
/// # Safety
/// Room for whole vectors in all columns.
pub unsafe fn wide_matrix(m: &WideMatrix, rows: usize) {
    type Way = unsafe fn(&WideMatrix, usize);
    macro_rules! ways {
        ($($n:literal)*) => { [$([wide_matrix_of::<$n, false>, wide_matrix_of::<$n, true>]),*] };
    }
    static WAYS: [[Way; 2]; WIDE_TERMS + 1] = ways!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17);
    WAYS[m.terms][m.moving as usize](m, rows)
}

/// Shift a column's samples to where they belong and give them to `to`, clipped to 24 bits. Gives all
/// of them folded together, from before the clipping.
///
/// # Safety
/// None is needed; it is as on x86-64.
pub unsafe fn wide_output(from: &[i32], to: &mut [i32], shift: i32) -> u32 {
    // To the right when it is negative.
    let by = vdupq_n_s32(shift);
    let (low, high) = (vdupq_n_s32(-1 << 23), vdupq_n_s32((1 << 23) - 1));
    let mut fold = vdupq_n_s32(0);
    let ((from, last), (to, end)) = (from[..to.len()].as_chunks::<4>(), to.as_chunks_mut::<4>());
    for (from, to) in from.iter().zip(to) {
        let v = vshlq_s32(vld1q_s32(from.as_ptr()), by);
        fold = veorq_s32(fold, v);
        vst1q_s32(to.as_mut_ptr(), vminq_s32(vmaxq_s32(v, low), high));
    }
    let v = veor_s32(vget_low_s32(fold), vget_high_s32(fold));
    let mut fold = (vget_lane_s32::<0>(v) ^ vget_lane_s32::<1>(v)) as u32;
    for (from, to) in last.iter().zip(end) {
        let v = *from << shift.max(0) >> (-shift).max(0);
        fold ^= v as u32;
        *to = v.clamp(-1 << 23, (1 << 23) - 1);
    }
    fold
}
