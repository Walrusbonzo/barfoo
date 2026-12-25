// Ported from libFLAC (src/libFLAC/bitreader.c and
// src/libFLAC/deduplication/bitreader_read_rice_signed_block.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Reads the bits of one frame from memory, most significant bit first.
//!
//! libFLAC's reader pulls bytes through a callback and can stop at any read. This one is given
//! the whole frame as a slice, so reading never fails: past the end of the slice it yields zero
//! bits, and the caller asks [`BitReader::overran`] afterwards. That keeps every check out of the
//! hot paths.
//!
//! The unconsumed bits sit left-aligned in a 64-bit window. `avail` counts the bits of the
//! window that are accounted for; bits below them may already hold the stream's next bits (a
//! refill loads eight bytes and counts only the whole bytes that fit), which is harmless because
//! the next refill writes the same bits to the same places.

/// A bit reader over a byte slice.
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Index of the next byte to load into the window. Runs past `data.len()` when zero bits
    /// are made up beyond the end, so that the bit position stays exact.
    pos: usize,
    /// Unconsumed bits, left-aligned.
    window: u64,
    /// Number of bits of `window` that have been loaded and counted. At most 63.
    avail: u32,
    /// Whether to read Rice codes in assembly: asked once a frame.
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    assembly: bool,
}

/// Why a block of Rice codes could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiceError {
    /// The codes run past the end of the data.
    Overrun,
    /// A code stands for a value that does not fit in 32 bits.
    Invalid,
}

impl<'a> BitReader<'a> {
    /// A reader positioned at the first bit of `data`.
    #[inline]
    pub fn new(data: &'a [u8]) -> BitReader<'a> {
        BitReader {
            data,
            pos: 0,
            window: 0,
            avail: 0,
            #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
            assembly: super::rice::wanted(),
        }
    }

    /// Number of bits consumed so far (counting any made-up bits past the end).
    #[inline]
    pub fn bit_position(&self) -> usize {
        self.pos * 8 - self.avail as usize
    }

    /// True once more bits have been consumed than the data holds.
    #[inline]
    pub fn overran(&self) -> bool {
        self.bit_position() > self.data.len() * 8
    }

    /// Number of bits to the next byte boundary, 0 to 7.
    #[inline]
    pub fn bits_to_byte_boundary(&self) -> u32 {
        // `pos * 8` is a multiple of 8, so the position within the byte depends on `avail` only.
        self.avail & 7
    }

    /// Makes at least 56 bits available.
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(chunk) = self.data.get(self.pos..self.pos + 8) {
            let word = u64::from_be_bytes(chunk.try_into().unwrap());
            self.window |= word >> self.avail;
            self.pos += ((63 - self.avail) >> 3) as usize;
            self.avail |= 56;
        } else {
            self.refill_tail();
        }
    }

    /// The refill for the last few bytes of the data, and for the zero bits beyond them.
    #[cold]
    #[inline(never)]
    fn refill_tail(&mut self) {
        while self.avail < 56 {
            let byte = self.data.get(self.pos).copied().unwrap_or(0);
            self.window |= u64::from(byte) << (56 - self.avail);
            self.pos += 1;
            self.avail += 8;
        }
    }

    /// Reads `n` bits, 0 to 32, as an unsigned number.
    #[inline(always)]
    pub fn read_bits(&mut self, n: u32) -> u32 {
        debug_assert!(n <= 32);
        if self.avail < n {
            self.refill();
        }
        let value = ((self.window >> 1) >> (63 - n)) as u32;
        self.window <<= n;
        self.avail -= n;
        value
    }

    /// Reads `n` bits, 1 to 32, as a two's complement number.
    #[inline(always)]
    pub fn read_bits_signed(&mut self, n: u32) -> i32 {
        debug_assert!((1..=32).contains(&n));
        if self.avail < n {
            self.refill();
        }
        let value = ((self.window as i64) >> (64 - n)) as i32;
        self.window <<= n;
        self.avail -= n;
        value
    }

    /// Reads `n` bits, 1 to 64, as a two's complement number.
    #[inline]
    pub fn read_bits_signed_wide(&mut self, n: u32) -> i64 {
        debug_assert!((1..=64).contains(&n));
        if n <= 32 {
            i64::from(self.read_bits_signed(n))
        } else {
            let high = i64::from(self.read_bits_signed(n - 32));
            let low = self.read_bits(32);
            (high << 32) | i64::from(low)
        }
    }

