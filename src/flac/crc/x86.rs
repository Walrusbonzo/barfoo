// CRC-16 by carry-less multiplication, for x86-64 processors with PCLMULQDQ. The checksum is
// that of src/libFLAC/crc.c; the method is the folding of Gopal and others, "Fast CRC
// computation for generic polynomials using PCLMULQDQ instruction" (Intel, 2009).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! CRC-16 sixty-four bytes at a time.
//!
//! The data is a polynomial over GF(2), first byte highest, and the CRC is its remainder
//! modulo P = x^16 + x^15 + x^2 + 1 after sixteen zero bits are appended. A 128-bit register
//! X stands for everything read so far, in the sense that the two are congruent modulo P.
//! Taking in the next sixteen bytes D means replacing X by X * x^128 + D, and since only the
//! remainder matters, X * x^128 may be replaced by anything congruent to it:
//!
//! ```text
//! X = H * x^64 + L          (H, L: the two halves of X)
//! X * x^128  ==  H * (x^192 mod P)  +  L * (x^128 mod P)      (mod P)
//! ```
//!
//! Each product is a 64-bit polynomial times a 16-bit one, which is one PCLMULQDQ and fits in
//! the register. Four registers run side by side, each taking every fourth block, so that the
//! multiplies overlap. At the end the registers are folded into one, and the table code turns
//! its sixteen bytes and whatever is left of the data into the CRC.

use std::arch::x86_64::*;

/// The data must be at least this long for [`crc16_update_clmul`] to be worth calling.
pub(super) const MIN_LENGTH: usize = 128;

/// x^n mod P.
const fn x_to_the(n: u32) -> i64 {
    let mut r = 1u32;
    let mut i = 0;
    while i < n {
        r <<= 1;
        if r & 0x1_0000 != 0 {
            r ^= 0x1_8005;
        }
        i += 1;
    }
    r as i64
}

/// Multipliers for moving a register 128 bits along: the upper half times the first, the
/// lower half times the second.
const FOLD_128: (i64, i64) = (x_to_the(128 + 64), x_to_the(128));
/// The same for 512 bits.
const FOLD_512: (i64, i64) = (x_to_the(512 + 64), x_to_the(512));

/// Loads sixteen bytes.
#[inline(always)]
fn load16(bytes: &[u8; 16]) -> __m128i {
    // SAFETY: `bytes` is a valid reference to 16 readable bytes, the load is unaligned, and
    // SSE2 is part of the x86-64 baseline.
    unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) }
}

/// Stores sixteen bytes.
#[inline(always)]
fn store16(bytes: &mut [u8; 16], x: __m128i) {
    // SAFETY: `bytes` is a valid exclusive reference to 16 writable bytes, the store is
    // unaligned, and SSE2 is part of the x86-64 baseline.
    unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), x) }
}

/// Continues a CRC-16 over `data`, giving what the table code gives.
#[target_feature(enable = "pclmulqdq,ssse3")]
pub(super) fn crc16_update_clmul(crc: u16, data: &[u8]) -> u16 {
    let scalar = super::crc16_update_portable;
    let (blocks, tail) = data.as_chunks::<16>();
    let (fours, singles) = blocks.as_chunks::<4>();
    let Some((first, fours)) = fours.split_first() else {
        return scalar(crc, data);
    };
    // The first byte of the data is the highest in the polynomial; the processor's 128-bit
    // integers have their first byte lowest. Reversing the bytes of each block makes bit n of
    // the register the coefficient of x^n.
    let reverse = _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    let load = |block: &[u8; 16]| _mm_shuffle_epi8(load16(block), reverse);
    let fold = |x: __m128i, by: __m128i, next: __m128i| {
        let upper = _mm_clmulepi64_si128::<0x11>(x, by);
        let lower = _mm_clmulepi64_si128::<0x00>(x, by);
        _mm_xor_si128(_mm_xor_si128(upper, lower), next)
    };

    // A CRC so far is the same as its sixteen bits added to the first sixteen of the data.
    let mut x0 = _mm_xor_si128(load(&first[0]), _mm_set_epi64x(i64::from(crc) << 48, 0));
    let mut x1 = load(&first[1]);
    let mut x2 = load(&first[2]);
    let mut x3 = load(&first[3]);
    let by_512 = _mm_set_epi64x(FOLD_512.0, FOLD_512.1);
    for four in fours {
        x0 = fold(x0, by_512, load(&four[0]));
        x1 = fold(x1, by_512, load(&four[1]));
        x2 = fold(x2, by_512, load(&four[2]));
        x3 = fold(x3, by_512, load(&four[3]));
    }
    let by_128 = _mm_set_epi64x(FOLD_128.0, FOLD_128.1);
    let mut x = fold(x0, by_128, x1);
    x = fold(x, by_128, x2);
    x = fold(x, by_128, x3);
    for block in singles {
        x = fold(x, by_128, load(block));
    }
    // The register is congruent to all the blocks: its bytes, in data order, have the CRC
    // that the blocks have.
    let mut register = [0u8; 16];
    store16(&mut register, _mm_shuffle_epi8(x, reverse));
    scalar(scalar(0, &register), tail)
}
