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
//!
//! Eight samples of each band are transformed at once, one in each lane of the vectors, and so is
//! the window: nothing has to be moved between lanes until the output is put in order.

use super::fast::*;
use super::tables::*;
use super::{clip23, norm};

/// The transforms before that the window needs, one more than it reaches back.
const PAST: usize = 16;

/// At the beginning of a cache line, as vectors as wide as that are slow across two.
#[repr(align(64))]
struct Past([[Num; PAST + LANES]; 64]);

/// One channel's synthesis.
pub struct Synth {
    /// For each number of a transform its last `PAST` values, oldest first, and the new ones.
    past: Box<Past>,
    /// The window of 32 that was used last, and still counts for half of the next output.
    perfect: bool,
}

/// A table as factors of `bits` bits.
const fn scaled<const N: usize>(from: &[i32; N], bits: u32) -> [Num; N] {
    let mut to = [ZERO; N];
    let mut i = 0;
    while i < N {
        to[i] = factor(from[i], bits);
        i += 1;
    }
    to
}

const fn scaled_rows<const N: usize, const M: usize>(from: &[[i32; N]; M]) -> [[Num; N]; M] {
    let mut to = [[ZERO; N]; M];
    let mut i = 0;
    while i < M {
        to[i] = scaled(&from[i], 23);
        i += 1;
    }
    to
}

static A: [[Num; 8]; 8] = scaled_rows(&DCT_A);
static B: [[Num; 7]; 8] = scaled_rows(&DCT_B);
static JOIN_A: [Num; 16] = scaled(&MOD_A, 23);
static JOIN_B: [Num; 8] = scaled(&MOD_B, 23);
static JOIN_C: [Num; 32] = scaled(&MOD_C, 23);
static JOIN64_A: [Num; 32] = scaled(&MOD64_A, 23);
static JOIN64_B: [Num; 16] = scaled(&MOD64_B, 23);
static JOIN64_C: [Num; 64] = scaled(&MOD64_C, 23);

/// What each output is made of: every second transform from the newest on, and every second from
/// the one before on, whose sum is rounded by itself.
type Window<const N: usize> = [[[Num; 8]; 2]; N];

const fn window<const N: usize, const ALL: usize>(from: &[i32; ALL], bits: u32) -> Window<N> {
    let mut to = [[[ZERO; 8]; 2]; N];
    let mut i = 0;
    while i < N * 16 {
        to[i % N][i / N % 2][i / N / 2] = factor(from[i], bits);
        i += 1;
    }
    to
}

static WINDOW: Window<32> = window(&WINDOW_32, 21);
static PERFECT: Window<32> = window(&WINDOW_32_PERFECT, 21);
static DOUBLE: Window<64> = window(&WINDOW_64, 20);

#[inline(always)]
fn clip_all<E: Eight>(values: &mut [E]) {
    for v in values {
        *v = v.clip();
    }
}

/// Split `from` for two transforms of half the size: sums of neighbours, in pairs from the first
/// one on and from the second.
#[inline(always)]
fn split<E: Eight>(from: &[E], to: &mut [E]) {
    let half = from.len() / 2;
    let (even, odd) = to.split_at_mut(half);
    for i in 0..half {
        even[i] = from[2 * i].add(from[2 * i + 1]);
        odd[i] = if i > 0 { from[2 * i].add(from[2 * i - 1]) } else { from[0] };
    }
}

/// The same for what came out as `odd`: every other one, and sums of the rest.
#[inline(always)]
fn split_odd<E: Eight>(from: &[E], to: &mut [E]) {
    let half = from.len() / 2;
    let (even, odd) = to.split_at_mut(half);
    for i in 0..half {
        even[i] = from[2 * i];
        odd[i] = if i > 0 { from[2 * i - 1].add(from[2 * i + 1]) } else { from[1] };
    }
}

#[inline(always)]
fn dct_a<E: Eight>(from: &[E], to: &mut [E]) {
    let from: &[E; 8] = from.first_chunk().unwrap();
    for (to, by) in to.iter_mut().zip(&A) {
        let mut sum = from[0].times(by[0]);
        for k in 1..8 {
            sum = from[k].times_add(by[k], sum);
        }
        *to = E::round::<23>(sum).clip();
    }
}

/// The outputs are the sums and the differences of two halves.
#[inline(always)]
fn dct_b<E: Eight>(from: &[E], to: &mut [E]) {
    let (from, to): (&[E; 8], &mut [E; 8]) = (from.first_chunk().unwrap(), to.first_chunk_mut().unwrap());
    let first = from[0].wide();
    for i in 0..4 {
        let by = &B[i];
        let (mut even, mut odd) = (first, from[1].times(by[0]));
        for k in [2, 4, 6] {
            even = from[k].times_add(by[k - 1], even);
            odd = from[k + 1].times_add(by[k], odd);
        }
        to[i] = E::round::<23>(E::add_wide(even, odd)).clip();
        to[7 - i] = E::round::<23>(E::sub_wide(even, odd)).clip();
    }
}