    /// Reads a unary number: the count of zero bits before the next one bit, which is consumed
    /// too. `None` if the data ends first.
    #[inline]
    pub fn read_unary(&mut self) -> Option<u32> {
        let mut total = 0u32;
        loop {
            self.refill();
            let zeros = self.window.leading_zeros();
            if zeros < self.avail {
                self.window <<= zeros + 1;
                self.avail -= zeros + 1;
                return Some(total.wrapping_add(zeros));
            }
            // Every counted bit is zero. Drop them and look further, unless the data is spent.
            total = total.wrapping_add(self.avail);
            self.window <<= self.avail;
            self.avail = 0;
            if self.pos > self.data.len() {
                return None;
            }
        }
    }

    /// Skips to the next byte boundary. Returns the skipped bits (which FLAC requires to be 0).
    #[inline]
    pub fn align_to_byte(&mut self) -> u32 {
        let n = self.bits_to_byte_boundary();
        self.read_bits(n)
    }

    /// Reads one Rice code with parameter `k` the careful way: any length, with the checks.
    #[cold]
    #[inline(never)]
    fn read_rice_slow(&mut self, k: u32) -> Result<u32, RiceError> {
        let msbs = self.read_unary().ok_or(RiceError::Overrun)?;
        // libFLAC: "Maximal msbs that can occur with residual bounded to int32_t".
        if msbs > u32::MAX >> k {
            return Err(RiceError::Invalid);
        }
        let lsbs = self.read_bits(k);
        Ok((msbs << k) | lsbs)
    }

    /// Reads one Rice code with parameter `k` after a refill: the quick way if the code fits
    /// in the window, the careful way if not. This is what the block reader falls back on for a
    /// code that did not fit in what was left of a refill. The value comes back folded (see
    /// [`unfold`]).
    #[inline(never)]
    fn read_rice_one(&mut self, k: u32) -> Result<u32, RiceError> {
        self.refill();
        let zeros = self.window.leading_zeros();
        if zeros > (55 - k).min(u32::MAX >> k) {
            return self.read_rice_slow(k);
        }
        let lsbs = (((self.window << (zeros + 1)) >> 1) >> (63 - k)) as u32;
        self.window <<= zeros + 1 + k;
        self.avail -= zeros + 1 + k;
        Ok((zeros << k) | lsbs)
    }

    /// Reads `out.len()` Rice codes with parameter `k` (0 to 30) into `out`.
    ///
    /// This is where a decoder spends its reading time. The bit state lives in locals for the
    /// whole block. A refill gives at least 56 bits, enough for several codes when `k` is
    /// small, so the codes are taken in groups: one refill, then every code of the group
    /// without a test, and one test at the end that the group fitted in what the refill gave.
    /// A group that did not fit is read again one code at a time through
    /// [`Self::read_rice_one`], and so are the last codes of the block and anything within
    /// eight bytes of the end of the data.
    ///
    /// The reading loop stores each code in two pieces, its unary part and the rest, and a
    /// pass of its own over every few hundred codes puts the pieces together and unfolds the
    /// sign. The compiler vectorises that pass; in the reading loop the same work would be a
    /// third of the instructions.
    #[inline(always)]
    pub fn read_rice_block(&mut self, out: &mut [i32], k: u32) -> Result<(), RiceError> {
        debug_assert!(k <= 30);
        #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
        if k <= super::rice::MOST_K && self.assembly {
            let mut out = out;
            loop {
                let (done, at) = super::rice::read(self.data, self.bit_position(), out, k);
                (self.pos, self.window, self.avail) = (at / 8, 0, 0);
                self.read_bits(at as u32 % 8);
                // What stopped it: a long code, or the end.
                let few = (out.len() - done).min(4);
                for value in &mut out[done..done + few] {
                    *value = unfold(self.read_rice_one(k)?);
                }
                out = &mut out[done + few..];
                if out.is_empty() {
                    return Ok(());
                }
            }
        }
        if k > RICE_GROUPS_MAX_PARAMETER {
            self.read_rice_singly(out, k)?;
            for value in out.iter_mut() {
                *value = unfold(*value as u32);
            }
            return Ok(());
        }
        let bias = 1u32 << k;
        let mut unary = [0u8; RICE_CHUNK];
        for part in out.chunks_mut(RICE_CHUNK) {
            let unary = &mut unary[..part.len()];
            // How many codes to take per refill. A group of n needs n * (k + 1) bits plus the
            // unary parts, which average a bit or two each when the encoder chose k well.
            match k {
                0..=8 => self.read_rice_groups::<4>(part, unary, k)?,
                9..=13 => self.read_rice_groups::<3>(part, unary, k)?,
                _ => self.read_rice_groups::<2>(part, unary, k)?,
            }
            for (value, &zeros) in part.iter_mut().zip(unary.iter()) {
                let folded = (*value as u32).wrapping_add(u32::from(zeros) << k).wrapping_sub(bias);
                *value = unfold(folded);
            }
        }
        Ok(())
    }

