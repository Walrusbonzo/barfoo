// CRC-16 by carry-less multiplication, for 32-bit programs on ARM processors with the cryptography
// instructions. The checksum is that of src/libFLAC/crc.c; the method is explained in arm.rs.
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! `arm` in assembly for 32-bit ARM.

/// The data must be at least this long for [`crc16_update_pmull`] to be worth calling.
pub(super) const MIN_LENGTH: usize = 128;

/// Whether the processor multiplies without carries, 64 bits by 64.
pub(super) fn usable() -> bool {
    static USABLE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        extern "C" {
            fn getauxval(kind: std::ffi::c_ulong) -> std::ffi::c_ulong;
        }
        const AT_HWCAP2: std::ffi::c_ulong = 26;
        const HWCAP2_PMULL: std::ffi::c_ulong = 1 << 1;
        // SAFETY: it only looks it up.
        unsafe { getauxval(AT_HWCAP2) & HWCAP2_PMULL != 0 }
    });
    *USABLE
}

/// x^n modulo the checksum's polynomial.
const fn x_to_the(n: u32) -> u64 {
    let (mut r, mut i) = (1u32, 0);
    while i < n {
        r <<= 1;
        if r & 0x1_0000 != 0 {
            r ^= 0x1_8005;
        }
        i += 1;
    }
    r as u64
}
/// What moves a register along: its lower half's and its upper half's multiplier, for 512 bits and for 128.
static BY: [u64; 4] = [x_to_the(512), x_to_the(512 + 64), x_to_the(128), x_to_the(128 + 64)];

extern "C" {
    /// Folds `fours` times 64 bytes, not none, into the last 16, whose checksum is that of all, with `crc`
    /// before them.
    fn barfoo_crc16_fold(data: *const u8, fours: usize, crc: u32, by: *const u64, to: *mut u8);
}

/// Continues a CRC-16 over `data`, giving what the table code gives.
///
/// # Safety
/// `usable()`.
pub(super) unsafe fn crc16_update_pmull(crc: u16, data: &[u8]) -> u16 {
    let (fours, tail) = data.as_chunks::<64>();
    if fours.is_empty() {
        return super::crc16_update_portable(crc, data);
    }
    let mut last = [0; 16];
    barfoo_crc16_fold(data.as_ptr(), fours.len(), (crc as u32) << 16, BY.as_ptr(), last.as_mut_ptr());
    super::crc16_update_portable(super::crc16_update_portable(0, &last), tail)
}

std::arch::global_asm!(
    ".pushsection .text.barfoo_crc16, \"ax\", %progbits",
    ".syntax unified",
    ".arch armv8-a",
    ".fpu crypto-neon-fp-armv8",
    ".arm",
    // Sixteen bytes with the first one highest.
    ".macro barfoo_crc_load q, low, high",
    "vld1.8 {{\\low, \\high}}, [r0]!",
    "vrev64.8 \\q, \\q",
    "vswp \\low, \\high",
    ".endm",
    // Both halves of `q`, moved along, to q12 and q13.
    ".macro barfoo_crc_move low, high, by_low, by_high",
    "vmull.p64 q12, \\low, \\by_low",
    "vmull.p64 q13, \\high, \\by_high",
    ".endm",
    ".macro barfoo_crc_step q, low, high",
    "vld1.8 {{d28, d29}}, [r0]!",
    "barfoo_crc_move \\low, \\high, d16, d17",
    "vrev64.8 q14, q14",
    "veor q12, q12, q13",
    "vext.8 q14, q14, q14, #8",
    "veor \\q, q12, q14",
    ".endm",
    ".p2align 5",
    ".globl barfoo_crc16_fold",
    ".hidden barfoo_crc16_fold",
    ".type barfoo_crc16_fold, %function",
    "barfoo_crc16_fold:",
    "ldr r12, [sp]",
    "vld1.64 {{d16-d19}}, [r3]",
    "barfoo_crc_load q0, d0, d1",
    "barfoo_crc_load q1, d2, d3",
    "barfoo_crc_load q2, d4, d5",
    "barfoo_crc_load q3, d6, d7",
    // The checksum so far is the same as its sixteen bits added to the first of the data.
    "vmov.i32 d20, #0",
    "vmov.32 d20[1], r2",
    "veor d1, d1, d20",
    "2:",
    "subs r1, r1, #1",
    "beq 3f",
    "barfoo_crc_step q0, d0, d1",
    "barfoo_crc_step q1, d2, d3",
    "barfoo_crc_step q2, d4, d5",
    "barfoo_crc_step q3, d6, d7",
    "b 2b",
    "3:",
    "barfoo_crc_move d0, d1, d18, d19",
    "veor q1, q1, q12",
    "veor q1, q1, q13",
    "barfoo_crc_move d2, d3, d18, d19",
    "veor q2, q2, q12",
    "veor q2, q2, q13",
    "barfoo_crc_move d4, d5, d18, d19",
    "veor q3, q3, q12",
    "veor q3, q3, q13",
    "vswp d6, d7",
    "vrev64.8 q3, q3",
    "vst1.8 {{d6, d7}}, [r12]",
    "bx lr",
    ".size barfoo_crc16_fold, . - barfoo_crc16_fold",
    ".purgem barfoo_crc_load",
    ".purgem barfoo_crc_move",
    ".purgem barfoo_crc_step",
    ".arch armv7-a",
    ".fpu neon",
    ".popsection",
);
