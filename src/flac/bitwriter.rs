// Ported from libFLAC (src/libFLAC/bitwriter.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The bit writer the encoder builds frames with: bits go in most significant first.
//!
//! The functions and what they write are those of `bitwriter.c`. The storage is different:
//! C keeps host-order 64-bit words and swaps them, this keeps the bytes of the stream and a
//! 64-bit accumulator. The bytes that come out are the same.

use super::crc;

/// Initial size of the buffer in bytes (the C default capacity).
const DEFAULT_CAPACITY: usize = 32768;

/// A faster routine for the start of a block of Rice-coded residuals, for
/// [`BitWriter::set_rice_kernel`]: `(vals, parameter, out, accum, bits)`.
///
/// On entry the low `*bits` bits of `*accum` (fewer than 8) are waiting to be written, and
/// `out` is where they go. The routine writes symbols of `vals`, from the first on, as many
/// as it likes (possibly none), in the coding of [`BitWriter::write_rice_signed_block`]: whole
/// bytes to the start of `out`, the bits left over (again fewer than 8) back in `*accum` and
/// `*bits`. It may also write up to 7 bytes of scratch after the whole bytes. It returns the
/// number of symbols and the number of whole bytes written. It must not write a symbol
/// unless `out` has room for it and the scratch.
pub type RiceKernel = fn(&[i32], u32, &mut [u8], &mut u64, &mut u32) -> (usize, usize);

pub struct BitWriter {
    /// Output bytes. Always fully initialised; `pos` says how much is in use.
    buf: Vec<u8>,
    /// Number of bytes of `buf` written.
    pos: usize,
    /// Bits not yet in `buf`, right-justified. Bits above the low `bits` are not meaningful.
    accum: u64,
    /// Number of bits in `accum`, always below 64.
    bits: u32,
    rice_kernel: Option<RiceKernel>,
}

impl BitWriter {
    pub fn new() -> BitWriter {
        BitWriter { buf: vec![0; DEFAULT_CAPACITY], pos: 0, accum: 0, bits: 0, rice_kernel: None }
    }

    /// Gives the writer a processor-specific routine for Rice-coded blocks, or takes it away.
    /// What is written does not change.
    pub fn set_rice_kernel(&mut self, kernel: Option<RiceKernel>) {
        self.rice_kernel = kernel;
    }

    /// Forgets everything written. The buffer keeps its size.
    pub fn clear(&mut self) {
        self.pos = 0;
        self.accum = 0;
        self.bits = 0;
    }

    #[inline]
    pub fn is_byte_aligned(&self) -> bool {
        self.bits & 7 == 0
    }

    /// Number of bits written since the last `clear` (`FLAC__bitwriter_get_input_bits_unconsumed`).
    #[allow(dead_code)]
    #[inline]
    pub fn total_bits(&self) -> u64 {
        self.pos as u64 * 8 + u64::from(self.bits)
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, needed: usize) {
        // Grow by at least a quarter, as bitwriter_grow_ does.
        let len = self.buf.len();
        let new_len = needed.max(len + (len >> 2));
        self.buf.resize(new_len, 0);
    }

    /// Makes room for `bytes` more bytes plus one accumulator word.
    #[inline]
    fn reserve(&mut self, bytes: usize) {
        let needed = self.pos + bytes + 8;
        if needed > self.buf.len() {
            self.grow(needed);
        }
    }

    /// The bytes written so far (`FLAC__bitwriter_get_buffer`). Whole bytes waiting in the
    /// accumulator are moved to the buffer first; the writer should be byte aligned.
    pub fn bytes(&mut self) -> &[u8] {
        debug_assert!(self.is_byte_aligned());
        self.flush_whole_bytes();
        &self.buf[..self.pos]
    }

    /// Moves the whole bytes waiting in the accumulator to the buffer; fewer than 8 bits stay.
    fn flush_whole_bytes(&mut self) {
        if self.bits >= 8 {
            let whole = (self.bits / 8) as usize;
            let rest = self.bits & 7;
            self.reserve(8);
            let word = (self.accum >> rest) << (64 - (self.bits - rest));
            self.buf[self.pos..self.pos + 8].copy_from_slice(&word.to_be_bytes());
            self.pos += whole;
            self.bits = rest;
        }
    }