    /// Reads `out.len()` Rice codes with parameter `k` (0 to 22) in groups of `GROUP`. For
    /// each code, `unary` gets the length of the unary part and `out` the folded value less
    /// that length shifted left by `k`, plus 2^k.
    ///
    /// From one code to the next the window passes through a count of leading zeros and one
    /// shift: the shift by the fixed part of the code's length does not wait for the count.
    /// With the window holding `zeros` zeros, the stop bit and then the `k` low bits, the top
    /// `zeros + 1 + k` bits are the low bits with a one in front, and two more shifts, off
    /// that path, fetch them: hence the 2^k.
    #[inline(always)]
    fn read_rice_groups<const GROUP: usize>(
        &mut self,
        out: &mut [i32],
        unary: &mut [u8],
        k: u32,
    ) -> Result<(), RiceError> {
        debug_assert!(k <= RICE_GROUPS_MAX_PARAMETER);
        let data = self.data;
        let mut pos = self.pos;
        let mut window = self.window;
        let mut avail = self.avail;
        let code_extra = k + 1;
        let group_extra = (GROUP as u32 * code_extra) as i32;
        let top_shift = 63 - k;
        let bias = 1u32 << k;

        let (groups, rest) = out.as_chunks_mut::<GROUP>();
        let (unary_groups, unary_rest) = unary.as_chunks_mut::<GROUP>();
        // Eight bytes can be loaded from any position below this.
        let load_end = data.len().saturating_sub(7);
        for (group, unary_group) in groups.iter_mut().zip(unary_groups.iter_mut()) {
            if pos < load_end {
                // SAFETY: `pos < load_end` means that `pos + 8` is at most `data.len()`, so
                // the eight bytes are inside `data`; the read needs no alignment. (One test
                // here instead of the two of a checked slice.)
                let word = unsafe { data.as_ptr().add(pos).cast::<[u8; 8]>().read_unaligned() };
                let mut w = window | (u64::from_be_bytes(word) >> avail);
                // Bits left if every code of the group fits; negative if one does not. A code
                // that does not fit makes the rest of the group meaningless (the shifts wrap),
                // but each still takes at least a bit off, so the test below cannot miss it.
                // With k at most 22, a code that fits cannot have a value wider than 32 bits.
                let mut left = (avail | 56) as i32 - group_extra;
                for (slot, unary_slot) in group.iter_mut().zip(unary_group.iter_mut()) {
                    let zeros = w.leading_zeros();
                    // The stop bit to the top, then it and the low bits down: two shifts by
                    // counts already in registers, where one shift would need its count
                    // worked out first.
                    *slot = ((w << (zeros & 63)) >> top_shift) as i32;
                    *unary_slot = zeros as u8;
                    w = (w << code_extra) << (zeros & 63);
                    left -= zeros as i32;
                }
                if left >= 0 {
                    pos += ((63 - avail) >> 3) as usize;
                    window = w;
                    avail = left as u32;
                    continue;
                }
            }
            // Within eight bytes of the end of the data, or a long code: one at a time, from
            // where the group began.
            self.pos = pos;
            self.window = window;
            self.avail = avail;
            for (slot, unary_slot) in group.iter_mut().zip(unary_group.iter_mut()) {
                *slot = self.read_rice_one(k)?.wrapping_add(bias) as i32;
                *unary_slot = 0;
            }
            pos = self.pos;
            window = self.window;
            avail = self.avail;
        }
        self.pos = pos;
        self.window = window;
        self.avail = avail;
        for (slot, unary_slot) in rest.iter_mut().zip(unary_rest.iter_mut()) {
            *slot = self.read_rice_one(k)?.wrapping_add(bias) as i32;
            *unary_slot = 0;
        }
        Ok(())
    }

