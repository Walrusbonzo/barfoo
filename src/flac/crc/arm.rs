// CRC-16 by carry-less multiplication, for ARM processors with PMULL. The checksum is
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
//! Each product is a 64-bit polynomial times a 16-bit one, which is one PMULL and fits in
//! the register. Four registers run side by side, each taking every fourth block, so that the
//! multiplies overlap. At the end the registers are folded into one, and the table code turns
//! its sixteen bytes and whatever is left of the data into the CRC.

use std::arch::aarch64::*;

/// The data must be at least this long for [`crc16_update_pmull`] to be worth calling.
pub(super) const MIN_LENGTH: usize = 128;

/// x^n mod P.
const fn x_to_the(n: u32) -> u64 {
    let mut r = 1u32;
    let mut i = 0;
    while i < n {
        r <<= 1;
        if r & 0x1_0000 != 0 {
            r ^= 0x1_8005;
        }
        i += 1;
    }
    r as u64
}

/// Multipliers for moving a register 128 bits along: the upper half times the first, the
/// lower half times the second.
const FOLD_128: (u64, u64) = (x_to_the(128 + 64), x_to_the(128));
/// The same for 512 bits.
const FOLD_512: (u64, u64) = (x_to_the(512 + 64), x_to_the(512));

/// Loads sixteen bytes with the first of them highest, so that bit n of the register is the
/// coefficient of x^n.
#[inline(always)]
fn load(bytes: &[u8; 16]) -> uint64x2_t {
    // SAFETY: `bytes` is a valid reference to 16 readable bytes, the load needs no alignment,
    // and every 64-bit ARM processor this is compiled for has NEON.
    unsafe {
        let halves = vreinterpretq_u64_u8(vrev64q_u8(vld1q_u8(bytes.as_ptr())));
        vextq_u64::<1>(halves, halves)
    }
}

/// Continues a CRC-16 over `data`, giving what the table code gives.
#[target_feature(enable = "aes")]
pub(super) fn crc16_update_pmull(crc: u16, data: &[u8]) -> u16 {
    let scalar = super::crc16_update_portable;
    let (blocks, tail) = data.as_chunks::<16>();
    let (fours, singles) = blocks.as_chunks::<4>();
    let Some((first, fours)) = fours.split_first() else {
        return scalar(crc, data);
    };
    let fold = |x: uint64x2_t, (upper, lower): (u64, u64), next: uint64x2_t| {
        let by = vcombine_u64(vcreate_u64(lower), vcreate_u64(upper));
        let upper = vreinterpretq_u64_p128(vmull_high_p64(vreinterpretq_p64_u64(x), vreinterpretq_p64_u64(by)));
        let lower = vreinterpretq_u64_p128(vmull_p64(vgetq_lane_u64::<0>(x), lower));
        veorq_u64(veorq_u64(upper, lower), next)
    };

    // A CRC so far is the same as its sixteen bits added to the first sixteen of the data.
    let mut x0 = veorq_u64(load(&first[0]), vcombine_u64(vcreate_u64(0), vcreate_u64(u64::from(crc) << 48)));
    let mut x1 = load(&first[1]);
    let mut x2 = load(&first[2]);
    let mut x3 = load(&first[3]);
    for four in fours {
        x0 = fold(x0, FOLD_512, load(&four[0]));
        x1 = fold(x1, FOLD_512, load(&four[1]));
        x2 = fold(x2, FOLD_512, load(&four[2]));
        x3 = fold(x3, FOLD_512, load(&four[3]));
    }
    let mut x = fold(x0, FOLD_128, x1);
    x = fold(x, FOLD_128, x2);
    x = fold(x, FOLD_128, x3);
    for block in singles {
        x = fold(x, FOLD_128, load(block));
    }
    // The register is congruent to all the blocks: its bytes, in data order, have the CRC
    // that the blocks have.
    let register = (u128::from(vgetq_lane_u64::<1>(x)) << 64 | u128::from(vgetq_lane_u64::<0>(x))).to_be_bytes();
    scalar(scalar(0, &register), tail)
}