    /// CRC-16 of everything written so far. The writer must be byte aligned.
    pub fn get_write_crc16(&mut self) -> u16 {
        crc::crc16(self.bytes())
    }

    /// CRC-8 of everything written so far. The writer must be byte aligned.
    pub fn get_write_crc8(&mut self) -> u8 {
        crc::crc8(self.bytes())
    }

    /// Appends the low `n` bits of `val`, 1 <= n <= 32. Bits of `val` above `n` must be zero.
    #[inline]
    fn write_bits(&mut self, val: u64, n: u32) {
        debug_assert!((1..=32).contains(&n));
        debug_assert!(val >> n == 0);
        let free = 64 - self.bits;
        if n < free {
            self.accum = (self.accum << n) | val;
            self.bits += n;
        } else {
            // n >= free, so free <= 32 and the shifts below are in range.
            let rem = n - free;
            let word = (self.accum << free) | (val >> rem);
            self.reserve(8);
            self.buf[self.pos..self.pos + 8].copy_from_slice(&word.to_be_bytes());
            self.pos += 8;
            self.accum = val;
            self.bits = rem;
        }
    }

    pub fn write_zeroes(&mut self, mut bits: u32) {
        if bits == 0 {
            return;
        }
        let free = 64 - self.bits;
        if bits < free {
            self.accum <<= bits;
            self.bits += bits;
            return;
        }
        // Finish the current word, then whole zero words, then what is left over.
        let word = if self.bits == 0 { 0 } else { self.accum << free };
        bits -= free;
        let whole = (bits / 64) as usize * 8;
        self.reserve(8 + whole);
        self.buf[self.pos..self.pos + 8].copy_from_slice(&word.to_be_bytes());
        self.pos += 8;
        self.buf[self.pos..self.pos + whole].fill(0);
        self.pos += whole;
        self.accum = 0;
        self.bits = bits % 64;
    }

    /// `FLAC__bitwriter_write_raw_uint32_nocheck`: false when asked for more than 32 bits.
    #[inline]
    fn write_raw_uint32_nocheck(&mut self, val: u32, bits: u32) -> bool {
        if bits > 32 {
            return false;
        }
        if bits == 0 {
            return true;
        }
        self.write_bits(u64::from(val), bits);
        true
    }

    /// Writes the low `bits` bits of `val`. False (and nothing written) when `val` does not
    /// fit in `bits` bits.
    #[inline]
    #[must_use]
    pub fn write_raw_uint32(&mut self, val: u32, bits: u32) -> bool {
        // check that unused bits are unset
        if bits < 32 && (val >> bits) != 0 {
            return false;
        }
        self.write_raw_uint32_nocheck(val, bits)
    }

    /// Writes `val` as a two's complement number of `bits` bits (at most 32).
    #[inline]
    pub fn write_raw_int32(&mut self, val: i32, bits: u32) {
        let mut uval = val as u32;
        // zero-out unused bits
        if bits < 32 {
            uval &= !(0xffff_ffffu32 << bits);
        }
        let ok = self.write_raw_uint32_nocheck(uval, bits);
        debug_assert!(ok);
    }

    #[must_use]
    pub fn write_raw_uint64(&mut self, val: u64, bits: u32) -> bool {
        if bits > 32 {
            self.write_raw_uint32((val >> 32) as u32, bits - 32) && self.write_raw_uint32_nocheck(val as u32, 32)
        } else {
            self.write_raw_uint32(val as u32, bits)
        }
    }

    /// Writes `val` as a two's complement number of `bits` bits (at most 64).
    #[must_use]
    pub fn write_raw_int64(&mut self, val: i64, bits: u32) -> bool {
        let mut uval = val as u64;
        // zero-out unused bits
        if bits < 64 {
            uval &= !(u64::MAX << bits);
        }
        self.write_raw_uint64(uval, bits)
    }

    /// `val` zero bits followed by a one bit.
    pub fn write_unary_unsigned(&mut self, val: u32) {
        if val < 32 {
            self.write_bits(1, val + 1);
        } else {
            self.write_zeroes(val);
            self.write_bits(1, 1);
        }
    }