    /// Reads Rice codes with a large parameter `k` (up to 30), one per refill, storing their
    /// folded values.
    #[inline(always)]
    fn read_rice_singly(&mut self, out: &mut [i32], k: u32) -> Result<(), RiceError> {
        let data = self.data;
        let mut pos = self.pos;
        let mut window = self.window;
        let mut avail = self.avail;
        // A code is taken the quick way if it fits in the counted bits of the window and its
        // value fits in 32 bits (libFLAC's limit on the unary part). After a refill there are
        // 56 or more bits, so both fold into one bound.
        let code_extra = k + 1;
        let max_zeros = (55 - k).min(u32::MAX >> k);
        // A code that fits has at most 55 - k zeros, so this shift is at least 8.
        let low_shift = 63 - k;
        let low_mask = (1u32 << k) - 1;
        for slot in out.iter_mut() {
            if let Some(chunk) = data.get(pos..pos + 8) {
                let filled = window | (u64::from_be_bytes(chunk.try_into().unwrap()) >> avail);
                let zeros = filled.leading_zeros();
                if zeros <= max_zeros {
                    // The k bits after the unary part and its stop bit.
                    let lsbs = (filled >> (low_shift - zeros)) as u32 & low_mask;
                    pos += ((63 - avail) >> 3) as usize;
                    window = filled << (zeros + code_extra);
                    avail = (avail | 56) - (zeros + code_extra);
                    *slot = ((zeros << k) | lsbs) as i32;
                    continue;
                }
            }
            self.pos = pos;
            self.window = window;
            self.avail = avail;
            *slot = self.read_rice_one(k)? as i32;
            pos = self.pos;
            window = self.window;
            avail = self.avail;
        }
        self.pos = pos;
        self.window = window;
        self.avail = avail;
        Ok(())
    }
}

/// The largest Rice parameter whose codes are read in groups. With it, two codes of typical
/// length fit in one refill, and a code that fits in the window cannot stand for a value wider
/// than 32 bits.
const RICE_GROUPS_MAX_PARAMETER: u32 = 22;

/// How many Rice codes are read before their pieces are put together: a multiple of every
/// group size, and few enough that the pieces are still in the first-level cache.
const RICE_CHUNK: usize = 252;

