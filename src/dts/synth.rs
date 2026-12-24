// Ported from the DTS decoder of the Rust crates karbon-audio and karbon-audio-lgpl 0.3.6, which
// follows FFmpeg's (libavcodec/dca*.c).
//
// Copyright 2016 foo86 and FFmpeg's other authors
// Copyright 2026 LaRevueGeeK
//
// Licensed under the GNU Lesser General Public License, version 2.1 or later: see COPYING.DTS at
// the root of this repository for the full text.

//! Bands to samples: a transform and a window over the last 16 of them, in whole numbers that are
//! rounded and clipped to 24 bits just where the encoder's were.

use super::tables::*;
use super::{clip23, norm};

/// One channel's synthesis.
pub struct Synth {
    /// The last transforms, newest at `at`, going round: 16 of 32 numbers or of 64.
    past: Box<[i32; 1024]>,
    at: usize,
    /// What the last output adds to the next.
    carry: [i32; 64],
}

#[inline(always)]
fn times(a: i32, b: i32) -> i32 {
    norm(a as i64 * b as i64, 23)
}

fn clip(values: &mut [i32]) {
    for v in values {
        *v = (*v).clamp(-(1 << 23), (1 << 23) - 1);
    }
}

/// Split `from` for two transforms of half the size: sums of neighbours, in pairs from the first
/// one on and from the second.
fn split(from: &[i32], to: &mut [i32]) {
    let half = from.len() / 2;
    let (even, odd) = to.split_at_mut(half);
    odd[0] = from[0];
    for i in 0..half {
        even[i] = from[2 * i].wrapping_add(from[2 * i + 1]);
        if i > 0 {
            odd[i] = from[2 * i].wrapping_add(from[2 * i - 1]);
        }
    }
}

/// The same for what came out as `odd`: every other one, and sums of the rest.
fn split_odd(from: &[i32], to: &mut [i32]) {
    let half = from.len() / 2;
    let (even, odd) = to.split_at_mut(half);
    odd[0] = from[1];
    for i in 0..half {
        even[i] = from[2 * i];
        if i > 0 {
            odd[i] = from[2 * i - 1].wrapping_add(from[2 * i + 1]);
        }
    }
}

fn dct_a(from: &[i32], to: &mut [i32]) {
    for (to, row) in to.iter_mut().zip(&DCT_A) {
        let mut sum = 0;
        for k in 0..8 {
            sum += row[k] as i64 * from[k] as i64;
        }
        *to = norm(sum, 23);
    }
}

fn dct_b(from: &[i32], to: &mut [i32]) {
    for (to, row) in to.iter_mut().zip(&DCT_B) {
        let mut sum = (from[0] as i64) << 23;
        for k in 0..7 {
            sum += row[k] as i64 * from[1 + k] as i64;
        }
        *to = norm(sum, 23);
    }
}

/// Join two halves into one of twice the size: sums, then differences backwards, each scaled.
fn join(by: &[i32], from: &[i32], to: &mut [i32]) {
    let half = by.len() / 2;
    for i in 0..half {
        to[i] = times(by[i], from[i].wrapping_add(from[half + i]));
        let k = half - 1 - i;
        to[half + i] = times(by[half + i], from[k].wrapping_sub(from[half + k]));
    }
}

/// The same for the odd ones, where only the second half is scaled, beforehand.
fn join_odd(by: &[i32], from: &[i32], to: &mut [i32]) {
    let half = by.len();
    for i in 0..half {
        let second = times(by[i], from[half + i]);
        to[i] = from[i].wrapping_add(second);
        to[2 * half - 1 - i] = from[i].wrapping_sub(second);
    }
}

/// Loud input is divided by four for the transform. By how many bits it was shifted.
fn scale_down(from: &[i32], to: &mut [i32]) -> u32 {
    let mut sum = 0i32;
    for v in from {
        sum = sum.wrapping_add(v.wrapping_abs());
    }
    let shift = if sum > 0x40_0000 { 2 } else { 0 };
    for (to, v) in to.iter_mut().zip(from) {
        *to = v.wrapping_add((1 << shift) >> 1) >> shift;
    }
    shift
}

fn finish(from: &[i32], shift: u32, to: &mut [i32]) {
    let half = from.len() / 2;
    for i in 0..half {
        let a = clip23((from[i] as i64) << shift) as i64;
        let b = clip23((from[2 * half - 1 - i] as i64) << shift) as i64;
        to[i] = clip23(a - b);
        to[half + i] = clip23(a + b);
    }
}

