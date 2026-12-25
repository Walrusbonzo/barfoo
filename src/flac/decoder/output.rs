// Ported from libFLAC (undo_channel_coding and the bounds check of read_frame_ in
// src/libFLAC/stream_decoder.c; the sample packing follows FLAC__MD5Accumulate in
// src/libFLAC/md5.c, which is in the public domain).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The last stage of decoding a frame: undoing stereo decorrelation, checking that the samples
//! fit the frame's sample size, and laying the channels out for the caller.
//!
//! The loops here are plain element-wise passes over equal-length slices, written so that the
//! compiler vectorises them.

use super::frame::Assignment;

/// The range check on many samples at once. A sample fits in `bits` bits exactly when adding
/// half the range to it gives a number below 2^bits, so the sum of sample and bias has no bit
/// set at or above `bits`; or-ing those sums together tests all the samples in one go.
#[derive(Clone, Copy)]
struct RangeCheck {
    bias: i32,
    bits: u32,
}

impl RangeCheck {
    #[inline(always)]
    fn new(bits: u32) -> RangeCheck {
        let bits = bits.clamp(1, 32);
        RangeCheck { bias: (1u32 << (bits - 1)) as i32, bits }
    }

    /// What a sample contributes to the or.
    #[inline(always)]
    fn mark(self, sample: i32) -> u32 {
        sample.wrapping_add(self.bias) as u32
    }

    /// True if every sample marked into `marks` fits.
    #[inline(always)]
    fn fits(self, marks: u32) -> bool {
        self.bits >= 32 || marks >> self.bits == 0
    }
}

/// Left and right from the two coded channels of a stereo frame with 32-bit arithmetic.
#[inline(always)]
fn undo_narrow(assignment: Assignment, a: i32, b: i32) -> (i32, i32) {
    match assignment {
        Assignment::Independent => (a, b),
        Assignment::LeftSide => (a, a.wrapping_sub(b)),
        Assignment::RightSide => (a.wrapping_add(b), b),
        Assignment::MidSide => {
            let mid = ((a as u32) << 1) as i32 | (b & 1);
            (mid.wrapping_add(b) >> 1, mid.wrapping_sub(b) >> 1)
        }
    }
}

/// The same when the side channel has 33 bits: `other` is the channel that is not the side.
#[inline(always)]
fn undo_wide(assignment: Assignment, other: i32, side: i64) -> (i32, i32) {
    let other = i64::from(other);
    match assignment {
        Assignment::Independent => (other as i32, other as i32),
        Assignment::LeftSide => (other as i32, other.wrapping_sub(side) as i32),
        Assignment::RightSide => (other.wrapping_add(side) as i32, other as i32),
        Assignment::MidSide => {
            let mid = ((other as u64) << 1) as i64 | (side & 1);
            ((mid.wrapping_add(side) >> 1) as i32, (mid.wrapping_sub(side) >> 1) as i32)
        }
    }
}

/// Undoes the stereo decorrelation of a frame in place and checks every sample against the
/// frame's sample size. `planes` holds the channels one after another, `blocksize` samples
/// each; `wide` holds the side channel when it has 33 bits. Returns false if a sample is out of
/// range (libFLAC then drops the frame).
pub(super) fn finish_planar(
    planes: &mut [i32],
    blocksize: usize,
    assignment: Assignment,
    wide: Option<&[i64]>,
    bits: u32,
) -> bool {
    if assignment != Assignment::Independent {
        let Some((first, second)) = planes.split_at_mut_checked(blocksize) else { return false };
        let Some(second) = second.get_mut(..blocksize) else { return false };
        match wide {
            None => {
                #[inline(always)]
                fn pass(assignment: Assignment, first: &mut [i32], second: &mut [i32]) {
                    for (a, b) in first.iter_mut().zip(second.iter_mut()) {
                        (*a, *b) = undo_narrow(assignment, *a, *b);
                    }
                }
                // One loop per assignment, so that each is a straight vectorisable pass.
                match assignment {
                    Assignment::LeftSide => pass(Assignment::LeftSide, first, second),
                    Assignment::RightSide => pass(Assignment::RightSide, first, second),
                    _ => pass(Assignment::MidSide, first, second),
                }
            }
            Some(wide) => {
                // The channel that is not the side: channel 1 for right-side, else channel 0.
                for ((a, b), &side) in first.iter_mut().zip(second.iter_mut()).zip(wide) {
                    let other = if assignment == Assignment::RightSide { *b } else { *a };
                    (*a, *b) = undo_wide(assignment, other, side);
                }
            }
        }
    }
    let check = RangeCheck::new(bits);
    let mut marks = 0u32;
    for &sample in planes.iter() {
        marks |= check.mark(sample);
    }
    check.fits(marks)
}