/// The signed value of a folded Rice code: even numbers are the non-negative values, odd
/// numbers the negative ones.
#[inline(always)]
fn unfold(folded: u32) -> i32 {
    ((folded >> 1) as i32) ^ -((folded & 1) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain bit writer, most significant bit first.
    #[derive(Default)]
    struct Bits {
        bytes: Vec<u8>,
        used: u32,
    }

    impl Bits {
        fn put(&mut self, value: u64, n: u32) {
            for i in (0..n).rev() {
                if self.used == 0 {
                    self.bytes.push(0);
                }
                let bit = ((value >> i) & 1) as u8;
                *self.bytes.last_mut().unwrap() |= bit << (7 - self.used);
                self.used = (self.used + 1) % 8;
            }
        }

        fn rice(&mut self, value: i32, k: u32) {
            let folded = ((value as u32) << 1) ^ ((value >> 31) as u32);
            for _ in 0..folded >> k {
                self.put(0, 1);
            }
            self.put(1, 1);
            self.put(u64::from(folded) & ((1u64 << k) - 1), k);
        }
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
    }

    #[test]
    fn fixed_width_fields_of_every_size() {
        let mut rng = Lcg(1);
        let mut bits = Bits::default();
        let mut want = Vec::new();
        for i in 0..4000u32 {
            let n = i % 33;
            let v = if n == 0 { 0 } else { rng.next() >> (32 - n) };
            bits.put(u64::from(v), n);
            want.push((n, v));
        }
        let mut r = BitReader::new(&bits.bytes);
        let mut position = 0;
        for &(n, v) in &want {
            assert_eq!(r.read_bits(n), v, "{n} bits");
            position += n as usize;
            assert_eq!(r.bit_position(), position);
        }
        assert!(!r.overran());
    }

    #[test]
    fn signed_fields() {
        let mut bits = Bits::default();
        let values: [(i64, u32); 9] = [
            (-1, 1),
            (0, 1),
            (-8, 4),
            (7, 4),
            (i64::from(i32::MIN), 32),
            (i64::from(i32::MAX), 32),
            (-(1 << 32), 33),
            ((1 << 32) - 1, 33),
            (-12345678901, 40),
        ];
        for &(v, n) in &values {
            bits.put(v as u64, n);
        }
        let mut r = BitReader::new(&bits.bytes);
        for &(v, n) in &values {
            if n <= 32 && n % 2 == 0 {
                assert_eq!(i64::from(r.read_bits_signed(n)), v);
            } else {
                assert_eq!(r.read_bits_signed_wide(n), v);
            }
        }
    }

    #[test]
    fn unary_across_refills_and_at_the_end() {
        let mut bits = Bits::default();
        let runs = [0u32, 1, 7, 8, 55, 56, 57, 63, 64, 65, 200, 1000, 3];
        for &n in &runs {
            for _ in 0..n {
                bits.put(0, 1);
            }
            bits.put(1, 1);
        }
        let mut r = BitReader::new(&bits.bytes);
        for &n in &runs {
            assert_eq!(r.read_unary(), Some(n));
        }
        // Only padding zeros remain.
        assert_eq!(r.read_unary(), None);
    }

    #[test]
    fn reading_past_the_end_gives_zeros_and_is_reported() {
        let mut r = BitReader::new(&[0xff, 0x80]);
        assert_eq!(r.read_bits(9), 0x1ff);
        assert!(!r.overran());
        assert_eq!(r.read_bits(7), 0);
        assert!(!r.overran());
        assert_eq!(r.read_bits(1), 0);
        assert!(r.overran());
        assert_eq!(r.read_bits(32), 0);
        assert_eq!(r.read_unary(), None);
    }

    #[test]
    fn alignment() {
        let mut r = BitReader::new(&[0b1010_0000, 0xff, 0x00]);
        assert_eq!(r.bits_to_byte_boundary(), 0);
        assert_eq!(r.read_bits(3), 0b101);
        assert_eq!(r.bits_to_byte_boundary(), 5);
        assert_eq!(r.align_to_byte(), 0);
        assert_eq!(r.bit_position(), 8);
        assert_eq!(r.align_to_byte(), 0);
        assert_eq!(r.read_bits(8), 0xff);
    }

    #[test]
    fn rice_blocks_match_a_bitwise_writer() {
        #[cfg(target_arch = "aarch64")]
        for small in [true, false] {
            super::super::rice::ALWAYS.set(small);
            rice_blocks();
        }
        #[cfg(not(target_arch = "aarch64"))]
        rice_blocks();
    }
    fn rice_blocks() {
        let mut rng = Lcg(7);
        for k in 0..=30u32 {
            for spread in [1u32, 3, 6, 12] {
                let mut bits = Bits::default();
                let mut want = Vec::new();
                for _ in 0..300 {
                    // Values around 2^k, with the odd much larger one for long unary parts.
                    let magnitude_bits = (k + rng.next() % spread).min(31);
                    let mut v = (rng.next() >> (31 - magnitude_bits).min(31)) as i32;
                    if magnitude_bits == 31 {
                        v >>= 1;
                    }
                    if rng.next() % 2 == 0 {
                        v = -v - 1;
                    }
                    // Keep the unary part short enough to write quickly.
                    let folded = ((v as u32) << 1) ^ ((v >> 31) as u32);
                    if folded >> k > 5000 {
                        v = 0;
                    }
                    bits.rice(v, k);
                    want.push(v);
                }
                bits.put(0x2a, 6);
                for tail in [0usize, 16] {
                    let mut bytes = bits.bytes.clone();
                    bytes.resize(bytes.len() + tail, 0);
                    let mut got = vec![0i32; want.len()];
                    let mut r = BitReader::new(&bytes);
                    assert_eq!(r.read_rice_block(&mut got, k), Ok(()), "k {k}");
                    assert_eq!(got, want, "k {k} spread {spread} tail {tail}");
                    assert_eq!(r.read_bits(6), 0x2a);
                    assert!(!r.overran());
                }
            }
        }
    }

    #[test]
    fn rice_extremes() {
        // The largest and smallest values with each parameter that keeps the code short.
        for k in 20..=30u32 {
            let mut bits = Bits::default();
            let want = [i32::MAX, i32::MIN, 0, -1, 1 << 20, -(1 << 20)];
            for &v in &want {
                bits.rice(v, k);
            }
            let mut got = [0i32; 6];
            let mut r = BitReader::new(&bits.bytes);
            assert_eq!(r.read_rice_block(&mut got, k), Ok(()));
            assert_eq!(got, want);
        }
    }

    #[test]
    fn rice_rejects_values_wider_than_32_bits_and_truncated_data() {
        // Parameter 30 with a unary part of 4: the value would need 33 bits.
        let mut bits = Bits::default();
        bits.put(0, 4);
        bits.put(1, 1);
        bits.put(0, 30);
        bits.put(0, 64);
        let mut out = [0i32; 1];
        assert_eq!(BitReader::new(&bits.bytes).read_rice_block(&mut out, 30), Err(RiceError::Invalid));

        // Three codes asked for, data for one.
        let mut bits = Bits::default();
        bits.rice(5, 3);
        let mut out = [0i32; 3];
        assert_eq!(BitReader::new(&bits.bytes).read_rice_block(&mut out, 3), Err(RiceError::Overrun));

        // A run of zeros to the end of a long buffer.
        let zeros = vec![0u8; 4096];
        let mut out = [0i32; 2];
        assert_eq!(BitReader::new(&zeros).read_rice_block(&mut out, 0), Err(RiceError::Overrun));
    }
}