    /// Writes a block of Rice-coded residuals with one parameter.
    ///
    /// Each value is folded to unsigned (negative v becomes -2v-1, others 2v), then written
    /// as its high part in unary (that many zero bits and a one) and its low `parameter` bits.
    pub fn write_rice_signed_block(&mut self, vals: &[i32], parameter: u32) {
        debug_assert!(parameter < 31);
        let Some(kernel) = self.rice_kernel else {
            return self.write_rice_portable(vals, parameter);
        };
        /// What the portable code writes when the kernel stops before the end.
        const PORTION: usize = 8;
        let mut done = 0;
        while done < vals.len() {
            let rest = &vals[done..];
            // Room for a 64-bit word a symbol, as the portable code reserves.
            self.flush_whole_bytes();
            self.reserve(rest.len() * 8);
            let (symbols, bytes) = kernel(rest, parameter, &mut self.buf[self.pos..], &mut self.accum, &mut self.bits);
            debug_assert!(symbols <= rest.len() && self.bits < 8);
            self.pos += bytes;
            done += symbols;
            // The kernel stops at what it cannot write, such as a very long symbol or the
            // last few of the block.
            let portion = (vals.len() - done).min(PORTION);
            self.write_rice_portable(&vals[done..done + portion], parameter);
            done += portion;
        }
    }

    /// [`write_rice_signed_block`](Self::write_rice_signed_block) in portable code.
    fn write_rice_portable(&mut self, vals: &[i32], parameter: u32) {
        let lsbits = 1 + parameter;
        let mut done = 0;
        while done < vals.len() {
            done += self.write_rice_fast(&vals[done..], parameter);
            if done == vals.len() {
                break;
            }
            // A symbol longer than 64 bits: a long run of zeros, then the stop bit and the
            // low bits. This code isn't used often.
            let v = vals[done];
            let uval = ((v as u32) << 1) ^ ((v >> 31) as u32);
            let msbits = uval >> parameter;
            let low = (uval | (0xffff_ffffu32 << parameter)) & (0xffff_ffffu32 >> (31 - parameter));
            self.write_zeroes(msbits);
            self.write_bits(u64::from(low), lsbits);
            done += 1;
        }
    }

    /// Writes symbols until one is longer than 64 bits, and returns how many were written.
    ///
    /// (A version without the data-dependent branch, which stores a word after every symbol,
    /// was measured and was no faster.)
    #[inline]
    fn write_rice_fast(&mut self, vals: &[i32], parameter: u32) -> usize {
        let mask1: u32 = 0xffff_ffffu32 << parameter; // we val|=mask1 to set the stop bit above it...
        let mask2: u32 = 0xffff_ffffu32 >> (31 - parameter); // ...then mask off the bits above the stop bit with val&=mask2
        let lsbits = 1 + parameter;

        // Reserve one 64-bit word per symbol, so that the loop needs no checks for space.
        self.reserve(vals.len() * 8);
        let buf = &mut self.buf[..];
        let mut accum = self.accum;
        let mut bits = self.bits;
        let mut pos = self.pos;
        let mut count = vals.len();

        for (i, &v) in vals.iter().enumerate() {
            // fold signed to uint32_t; actual formula is: negative(v)? -2v-1 : 2v
            let mut uval = ((v as u32) << 1) ^ ((v >> 31) as u32);
            let msbits = uval >> parameter;
            let total_bits = lsbits.saturating_add(msbits);
            uval |= mask1; // set stop bit
            uval &= mask2; // mask off unused top bits

            let free = 64 - bits;
            if total_bits < free {
                // The symbol is `msbits` zeros, the stop bit and the low bits: as a number of
                // `total_bits` bits that is just `uval`.
                accum = (accum << total_bits) | u64::from(uval);
                bits += total_bits;
            } else if total_bits <= 64 {
                let rem = total_bits - free;
                let high = if free == 64 { 0 } else { accum << free };
                let word = high | (u64::from(uval) >> rem);
                buf[pos..pos + 8].copy_from_slice(&word.to_be_bytes());
                pos += 8;
                accum = u64::from(uval);
                bits = rem;
            } else {
                count = i;
                break;
            }
        }

        self.accum = accum;
        self.bits = bits;
        self.pos = pos;
        count
    }