/// Appends a stereo frame to `out` as interleaved samples, undoing the decorrelation, shifting
/// each sample left by `shift` and checking the range, all in one pass over the two channels.
/// Returns false, leaving `out` as it was, if a sample is out of range.
pub(super) fn finish_stereo_interleaved(
    out: &mut Vec<i32>,
    first: &[i32],
    second: &[i32],
    assignment: Assignment,
    bits: u32,
    shift: u32,
    portable: bool,
) -> bool {
    let start = out.len();
    let count = first.len().min(second.len());
    out.resize(start + 2 * count, 0);
    let pairs = &mut out[start..];
    // (The label has no use where there is only one copy of the pass.)
    #[allow(unused_labels)]
    let fits = 'pass: {
        #[cfg(target_arch = "x86_64")]
        {
            if !portable && std::is_x86_feature_detected!("avx2") {
                // SAFETY: `stereo_pass_avx2` is ordinary safe code compiled with AVX2 enabled,
                // and the check just made says that this processor has it.
                break 'pass unsafe { stereo_pass_avx2(pairs, first, second, assignment, bits, shift) };
            }
        }
        let _ = portable;
        stereo_pass(pairs, first, second, assignment, bits, shift)
    };
    if !fits {
        out.truncate(start);
    }
    fits
}

/// The pass of [`finish_stereo_interleaved`] compiled for processors with AVX2: the same
/// source, eight samples at a time instead of four.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn stereo_pass_avx2(
    pairs: &mut [i32],
    first: &[i32],
    second: &[i32],
    assignment: Assignment,
    bits: u32,
    shift: u32,
) -> bool {
    stereo_pass(pairs, first, second, assignment, bits, shift)
}

#[inline(always)]
fn stereo_pass(
    pairs: &mut [i32],
    first: &[i32],
    second: &[i32],
    assignment: Assignment,
    bits: u32,
    shift: u32,
) -> bool {
    #[inline(always)]
    fn pass(
        assignment: Assignment,
        pairs: &mut [i32],
        first: &[i32],
        second: &[i32],
        check: RangeCheck,
        shift: u32,
    ) -> u32 {
        let mut marks = 0u32;
        for ((pair, &a), &b) in pairs.chunks_exact_mut(2).zip(first).zip(second) {
            let (left, right) = undo_narrow(assignment, a, b);
            marks |= check.mark(left) | check.mark(right);
            pair[0] = left << shift;
            pair[1] = right << shift;
        }
        marks
    }
    let shift = shift & 31;
    let check = RangeCheck::new(bits);
    // One loop per assignment, so that each is a straight vectorisable pass.
    let marks = match assignment {
        Assignment::Independent => pass(Assignment::Independent, pairs, first, second, check, shift),
        Assignment::LeftSide => pass(Assignment::LeftSide, pairs, first, second, check, shift),
        Assignment::RightSide => pass(Assignment::RightSide, pairs, first, second, check, shift),
        Assignment::MidSide => pass(Assignment::MidSide, pairs, first, second, check, shift),
    };
    check.fits(marks)
}

/// Appends channels that are already final to `out` as interleaved samples, each shifted left
/// by `shift`. Every plane has the same length.
pub(super) fn interleave(out: &mut Vec<i32>, planes: &[&[i32]], shift: u32) {
    let shift = shift & 31;
    let start = out.len();
    match planes {
        [] => {}
        [mono] => out.extend(mono.iter().map(|&s| s << shift)),
        [left, right] => {
            let count = left.len().min(right.len());
            out.resize(start + 2 * count, 0);
            for ((pair, &l), &r) in out[start..].chunks_exact_mut(2).zip(*left).zip(*right) {
                pair[0] = l << shift;
                pair[1] = r << shift;
            }
        }
        _ => {
            let channels = planes.len();
            let count = planes.iter().map(|p| p.len()).min().unwrap_or(0);
            out.resize(start + channels * count, 0);
            #[cfg(target_arch = "x86_64")]
            let whole = if channels <= 8 && std::is_x86_feature_detected!("avx2") {
                // SAFETY: the processor has AVX2.
                unsafe { by_eights(&mut out[start..], planes, count, shift) }
            } else {
                0
            };
            #[cfg(target_arch = "x86_64")]
            let (planes, start) = (&planes.iter().map(|p| &p[whole..count]).collect::<Vec<_>>()[..], start + channels * whole);
            #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
            let (planes, start) = (&by_pairs(&mut out[start..], planes, count, shift)[..], start + channels * (count / 4 * 4));
            for (channel, plane) in planes.iter().enumerate() {
                // There may be nothing left, and then no place for the channels beyond the first.
                for (slot, &s) in out.iter_mut().skip(start + channel).step_by(channels).zip(*plane) {
                    *slot = s << shift;
                }
            }
        }
    }
}