fn transform_32(bands: &[i32; 32], to: &mut [i32]) {
    let (mut a, mut b) = ([0; 32], [0; 32]);
    let shift = scale_down(bands, &mut a);
    split(&a, &mut b);
    clip(&mut b);
    split(&b[..16], &mut a[..16]);
    split_odd(&b[16..], &mut a[16..]);
    clip(&mut a);
    dct_a(&a[..8], &mut b[..8]);
    for i in [8, 16, 24] {
        dct_b(&a[i..i + 8], &mut b[i..i + 8]);
    }
    clip(&mut b);
    join(&MOD_A, &b[..16], &mut a[..16]);
    join_odd(&MOD_B, &b[16..], &mut a[16..]);
    clip(&mut a);
    join(&MOD_C, &a, &mut b);
    finish(&b, shift, to);
}

fn transform_64(bands: &[i32; 64], to: &mut [i32]) {
    let (mut a, mut b) = ([0; 64], [0; 64]);
    let shift = scale_down(bands, &mut a);
    split(&a, &mut b);
    clip(&mut b);
    split(&b[..32], &mut a[..32]);
    split_odd(&b[32..], &mut a[32..]);
    clip(&mut a);
    split(&a[..16], &mut b[..16]);
    for i in [16, 32, 48] {
        split_odd(&a[i..i + 16], &mut b[i..i + 16]);
    }
    clip(&mut b);
    dct_a(&b[..8], &mut a[..8]);
    for i in (8..64).step_by(8) {
        dct_b(&b[i..i + 8], &mut a[i..i + 8]);
    }
    clip(&mut a);
    join(&MOD_A, &a[..16], &mut b[..16]);
    for i in [16, 32, 48] {
        join_odd(&MOD_B, &a[i..i + 16], &mut b[i..i + 16]);
    }
    clip(&mut b);
    join(&MOD64_A, &b[..32], &mut a[..32]);
    join_odd(&MOD64_B, &b[32..], &mut a[32..]);
    clip(&mut a);
    join(&MOD64_C, &a, &mut b);
    finish(&b, shift, to);
}

impl Synth {
    pub fn new() -> Self {
        Synth { past: Box::new([0; 1024]), at: 0, carry: [0; 64] }
    }

    pub fn reset(&mut self) {
        self.past.fill(0);
        self.at = 0;
        self.carry = [0; 64];
    }

    /// 32 samples out of one of each of 32 bands.
    pub fn make_32(&mut self, perfect: bool, bands: &[i32; 32], to: &mut [i32]) {
        transform_32(bands, &mut self.past[self.at..self.at + 32]);
        self.window::<16>(if perfect { &WINDOW_32_PERFECT } else { &WINDOW_32 }, 21, to);
    }

    /// 64 samples out of one of each of 64 bands.
    pub fn make_64(&mut self, bands: &[i32; 64], to: &mut [i32]) {
        transform_64(bands, &mut self.past[self.at..self.at + 64]);
        self.window::<32>(&WINDOW_64, 20, to);
    }

    /// `HALF`: half as many as there are bands.
    #[inline(always)]
    fn window<const HALF: usize>(&mut self, window: &[i32], bits: u32, to: &mut [i32]) {
        let mask = 32 * HALF - 1;
        let past = |i: usize| self.past[(self.at + i) & mask] as i64;
        for i in 0..HALF {
            let mut a = (self.carry[i] as i64) << bits;
            let mut b = (self.carry[HALF + i] as i64) << bits;
            let (mut c, mut d) = (0, 0);
            for j in (0..32 * HALF).step_by(4 * HALF) {
                a += window[j + i] as i64 * past(j + i);
                b += window[j + HALF + i] as i64 * past(j + HALF - 1 - i);
                c += window[j + 2 * HALF + i] as i64 * past(j + HALF + i);
                d += window[j + 3 * HALF + i] as i64 * past(j + 2 * HALF - 1 - i);
            }
            to[i] = clip23(norm(a, bits) as i64);
            to[HALF + i] = clip23(norm(b, bits) as i64);
            self.carry[i] = norm(c, bits);
            self.carry[HALF + i] = norm(d, bits);
        }
        self.at = self.at.wrapping_sub(2 * HALF) & mask;
    }
}

/// Twice as many samples of the LFE, from the second half of `plane` to all of it: a quarter and
/// three quarters of the way between two. `last` is the one before.
pub fn lfe_to_double_rate(plane: &mut [i32], last: &mut i32) {
    let half = plane.len() / 2;
    for i in 0..half {
        let (a, b) = (*last as i64, plane[half + i] as i64);
        plane[2 * i] = clip23(norm(2_097_471 * b + 6_291_137 * a, 23) as i64);
        plane[2 * i + 1] = clip23(norm(6_291_137 * b + 2_097_471 * a, 23) as i64);
        *last = b as i32;
    }
}
