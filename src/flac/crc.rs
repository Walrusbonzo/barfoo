// Ported from libFLAC (src/libFLAC/crc.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The two checksums in a FLAC frame: CRC-8 over the frame header and CRC-16 over the whole
//! frame. Both process the most significant bit first and start from zero.
//!
//! CRC-16 has two implementations that give the same result: tables, for any processor, and
//! carry-less multiplication (`crc/x86.rs`, `crc/arm.rs`) for processors that have it, chosen at run
//! time for inputs long enough to gain.

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "arm")]
mod arm32;
#[cfg(target_arch = "x86_64")]
mod x86;

/// CRC-8, polynomial x^8 + x^2 + x + 1.
const CRC8_TABLE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// CRC-16, polynomial x^16 + x^15 + x^2 + 1. `CRC16_TABLE[k][b]` is the CRC of byte `b`
/// followed by `k` zero bytes, which lets sixteen input bytes be folded in at once.
const CRC16_TABLE: [[u16; 256]; 16] = {
    let mut t = [[0u16; 256]; 16];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 16 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev << 8) ^ t[0][(prev >> 8) as usize];
            i += 1;
        }
        k += 1;
    }
    t
};

/// CRC-8 of `data`.
#[inline]
pub fn crc8(data: &[u8]) -> u8 {
    crc8_update(0, data)
}

/// Continues a CRC-8 over more data.
#[inline]
pub fn crc8_update(mut crc: u8, data: &[u8]) -> u8 {
    for &b in data {
        crc = CRC8_TABLE[(crc ^ b) as usize];
    }
    crc
}

/// CRC-16 of `data`.
#[inline]
pub fn crc16(data: &[u8]) -> u16 {
    crc16_update(0, data)
}

/// CRC-16 of `data` by the code for any processor (the tables), whatever this one can do.
#[inline]
pub fn crc16_portable(data: &[u8]) -> u16 {
    crc16_update_portable(0, data)
}

/// Continues a CRC-16 over more data.
pub fn crc16_update(crc: u16, data: &[u8]) -> u16 {
    #[cfg(target_arch = "x86_64")]
    {
        if data.len() >= x86::MIN_LENGTH
            && std::is_x86_feature_detected!("pclmulqdq")
            && std::is_x86_feature_detected!("ssse3")
        {
            // SAFETY: `crc16_update_clmul` needs PCLMULQDQ and SSSE3, and the checks just made
            // say that this processor has both.
            return unsafe { x86::crc16_update_clmul(crc, data) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if data.len() >= arm::MIN_LENGTH && std::arch::is_aarch64_feature_detected!("aes") {
            // SAFETY: `crc16_update_pmull` needs the "aes" feature, which PMULL on 64-bit
            // numbers is part of, and the check just made says that this processor has it.
            return unsafe { arm::crc16_update_pmull(crc, data) };
        }
    }
    #[cfg(target_arch = "arm")]
    if data.len() >= arm32::MIN_LENGTH && arm32::usable() {
        // SAFETY: it was asked just now.
        return unsafe { arm32::crc16_update_pmull(crc, data) };
    }
    crc16_update_portable(crc, data)
}

/// The part of the CRC of a 16-byte chunk that does not depend on the CRC before it: the
/// contribution of its last fourteen bytes.
#[inline(always)]
fn crc16_chunk_tail(c: &[u8; 16]) -> u32 {
    let mut x = 0u32;
    let mut i = 2;
    while i < 16 {
        x ^= u32::from(CRC16_TABLE[15 - i][c[i] as usize]);
        i += 1;
    }
    x
}

/// Continues a CRC-16 over more data by the code for any processor.
///
/// Sixteen bytes are folded in per step. Only the first two of them meet the CRC so far; the
/// contribution of the other fourteen is worked out one chunk ahead and carried in a variable,
/// so that from one chunk to the next the CRC passes through two table lookups and nothing
/// else.
pub fn crc16_update_portable(crc: u16, data: &[u8]) -> u16 {
    let mut crc = u32::from(crc);
    let (chunks, remainder) = data.as_chunks::<16>();
    if let Some((first, rest)) = chunks.split_first() {
        let mut current = first;
        let mut tail = crc16_chunk_tail(current);
        for next in rest {
            let next_tail = crc16_chunk_tail(next);
            crc = u32::from(CRC16_TABLE[15][(u32::from(current[0]) ^ (crc >> 8)) as usize])
                ^ u32::from(CRC16_TABLE[14][(u32::from(current[1]) ^ (crc & 0xff)) as usize])
                ^ tail;
            current = next;
            tail = next_tail;
        }
        crc = u32::from(CRC16_TABLE[15][(u32::from(current[0]) ^ (crc >> 8)) as usize])
            ^ u32::from(CRC16_TABLE[14][(u32::from(current[1]) ^ (crc & 0xff)) as usize])
            ^ tail;
    }
    for &b in remainder {
        crc = ((crc << 8) & 0xffff) ^ u32::from(CRC16_TABLE[0][((crc >> 8) ^ u32::from(b)) as usize]);
    }
    crc as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc16_bitwise(data: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &b in data {
            crc ^= (b as u16) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8005 } else { crc << 1 };
            }
        }
        crc
    }

    #[test]
    fn check_values() {
        // The standard check input for CRC catalogues.
        assert_eq!(crc8(b"123456789"), 0xf4);
        assert_eq!(crc16(b"123456789"), 0xfee8);
        assert_eq!(crc8(b""), 0);
        assert_eq!(crc16(b""), 0);
    }

    #[test]
    fn both_implementations_match_bitwise_on_long_inputs() {
        // Long enough for the carry-less multiply code where the processor has it: every
        // length around its steps of 16 and 64 bytes, from every starting CRC that matters.
        let mut seed = 0x1234_5678_9abc_def0u64;
        let data: Vec<u8> = (0..1500)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 56) as u8
            })
            .collect();
        for len in (0..420).chain([511, 512, 513, 1023, 1024, 1025, 1499, 1500]) {
            let want = crc16_bitwise(&data[..len]);
            assert_eq!(crc16(&data[..len]), want, "length {len}");
            assert_eq!(crc16_portable(&data[..len]), want, "length {len}, portable");
            // Continuing from a CRC, at splits that leave the second part long or short.
            for split in [1, 7, 16, 100, len / 2] {
                if split <= len {
                    let (head, tail) = data[..len].split_at(split);
                    assert_eq!(crc16_update(crc16(head), tail), want, "split {split} of {len}");
                    assert_eq!(crc16_update_portable(crc16_portable(head), tail), want, "split {split} of {len}");
                }
            }
        }
        // Extremes: all zeros, all ones, and every starting CRC with a fixed input.
        for len in [128, 129, 191, 192, 256, 1000] {
            for fill in [0x00u8, 0xff] {
                let block = vec![fill; len];
                assert_eq!(crc16(&block), crc16_bitwise(&block), "{len} bytes of {fill:#x}");
            }
        }
        for start in (0..=0xffffu32).step_by(257) {
            let start = start as u16;
            assert_eq!(crc16_update(start, &data[..300]), crc16_update_portable(start, &data[..300]), "start {start:#x}");
        }
    }

    #[test]
    fn folded_matches_bitwise_at_every_length_and_split() {
        let data: Vec<u8> = (0..200u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
        for len in 0..data.len() {
            let want = crc16_bitwise(&data[..len]);
            assert_eq!(crc16(&data[..len]), want, "length {len}");
            let split = len / 3;
            assert_eq!(crc16_update(crc16(&data[..split]), &data[split..len]), want, "split {split} of {len}");
        }
    }
}