/// Join two halves into one of twice the size: sums, then differences backwards, each scaled.
#[inline(always)]
fn join<E: Eight>(by: &[Num], from: &[E], to: &mut [E]) {
    let half = by.len() / 2;
    let (from, to, by) = (&from[..2 * half], &mut to[..2 * half], &by[..2 * half]);
    for i in 0..half {
        let (a, b) = (from[i], from[half + i]);
        to[i] = E::round::<23>(a.add(b).times(by[i]));
        to[2 * half - 1 - i] = E::round::<23>(a.sub(b).times(by[2 * half - 1 - i]));
    }
}

/// The same for the odd ones, where only the second half is scaled, beforehand.
#[inline(always)]
fn join_odd<E: Eight>(by: &[Num], from: &[E], to: &mut [E]) {
    let half = by.len();
    let (from, to) = (&from[..2 * half], &mut to[..2 * half]);
    for i in 0..half {
        let second = E::round::<23>(from[half + i].times(by[i]));
        to[i] = from[i].add(second);
        to[2 * half - 1 - i] = from[i].sub(second);
    }
}

/// Loud input is divided by four for the transform, and its output multiplied.
#[inline(always)]
fn scale_down<E: Eight>(from: &[Lanes], to: &mut [E]) -> Option<E> {
    let mut sum = E::load(&[ZERO; LANES]);
    for (to, v) in to.iter_mut().zip(from) {
        *to = E::load(v);
        sum = sum.add(to.abs());
    }
    let loud = sum.loud()?;
    for v in to {
        *v = v.down(loud);
    }
    Some(loud)
}

/// The transform's last step, to the ends of the rows of `past`.
#[inline(always)]
fn finish<E: Eight>(from: &mut [E], loud: Option<E>, to: &mut [[Num; PAST + LANES]]) {
    if let Some(loud) = loud {
        for v in &mut *from {
            *v = v.up(loud);
        }
    }
    let half = from.len() / 2;
    let (first, second) = to[..2 * half].split_at_mut(half);
    for i in 0..half {
        let (a, b) = (from[i].clip(), from[2 * half - 1 - i].clip());
        a.sub(b).clip().store(first[i].last_chunk_mut().unwrap());
        a.add(b).clip().store(second[i].last_chunk_mut().unwrap());
    }
}

#[inline(always)]
fn transform_32<E: Eight>(bands: &[Lanes; 32], to: &mut [[Num; PAST + LANES]]) {
    let none = E::load(&[ZERO; LANES]);
    let (mut a, mut b) = ([none; 32], [none; 32]);
    let loud = scale_down(bands, &mut a);
    // Sums of two can't be too large yet.
    split(&a, &mut b);
    split(&b[..16], &mut a[..16]);
    split_odd(&b[16..], &mut a[16..]);
    clip_all(&mut a);
    dct_a(&a[..8], &mut b[..8]);
    for i in [8, 16, 24] {
        dct_b(&a[i..i + 8], &mut b[i..i + 8]);
    }
    join(&JOIN_A, &b[..16], &mut a[..16]);
    join_odd(&JOIN_B, &b[16..], &mut a[16..]);
    clip_all(&mut a);
    join(&JOIN_C, &a, &mut b);
    finish(&mut b, loud, to);
}

#[inline(always)]
fn transform_64<E: Eight>(bands: &[Lanes; 64], to: &mut [[Num; PAST + LANES]]) {
    let none = E::load(&[ZERO; LANES]);
    let (mut a, mut b) = ([none; 64], [none; 64]);
    let loud = scale_down(bands, &mut a);
    split(&a, &mut b);
    clip_all(&mut b);
    split(&b[..32], &mut a[..32]);
    split_odd(&b[32..], &mut a[32..]);
    clip_all(&mut a);
    split(&a[..16], &mut b[..16]);
    for i in [16, 32, 48] {
        split_odd(&a[i..i + 16], &mut b[i..i + 16]);
    }
    clip_all(&mut b);
    dct_a(&b[..8], &mut a[..8]);
    for i in (8..64).step_by(8) {
        dct_b(&b[i..i + 8], &mut a[i..i + 8]);
    }
    join(&JOIN_A, &a[..16], &mut b[..16]);
    for i in [16, 32, 48] {
        join_odd(&JOIN_B, &a[i..i + 16], &mut b[i..i + 16]);
    }
    clip_all(&mut b);
    join(&JOIN64_A, &b[..32], &mut a[..32]);
    join_odd(&JOIN64_B, &b[32..], &mut a[32..]);
    clip_all(&mut a);
    join(&JOIN64_C, &a, &mut b);
    finish(&mut b, loud, to);
}

by_eight! {
    make_32 = plain_32(past: &mut [[Num; PAST + LANES]; 64], perfect: [bool; 2], bands: &[Lanes; 32], to: &mut [i32])
}

#[inline(always)]
fn plain_32<E: Eight>(past: &mut [[Num; PAST + LANES]; 64], perfect: [bool; 2], bands: &[Lanes; 32], to: &mut [i32]) {
    transform_32::<E>(bands, past);
    let [last, now] = perfect.map(|p| if p { &PERFECT } else { &WINDOW });
    put::<E, 32, 21>(past, last, now, to);
}