/// `interleave` for eight rows at a time and up to eight channels. Gives how many rows are done: not the last few, as
/// all of a row's eight places are written, the next row then going over those that are no channel's.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn by_eights(out: &mut [i32], planes: &[&[i32]], count: usize, shift: u32) -> usize {
    use std::arch::x86_64::*;
    let n = planes.len();
    assert!((1..=8).contains(&n) && out.len() >= n * count && planes.iter().all(|p| p.len() >= count));
    let silence = [0i32; 8];
    let by = _mm_cvtsi32_si128(shift as i32);
    let mut at = 0;
    while at + 8 <= count && (at + 7) * n + 8 <= out.len() {
        // SAFETY: rows `at` to `at + 7` are within the planes, and the last one's eight places within `out`.
        unsafe {
            // Channel `$c`'s first four samples and channel `$c + 4`'s, or from `$from` on.
            macro_rules! load {
                ($c:literal, $from:literal) => {{
                    let of = |c: usize| if c < n { planes.get_unchecked(c).as_ptr().add(at + $from) } else { silence.as_ptr() };
                    let low = _mm256_castsi128_si256(_mm_loadu_si128(of($c).cast()));
                    _mm256_sll_epi32(_mm256_inserti128_si256::<1>(low, _mm_loadu_si128(of($c + 4).cast())), by)
                }};
            }
            macro_rules! rows {
                ($from:literal) => {{
                    let (a, b, c, d) = (load!(0, $from), load!(1, $from), load!(2, $from), load!(3, $from));
                    let (e, f) = (_mm256_unpacklo_epi32(a, b), _mm256_unpackhi_epi32(a, b));
                    let (g, h) = (_mm256_unpacklo_epi32(c, d), _mm256_unpackhi_epi32(c, d));
                    let to = out.as_mut_ptr().add((at + $from) * n);
                    _mm256_storeu_si256(to.cast(), _mm256_unpacklo_epi64(e, g));
                    _mm256_storeu_si256(to.add(n).cast(), _mm256_unpackhi_epi64(e, g));
                    _mm256_storeu_si256(to.add(2 * n).cast(), _mm256_unpacklo_epi64(f, h));
                    _mm256_storeu_si256(to.add(3 * n).cast(), _mm256_unpackhi_epi64(f, h));
                }};
            }
            rows!(0);
            rows!(4);
        }
        at += 8;
    }
    at
}

/// `interleave` for four rows at a time and two channels together, or one that is left over. Gives what is
/// left of the planes.
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
fn by_pairs<'a>(out: &mut [i32], planes: &[&'a [i32]], count: usize, shift: u32) -> Vec<&'a [i32]> {
    use super::super::neon::*;
    let (n, whole) = (planes.len(), count / 4 * 4);
    assert!(out.len() >= n * count && planes.iter().all(|p| p.len() >= whole));
    // SAFETY: NEON is always there. Rows `at` to `at + 3` are within the planes and `out`, as is each row's
    // pair of channels.
    unsafe {
        let by = vdupq_n_s32(shift as i32);
        for (c, pair) in planes.chunks(2).enumerate() {
            let out = out.as_mut_ptr().add(2 * c);
            for at in (0..whole).step_by(4) {
                let to = out.add(at * n);
                let a = vshlq_s32(vld1q_s32(pair[0].as_ptr().add(at)), by);
                if let [_, second] = pair {
                    let b = vshlq_s32(vld1q_s32(second.as_ptr().add(at)), by);
                    let (e, f) = (vzip1q_s32(a, b), vzip2q_s32(a, b));
                    vst1_s32(to, vget_low_s32(e));
                    vst1_s32(to.add(n), vget_high_s32(e));
                    vst1_s32(to.add(2 * n), vget_low_s32(f));
                    vst1_s32(to.add(3 * n), vget_high_s32(f));
                } else {
                    vst1q_lane_s32::<0>(to, a);
                    vst1q_lane_s32::<1>(to.add(n), a);
                    vst1q_lane_s32::<2>(to.add(2 * n), a);
                    vst1q_lane_s32::<3>(to.add(3 * n), a);
                }
            }
        }
    }
    planes.iter().map(|p| &p[whole..]).collect()
}