    /// Writes `val` in the UTF-8-like coding of frame numbers. False when `val` has more than
    /// 31 bits.
    #[must_use]
    pub fn write_utf8_uint32(&mut self, val: u32) -> bool {
        if val & 0x8000_0000 != 0 {
            // this version only handles 31 bits
            return false;
        }
        let mut byte = |b: u32| self.write_bits(u64::from(b), 8);
        if val < 0x80 {
            byte(val);
        } else if val < 0x800 {
            byte(0xC0 | (val >> 6));
            byte(0x80 | (val & 0x3F));
        } else if val < 0x10000 {
            byte(0xE0 | (val >> 12));
            byte(0x80 | ((val >> 6) & 0x3F));
            byte(0x80 | (val & 0x3F));
        } else if val < 0x200000 {
            byte(0xF0 | (val >> 18));
            byte(0x80 | ((val >> 12) & 0x3F));
            byte(0x80 | ((val >> 6) & 0x3F));
            byte(0x80 | (val & 0x3F));
        } else if val < 0x4000000 {
            byte(0xF8 | (val >> 24));
            byte(0x80 | ((val >> 18) & 0x3F));
            byte(0x80 | ((val >> 12) & 0x3F));
            byte(0x80 | ((val >> 6) & 0x3F));
            byte(0x80 | (val & 0x3F));
        } else {
            byte(0xFC | (val >> 30));
            byte(0x80 | ((val >> 24) & 0x3F));
            byte(0x80 | ((val >> 18) & 0x3F));
            byte(0x80 | ((val >> 12) & 0x3F));
            byte(0x80 | ((val >> 6) & 0x3F));
            byte(0x80 | (val & 0x3F));
        }
        true
    }