by_eight! {
    make_64 = plain_64(past: &mut [[Num; PAST + LANES]; 64], bands: &[Lanes; 64], to: &mut [i32])
}

#[inline(always)]
fn plain_64<E: Eight>(past: &mut [[Num; PAST + LANES]; 64], bands: &[Lanes; 64], to: &mut [i32]) {
    transform_64::<E>(bands, past);
    put::<E, 64, 20>(past, &DOUBLE, &DOUBLE, to);
}

/// The sums of every second value of a row, from `from` backwards, times those of `by`.
#[inline(always)]
fn products<E: Eight, const BITS: i32>(by: &[Num; 8], row: &[Num; PAST + LANES], from: usize) -> E {
    let value = |k: usize| E::load(row[from - 2 * k..].first_chunk().unwrap());
    let mut sum = value(0).times(by[0]);
    for k in 1..8 {
        sum = value(k).times_add(by[k], sum);
    }
    E::round::<BITS>(sum)
}

/// Make the first output again with the window before in its second sum.
#[cold]
#[inline(never)]
fn change<const N: usize, const BITS: i32>(past: &[[Num; PAST + LANES]; 64], last: &Window<N>, window: &Window<N>, out: &mut [[i32; LANES]; N]) {
    let half = N / 2;
    for (i, out) in out.iter_mut().enumerate() {
        let at = if i < half { i } else { N - 1 - i };
        let first = products::<Plain, BITS>(&window[i][0], &past[at], PAST);
        let second = products::<Plain, BITS>(&last[i][1], &past[half + at], PAST - 1);
        out[0] = first.add(second).clip().whole()[0];
    }
}

/// The window, and the output in order. `last` is the window of the output before.
#[inline(always)]
fn put<E: Eight, const N: usize, const BITS: i32>(past: &mut [[Num; PAST + LANES]; 64], last: &Window<N>, window: &Window<N>, to: &mut [i32]) {
    let half = N / 2;
    let mut out = [[0i32; LANES]; N];
    for (i, (out, [now, before])) in out.iter_mut().zip(window).enumerate() {
        // The second half of the output has the transform's numbers backwards.
        let at = if i < half { i } else { N - 1 - i };
        let (first, second): (E, E) = (products::<E, BITS>(now, &past[at], PAST), products::<E, BITS>(before, &past[half + at], PAST - 1));
        *out = first.add(second).clip().whole();
    }
    if !std::ptr::eq(last, window) {
        change::<N, BITS>(past, last, window, &mut out);
    }
    for i in (0..N).step_by(8) {
        for (t, row) in turn(std::array::from_fn(|k| &out[i + k])).iter().enumerate() {
            to[t * N + i..][..8].copy_from_slice(row);
        }
    }
    for row in &mut past[..N] {
        row.copy_within(LANES.., 0);
    }
}

impl Synth {
    pub fn new() -> Self {
        Synth { past: Box::new(Past([[ZERO; PAST + LANES]; 64])), perfect: false }
    }

    pub fn reset(&mut self) {
        self.past.0 = [[ZERO; PAST + LANES]; 64];
    }

    /// Eight times 32 samples out of eight of each of 32 bands.
    pub fn make_32(&mut self, perfect: bool, bands: &[Lanes; 32], to: &mut [i32]) {
        make_32(&mut self.past.0, [self.perfect, perfect], bands, to);
        self.perfect = perfect;
    }

    /// Eight times 64 samples out of eight of each of 64 bands.
    pub fn make_64(&mut self, bands: &[Lanes; 64], to: &mut [i32]) {
        make_64(&mut self.past.0, bands, to);
    }
}

/// The LFE's filter for eight outputs at a time, by the sample they are made of.
static LFE: [[Lanes; 8]; 8] = {
    let mut to = [[[ZERO; LANES]; 8]; 8];
    let mut i = 0;
    while i < 256 {
        let v = factor(LFE_FIR[i], 23);
        let (first, last) = (i / 8, 63 - i / 8);
        to[first / 8][i % 8][first % 8] = v;
        to[last / 8][7 - i % 8][last % 8] = v;
        i += 1;
    }
    to
};

by_eight! {
    /// Make 64 samples of the LFE out of each but the first seven, which are the past.
    pub interpolate = plain_interpolate(lfe: &[i32], to: &mut [i32])
}

#[inline(always)]
fn plain_interpolate<E: Eight>(lfe: &[i32], to: &mut [i32]) {
    for (lfe, to) in lfe.windows(8).zip(to.chunks_exact_mut(64)) {
        for (to, by) in to.chunks_exact_mut(LANES).zip(&LFE) {
            let mut sum = E::load(&by[0]).times(number(lfe[7]));
            for k in 1..8 {
                sum = E::load(&by[k]).times_add(number(lfe[7 - k]), sum);
            }
            to.copy_from_slice(&E::round::<23>(sum).clip().whole());
        }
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