/// Writes the samples of a block as the bytes the stream's MD5 is computed over: interleaved,
/// little-endian, `bytes_per_sample` (1 to 4) bytes each.
pub(super) fn pack_for_md5(packed: &mut Vec<u8>, planes: &[&[i32]], bytes_per_sample: usize) {
    #[inline(always)]
    fn pack<const B: usize>(packed: &mut [u8], planes: &[&[i32]]) {
        match planes {
            [mono] => {
                for (bytes, &s) in packed.chunks_exact_mut(B).zip(*mono) {
                    bytes.copy_from_slice(&s.to_le_bytes()[..B]);
                }
            }
            [left, right] => {
                for ((bytes, &l), &r) in packed.chunks_exact_mut(2 * B).zip(*left).zip(*right) {
                    bytes[..B].copy_from_slice(&l.to_le_bytes()[..B]);
                    bytes[B..].copy_from_slice(&r.to_le_bytes()[..B]);
                }
            }
            _ => {
                let stride = planes.len() * B;
                for (channel, plane) in planes.iter().enumerate() {
                    for (bytes, &s) in packed[channel * B..].chunks_mut(stride).zip(*plane) {
                        bytes[..B].copy_from_slice(&s.to_le_bytes()[..B]);
                    }
                }
            }
        }
    }
    let count = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    packed.clear();
    packed.resize(count * planes.len() * bytes_per_sample, 0);
    match bytes_per_sample {
        1 => pack::<1>(packed, planes),
        2 => pack::<2>(packed, planes),
        3 => pack::<3>(packed, planes),
        _ => pack::<4>(packed, planes),
    }
}