    /// Pads with zero bits to the next byte boundary.
    pub fn zero_pad_to_byte_boundary(&mut self) {
        if self.bits & 7 != 0 {
            self.write_zeroes(8 - (self.bits & 7));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bit-at-a-time model of the stream to check the writer against.
    #[derive(Default)]
    struct Model {
        bits: Vec<bool>,
    }

    impl Model {
        fn put(&mut self, val: u64, n: u32) {
            for i in (0..n).rev() {
                self.bits.push(val >> i & 1 == 1);
            }
        }
        fn zeros(&mut self, n: u32) {
            self.bits.extend(std::iter::repeat(false).take(n as usize));
        }
        fn rice(&mut self, v: i32, p: u32) {
            let u = ((v as u32) << 1) ^ ((v >> 31) as u32);
            self.zeros(u >> p);
            self.put(1, 1);
            if p > 0 {
                self.put(u64::from(u & ((1 << p) - 1)), p);
            }
        }
        fn bytes(&self) -> Vec<u8> {
            assert_eq!(self.bits.len() % 8, 0);
            self.bits.chunks(8).map(|c| c.iter().fold(0u8, |a, &b| a << 1 | b as u8)).collect()
        }
    }

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn raw_writes_match_model() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut bw = BitWriter::new();
        let mut m = Model::default();
        for _ in 0..20000 {
            let r = rng(&mut seed);
            let n = (r % 33) as u32;
            let val = (rng(&mut seed) as u32) & if n == 32 { u32::MAX } else { (1u32 << n) - 1 };
            match r >> 8 & 7 {
                0 => {
                    assert!(bw.write_raw_uint32(val, n));
                    m.put(u64::from(val), n);
                }
                1 => {
                    let v = rng(&mut seed) as i32;
                    bw.write_raw_int32(v, n);
                    m.put(u64::from(v as u32) & ((1u64 << n) - 1), n);
                }
                2 => {
                    let n64 = (r >> 16) as u32 % 65;
                    let v = rng(&mut seed) as i64;
                    assert!(bw.write_raw_int64(v, n64));
                    let masked = if n64 == 64 { v as u64 } else { v as u64 & ((1u64 << n64) - 1) };
                    m.put(masked, n64);
                }
                3 => {
                    let z = (r >> 16) as u32 % 300;
                    bw.write_zeroes(z);
                    m.zeros(z);
                }
                4 => {
                    let u = (r >> 16) as u32 % 100;
                    bw.write_unary_unsigned(u);
                    m.zeros(u);
                    m.put(1, 1);
                }
                _ => {
                    assert!(bw.write_raw_uint32(val, n));
                    m.put(u64::from(val), n);
                }
            }
        }
        bw.zero_pad_to_byte_boundary();
        while m.bits.len() % 8 != 0 {
            m.bits.push(false);
        }
        assert_eq!(bw.total_bits(), m.bits.len() as u64);
        assert_eq!(bw.bytes(), &m.bytes()[..]);
        // bytes() must not disturb the stream
        assert!(bw.write_raw_uint32(0xa5, 8));
        m.put(0xa5, 8);
        assert_eq!(bw.bytes(), &m.bytes()[..]);
    }

    #[test]
    fn write_raw_uint32_rejects_stray_bits() {
        let mut bw = BitWriter::new();
        assert!(!bw.write_raw_uint32(4, 2));
        assert!(!bw.write_raw_uint32(1, 0));
        assert!(bw.write_raw_uint32(0, 0));
        assert!(bw.write_raw_uint32(u32::MAX, 32));
        assert_eq!(bw.total_bits(), 32);
    }

    #[test]
    fn rice_blocks_match_model() {
        let mut seed = 0x0bad_cafe_dead_beefu64;
        for p in 0..31u32 {
            let mut bw = BitWriter::new();
            let mut m = Model::default();
            // start at every alignment
            let lead = p % 64;
            bw.write_zeroes(lead);
            m.zeros(lead);
            let mut vals = Vec::new();
            for i in 0..3000 {
                let r = rng(&mut seed);
                // mostly values near the parameter's scale, with some far larger
                let spread = if i % 97 == 0 { (p + 9).min(31) } else { (p + 2).min(31) };
                let mag = (r >> 20) as u32 & ((1u32 << spread) - 1);
                let v = if r & 1 == 1 { -(i64::from(mag)) - 1 } else { i64::from(mag) };
                vals.push(v.clamp(-(1 << 30), (1 << 30) - 1) as i32);
            }
            // extremes for this parameter that stay within a sane number of bits
            vals.extend_from_slice(&[0, -1, 1, i32::MAX >> (30 - p.min(30)), -(i32::MAX >> (30 - p.min(30)))]);
            if p >= 12 {
                vals.extend_from_slice(&[i32::MAX, i32::MIN + 1]);
            }
            bw.write_rice_signed_block(&vals, p);
            for &v in &vals {
                m.rice(v, p);
            }
            bw.zero_pad_to_byte_boundary();
            while m.bits.len() % 8 != 0 {
                m.bits.push(false);
            }
            assert_eq!(bw.bytes(), &m.bytes()[..], "parameter {p}");
        }
    }

    #[test]
    fn rice_symbols_longer_than_a_word() {
        for p in 0..8u32 {
            let vals = [3i32, 70_000, -1, -65_000, 1 << 16, 0, 5];
            let mut bw = BitWriter::new();
            let mut m = Model::default();
            assert!(bw.write_raw_uint32(1, 3));
            m.put(1, 3);
            bw.write_rice_signed_block(&vals, p);
            for &v in &vals {
                m.rice(v, p);
            }
            bw.zero_pad_to_byte_boundary();
            while m.bits.len() % 8 != 0 {
                m.bits.push(false);
            }
            assert_eq!(bw.bytes(), &m.bytes()[..], "parameter {p}");
        }
    }

    #[test]
    fn utf8_numbers() {
        let cases: [(u32, &[u8]); 7] = [
            (0, &[0x00]),
            (0x7f, &[0x7f]),
            (0x80, &[0xc2, 0x80]),
            (0x7ff, &[0xdf, 0xbf]),
            (0xffff, &[0xef, 0xbf, 0xbf]),
            (0x1f_ffff, &[0xf7, 0xbf, 0xbf, 0xbf]),
            (0x7fff_ffff, &[0xfd, 0xbf, 0xbf, 0xbf, 0xbf, 0xbf]),
        ];
        for (val, want) in cases {
            let mut bw = BitWriter::new();
            assert!(bw.write_utf8_uint32(val));
            assert_eq!(bw.bytes(), want, "{val:#x}");
        }
        assert!(!BitWriter::new().write_utf8_uint32(0x8000_0000));
    }

    #[test]
    fn grows_past_the_initial_capacity() {
        let mut bw = BitWriter::new();
        for i in 0..40_000u32 {
            assert!(bw.write_raw_uint32(i & 0xff, 8));
        }
        let bytes = bw.bytes();
        assert_eq!(bytes.len(), 40_000);
        assert!(bytes.iter().enumerate().all(|(i, &b)| b == i as u8));
        bw.clear();
        assert_eq!(bw.total_bits(), 0);
        assert!(bw.bytes().is_empty());
    }
}