/// The same from samples that are already interleaved, and shifted left by `shift`.
pub(super) fn pack_interleaved_for_md5(packed: &mut Vec<u8>, samples: &[i32], bytes_per_sample: usize, shift: u32) {
    #[inline(always)]
    fn pack<const B: usize>(packed: &mut [u8], samples: &[i32], shift: u32) {
        for (bytes, &s) in packed.chunks_exact_mut(B).zip(samples) {
            bytes.copy_from_slice(&(s >> shift).to_le_bytes()[..B]);
        }
    }
    let shift = shift & 31;
    packed.clear();
    packed.resize(samples.len() * bytes_per_sample, 0);
    match bytes_per_sample {
        1 => pack::<1>(packed, samples, shift),
        2 => pack::<2>(packed, samples, shift),
        3 => pack::<3>(packed, samples, shift),
        _ => pack::<4>(packed, samples, shift),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);

    impl Lcg {
        fn signed(&mut self, bits: u32) -> i64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 as i64) >> (64 - bits)
        }
    }

    /// Codes a stereo pair the way an encoder does.
    fn code(assignment: Assignment, left: i64, right: i64) -> (i64, i64) {
        match assignment {
            Assignment::Independent => (left, right),
            Assignment::LeftSide => (left, left - right),
            Assignment::RightSide => (left - right, right),
            Assignment::MidSide => ((left + right) >> 1, left - right),
        }
    }

    const ALL: [Assignment; 4] =
        [Assignment::Independent, Assignment::LeftSide, Assignment::RightSide, Assignment::MidSide];

    /// Every number of channels, and lengths that vectors fit or don't.
    #[test]
    fn channels_side_by_side() {
        for channels in 1..=8usize {
            for count in 0..20usize {
                let planes: Vec<Vec<i32>> = (0..channels).map(|c| (0..count).map(|i| (100 * c + i) as i32 - 350).collect()).collect();
                let planes: Vec<&[i32]> = planes.iter().map(|p| &p[..]).collect();
                let mut out = vec![7; 3];
                interleave(&mut out, &planes, 8);
                assert_eq!(out[..3], [7; 3]);
                let want: Vec<i32> = (0..count * channels).map(|i| planes[i % channels][i / channels] << 8).collect();
                assert_eq!(out[3..], want[..], "{channels} channels, {count} samples");
            }
        }
    }

    #[test]
    fn stereo_round_trips_at_every_width() {
        let mut rng = Lcg(5);
        for bits in [4u32, 8, 16, 24, 31, 32] {
            for assignment in ALL {
                let n = 257;
                let mut left: Vec<i64> = (0..n).map(|_| rng.signed(bits)).collect();
                let mut right: Vec<i64> = (0..n).map(|_| rng.signed(bits)).collect();
                // The extremes in every combination.
                let (lo, hi) = (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1);
                left[..4].copy_from_slice(&[lo, lo, hi, hi]);
                right[..4].copy_from_slice(&[lo, hi, lo, hi]);
                let coded: Vec<(i64, i64)> =
                    left.iter().zip(&right).map(|(&l, &r)| code(assignment, l, r)).collect();
                let want_left: Vec<i32> = left.iter().map(|&v| v as i32).collect();
                let want_right: Vec<i32> = right.iter().map(|&v| v as i32).collect();

                // The side channel of 32-bit audio needs 33 bits and travels in the wide buffer.
                let side_first = assignment == Assignment::RightSide;
                let needs_wide = bits == 32 && assignment != Assignment::Independent;
                let wide: Vec<i64> = coded.iter().map(|&(a, b)| if side_first { a } else { b }).collect();
                let mut planes: Vec<i32> =
                    coded.iter().map(|c| c.0 as i32).chain(coded.iter().map(|c| c.1 as i32)).collect();
                if needs_wide {
                    // Whatever is in the side channel's own plane must not matter.
                    let junk = if side_first { 0..n } else { n..2 * n };
                    planes[junk].fill(0x5a5a5a5a);
                }

                if !needs_wide {
                    let mut out = vec![7, 8];
                    let shift = 32 - bits;
                    assert!(finish_stereo_interleaved(&mut out, &planes[..n], &planes[n..], assignment, bits, shift, bits % 16 == 0));
                    assert_eq!(&out[..2], &[7, 8]);
                    for (i, pair) in out[2..].chunks_exact(2).enumerate() {
                        assert_eq!(pair, [want_left[i] << shift, want_right[i] << shift], "{assignment:?} {bits}");
                    }
                }

                assert!(finish_planar(&mut planes, n, assignment, needs_wide.then_some(&wide[..]), bits));
                assert_eq!(&planes[..n], &want_left[..], "{assignment:?}, {bits} bits");
                assert_eq!(&planes[n..], &want_right[..], "{assignment:?}, {bits} bits");
            }
        }
    }

    #[test]
    fn out_of_range_samples_are_caught() {
        for bits in [4u32, 16, 24] {
            let limit = 1i32 << (bits - 1);
            for (value, fits) in [(limit - 1, true), (-limit, true), (limit, false), (-limit - 1, false)] {
                let mut planes = vec![0i32; 64];
                planes[37] = value;
                assert_eq!(finish_planar(&mut planes, 32, Assignment::Independent, None, bits), fits);
                let mut out = vec![1];
                let ok = finish_stereo_interleaved(
                    &mut out,
                    &planes[..32],
                    &planes[32..],
                    Assignment::Independent,
                    bits,
                    0,
                    value > 0,
                );
                assert_eq!(ok, fits);
                assert_eq!(out.len(), if fits { 65 } else { 1 });
            }
        }
        // Left-side whose difference overflows the sample size.
        let mut planes = vec![100, -30000, 0, 30000];
        assert!(!finish_planar(&mut planes, 2, Assignment::LeftSide, None, 16));
    }

    #[test]
    fn interleaving_and_packing() {
        let a = [1, -2, 3];
        let b = [10, 20, -30];
        let c = [100, 200, 300];
        let mut out = Vec::new();
        interleave(&mut out, &[&a[..]], 4);
        assert_eq!(out, [16, -32, 48]);
        out.clear();
        interleave(&mut out, &[&a[..], &b[..]], 0);
        assert_eq!(out, [1, 10, -2, 20, 3, -30]);
        out.clear();
        interleave(&mut out, &[&a[..], &b[..], &c[..]], 1);
        assert_eq!(out, [2, 20, 200, -4, 40, 400, 6, -60, 600]);

        let mut packed = Vec::new();
        for bytes in 1..=4usize {
            for planes in [&[&a[..]][..], &[&a[..], &b[..]][..], &[&a[..], &b[..], &c[..]][..]] {
                pack_for_md5(&mut packed, planes, bytes);
                let mut want = Vec::new();
                for i in 0..3 {
                    for plane in planes {
                        want.extend_from_slice(&plane[i].to_le_bytes()[..bytes]);
                    }
                }
                assert_eq!(packed, want, "{bytes} bytes, {} channels", planes.len());
            }
            // Interleaved input, as delivered left-justified.
            for shift in [0, 8, 13] {
                let samples: Vec<i32> = a.iter().chain(&b).map(|&s| s << shift).collect();
                let mut want = Vec::new();
                for s in a.iter().chain(&b) {
                    want.extend_from_slice(&s.to_le_bytes()[..bytes]);
                }
                pack_interleaved_for_md5(&mut packed, &samples, bytes, shift);
                assert_eq!(packed, want, "{bytes} bytes, shift {shift}");
            }
        }
    }
}
