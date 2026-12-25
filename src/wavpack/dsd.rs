//! Lossless DSD, based on WavPack 5.9.0, pack_dsd.c and unpack_dsd.c.
//! Copyright (c) 2013 - 2024 David Bryant. See COPYING.WavPack.
//!
//! A block holds bytes of eight samples, the first in the highest bit, one from each channel in
//! turn. They are stored as they are (mode 0), byte by byte with probabilities that go by the
//! channel's last byte (mode 1, "fast"), or bit by bit with an adaptive filter (mode 3, "high").
#[cfg(target_arch = "x86_64")]
mod fast;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod lanes;
mod vector;
#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
use arm as assembly;
#[cfg(target_arch = "arm")]
mod arm32;
#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
use x86 as assembly;

use super::encode::{field, header, seal};
use super::{DSD, FALSE_STEREO, FIRST, LAST, MONO};
use crate::flac::Md5;
use anyhow::{bail, ensure, Context, Result};
use std::fs::File;
use std::io::{BufWriter, Seek, Write};

/// The numbers of the fields that hold DSD audio and the MD5 of what wasn't a WAV.
pub(super) const AUDIO: usize = 14;
pub(super) const MD5: usize = 41;

/// Bits of the last byte that choose a table in the fast mode, at most.
const MOST_HISTORY: u32 = 5;
const MOST_TABLES: usize = 1 << MOST_HISTORY;
/// The most that the probabilities of a table may add up to, on average.
const MOST_PER_BIN: usize = 1280;
/// Codes above this one stand for runs of zeros in the stored probabilities.
const MOST_PROBABILITY: u8 = 0xa0;

const UP: i32 = 0x0100_00fe;
const DOWN: i32 = 0x0001_0000;
const DECAY: i32 = 8;
const ONE: i32 = 1 << 20;
const RATE_S: i32 = 20;
const FIRST_RATE: i32 = 6;

/// Too few bytes to be worth more than storing them.
const FEWEST: usize = 280;

/// Room beyond what is written.
const SPARE: usize = 16;
/// The most that the high mode writes for a byte of two channels: four bytes a bit, the last with
/// what is behind it.
const MOST_AFTER: usize = 16 * 4 + 4;

fn crc_step(crc: u32, byte: u8) -> u32 {
    crc.wrapping_mul(3).wrapping_add(byte as u32)
}

/// The decoder's side of the range coder. The range starts at `low` and goes on for `range` more.
struct Reader<'a> {
    src: &'a [u8],
    at: usize,
    low: u32,
    range: u32,
    /// How far into the range the coded value is.
    value: u32,
}
impl<'a> Reader<'a> {
    fn new(src: &'a [u8]) -> Result<Self> {
        let first = src.first_chunk::<4>().context("truncated DSD block")?;
        Ok(Self { src, at: 4, low: 0, range: u32::MAX, value: u32::from_be_bytes(*first) })
    }
    /// The next four bytes, without taking them. Past the end there are zeros: only damaged data
    /// gets there, and the checksum finds that out.
    #[inline(always)]
    fn ahead(&self) -> u32 {
        #[cold]
        fn end(src: &[u8], at: usize) -> u32 {
            (0..4).fold(0, |v, i| (v << 8) | src.get(at + i).copied().unwrap_or(0) as u32)
        }
        match self.src.get(self.at..self.at + 4) {
            Some(b) => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            None => end(self.src, self.at),
        }
    }
    /// Shifts out the leading bytes that both ends of the range agree on.
    #[inline(always)]
    fn settle(&mut self) {
        let bits = agreed(self.low, self.range);
        // Shifts of 64 bits are several instructions there. In halves, as all 32 bits may go.
        #[cfg(not(target_pointer_width = "64"))]
        {
            let half = bits / 2;
            self.value = self.value << half << half | if bits > 0 { self.ahead() >> (32 - bits) } else { 0 };
            self.low = self.low << half << half;
            self.range = !(!self.range << half << half);
        }
        #[cfg(target_pointer_width = "64")]
        {
            // The value is given from the range's start, so what is shifted out of both is 0.
            self.value = ((((self.value as u64) << 32 | self.ahead() as u64) << bits) >> 32) as u32;
            self.low = ((self.low as u64) << bits) as u32;
            self.range = (((self.range as u64) << bits) | ((1u64 << bits) - 1)) as u32;
        }
        self.at += bits as usize / 8;
    }
}

/// How many leading bits of the range's two ends are the same, by whole bytes.
#[inline(always)]
fn agreed(low: u32, range: u32) -> u32 {
    (low ^ low.wrapping_add(range)).leading_zeros() & !7
}

/// The encoder's side of it. What it writes goes past the end of `out` first, which must have
/// room for that.
struct Coder {
    low: u32,
    range: u32,
}
impl Coder {
    fn new() -> Self {
        Self { low: 0, range: u32::MAX }
    }
    /// Writes the bytes both ends agree on to `out` at `at`, and returns where the next go.
    #[inline(always)]
    fn settle(&mut self, out: &mut [u8], at: usize) -> usize {
        let bits = agreed(self.low, self.range);
        out[at..at + 4].copy_from_slice(&self.low.to_be_bytes());
        self.low = ((self.low as u64) << bits) as u32;
        self.range = (((self.range as u64) << bits) | ((1u64 << bits) - 1)) as u32;
        at + bits as usize / 8
    }
    /// Writes out all that is left.
    fn flush(&mut self, out: &mut [u8], at: usize) -> usize {
        self.range = 0;
        self.settle(out, at)
    }
}

/// A table of the fast mode: how likely each byte is after a certain one.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Bin {
    /// What the bytes before this one add up to, and in the low half the byte's own share.
    share: [u32; 256],
    total: u32,
    /// Where the bin's part of the lookup table starts.
    lookup: u32,
    /// The reciprocal of `total`, as `part` wants it.
    inverse: u64,
}
impl Bin {
    fn new(probabilities: &[u8; 256]) -> Self {
        let mut sum = 0;
        let share = probabilities.map(|p| {
            let before = sum;
            sum += p as u32;
            before << 16 | p as u32
        });
        Self { share, total: sum, inverse: u64::MAX / (sum as u64).max(1), lookup: 0 }
    }
    #[inline(always)]
    fn of(&self, byte: usize) -> (u32, u32) {
        (self.share[byte] >> 16, self.share[byte] & 0xffff)
    }
    /// `range / total`, by multiplication: exact, whatever the range.
    #[inline(always)]
    fn part(&self, range: u32) -> u32 {
        (((range as u64 + 1) as u128 * self.inverse as u128) >> 64) as u32
    }
}

fn read_probabilities(src: &mut &[u8], bins: usize) -> Result<Vec<[u8; 256]>> {
    let most = super::take(src, 1)?[0];
    let size = bins * 256;
    let flat = if most < 0xff {
        let mut flat = Vec::with_capacity(size);
        while flat.len() < size {
            match super::take(src, 1)?[0] {
                0 => bail!("incomplete DSD probabilities"),
                n if n > most => flat.resize((flat.len() + (n - most) as usize).min(size), 0),
                n => flat.push(n),
            }
        }
        ensure!(super::take(src, 1)?[0] == 0, "invalid DSD probabilities");
        flat
    } else {
        super::take(src, size)?.to_vec()
    };
    Ok(flat.as_chunks::<256>().0.to_vec())
}

/// The memory of a block's tables.
#[derive(Default)]
struct Tables(Vec<Bin>, Vec<u8>);

/// The fast mode's decoder, on its way through a block.
struct FastReader<'a> {
    bins: Vec<Bin>,
    lookup: Vec<u8>,
    r: Reader<'a>,
    /// What came before, by channel.
    last: [usize; 2],
    crc: u32,
}
impl<'a> FastReader<'a> {
    fn new(src: &'a [u8]) -> Result<Self> {
        Self::within(src, Tables::default())
    }
    /// With the memory of tables that aren't needed any more.
    fn within(mut src: &'a [u8], Tables(mut bins, mut lookup): Tables) -> Result<Self> {
        let history = super::take(&mut src, 1)?[0] as u32;
        ensure!(history <= MOST_HISTORY, "invalid DSD history");
        let count = 1 << history;
        bins.clear();
        bins.extend(read_probabilities(&mut src, count)?.iter().map(Bin::new));
        let sum: usize = bins.iter().map(|b| b.total as usize).sum();
        ensure!(sum <= count * MOST_PER_BIN, "oversized DSD probabilities");
        lookup.clear();
        lookup.reserve(sum);
        for bin in &mut bins {
            bin.lookup = lookup.len() as u32;
            for (byte, share) in bin.share.iter().enumerate() {
                lookup.resize(lookup.len() + (share & 0xffff) as usize, byte as u8);
            }
        }
        Ok(Self { bins, lookup, r: Reader::new(src)?, last: [0; 2], crc: u32::MAX })
    }
}

/// Decodes `N` channels of each of `W` blocks. Each byte waits for the one before it, so a block by
/// itself leaves the CPU idle half the time.
#[inline(always)]
fn read_fast<const N: usize, const W: usize>(blocks: &mut [FastReader; W], outs: &mut [&mut [u8]; W], len: usize) -> Result<()> {
    // Copies, which the compiler can keep in registers.
    let (mut low, mut range, mut value, mut at) = ([0; W], [0; W], [0; W], [0; W]);
    let (mut last, mut crc) = ([[0; N]; W], [0; W]);
    for (w, b) in blocks.iter().enumerate() {
        (low[w], range[w], value[w], at[w], crc[w]) = (b.r.low, b.r.range, b.r.value, b.r.at, b.crc);
        last[w].copy_from_slice(&b.last[..N]);
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
    let done = 0;
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    let mut done = 0;
    #[cfg(target_arch = "arm")]
    while arm32::fast::divides() && blocks.iter().all(|b| b.bins.len() == MOST_TABLES) {
        // So many frames can't go past the end of what there is to read.
        let n = (0..W).map(|w| blocks[w].r.src.len().saturating_sub(at[w]) / (8 * N)).min().unwrap_or(0).saturating_sub(2).min(len - done);
        if n < 32 {
            break;
        }
        for (w, b) in blocks.iter().enumerate() {
            let out = &mut outs[w][done * N..][..n * N];
            let mut r = arm32::fast::Reader {
                bins: b.bins.as_ptr(),
                text: b.lookup.as_ptr(),
                at: b.r.src[at[w]..].as_ptr(),
                out: out.as_mut_ptr(),
                low: low[w],
                range: range[w],
                value: value[w],
                last: [last[w][0], last[w][N - 1]],
            };
            // SAFETY: there is room for them.
            ensure!(unsafe { arm32::fast::read_fast::<N>(&mut r, n) }, "invalid DSD byte");
            at[w] = r.at as usize - b.r.src.as_ptr() as usize;
            (low[w], range[w], value[w]) = (r.low, r.range, r.value);
            last[w].copy_from_slice(&r.last[..N]);
            crc[w] = checksum(crc[w], out);
        }
        done += n;
    }
    #[cfg(target_arch = "aarch64")]
    while W == 2 && blocks.iter().all(|b| b.bins.len() == MOST_TABLES) {
        // So many frames can't go past the end of what there is to read.
        let n = (0..W).map(|w| blocks[w].r.src.len().saturating_sub(at[w]) / (8 * N)).min().unwrap_or(0).min(len - done + 1);
        if n < 32 {
            break;
        }
        let n = n - 1;
        // SAFETY: there is room for them.
        unsafe {
            let mut two: [arm::Reader; 2] = std::array::from_fn(|w| arm::Reader {
                bins: blocks[w].bins.as_ptr(),
                text: blocks[w].lookup.as_ptr(),
                at: blocks[w].r.src.as_ptr().add(at[w]),
                out: outs[w][done * N..][..n * N].as_mut_ptr(),
                low: low[w] as u64,
                size: range[w] as u64 + 1,
                value: value[w] as u64,
                last: [last[w][0], last[w][N - 1]],
            });
            ensure!(arm::read_fast::<N>(&mut two, n), "invalid DSD byte");
            for (w, r) in two.iter().enumerate() {
                at[w] = r.at.offset_from(blocks[w].r.src.as_ptr()) as usize;
                (low[w], range[w], value[w]) = (r.low as u32, (r.size - 1) as u32, r.value as u32);
                last[w].copy_from_slice(&r.last[..N]);
                crc[w] = checksum(crc[w], &outs[w][done * N..][..n * N]);
            }
        }
        done += n;
    }
    for i in done..len {
        for c in 0..N {
            for w in 0..W {
                let b = &blocks[w];
                let mut r = Reader { src: b.r.src, at: at[w], low: low[w], range: range[w], value: value[w] };
                let bin = &b.bins[last[w][c] & (b.bins.len() - 1)];
                let mut unit = bin.part(r.range);
                if unit == 0 || bin.total == 0 {
                    ensure!(bin.total != 0, "invalid DSD byte");
                    // From here on the value is whole again.
                    if r.src.len().saturating_sub(r.at) >= 4 {
                        r.value = r.ahead();
                        r.at += 4;
                    } else {
                        r.value = r.value.wrapping_add(r.low);
                    }
                    (r.low, r.range) = (0, u32::MAX);
                    unit = bin.part(u32::MAX);
                }
                let index = r.value / unit;
                ensure!(index < bin.total, "invalid DSD byte");
                let byte = b.lookup[(bin.lookup + index) as usize];
                let (before, share) = bin.of(byte as usize);
                let before = before * unit;
                r.low = r.low.wrapping_add(before);
                r.value -= before;
                r.range = share * unit - 1;
                r.settle();
                (at[w], low[w], range[w], value[w]) = (r.at, r.low, r.range, r.value);
                crc[w] = crc_step(crc[w], byte);
                last[w][c] = byte as usize;
                outs[w][i * N + c] = byte;
            }
        }
    }
    for (w, b) in blocks.iter_mut().enumerate() {
        (b.r.low, b.r.range, b.r.value, b.r.at, b.crc) = (low[w], range[w], value[w], at[w], crc[w]);
        b.last[..N].copy_from_slice(&last[w]);
    }
    Ok(())
}

fn start_table(rate: i32) -> [i32; 256] {
    let mut table = [0; 256];
    let (mut value, mut rate) = (0x80_8000i32, rate << 8);
    let sink = |value: &mut i32, times: i32| (0..times).for_each(|_| *value += (DOWN - *value) >> DECAY);
    sink(&mut value, (rate + 128) >> 8);
    for i in 0..128 {
        table[i] = value;
        table[255 - i] = 0x100_ffff - value;
        if value > 0x1_0000 {
            rate += (rate * RATE_S + 128) >> 8;
            sink(&mut value, (rate + 64) >> 7);
        }
    }
    table
}

/// The rate whose starting table is most like this one.
fn nearest_rate(table: &[i32; 256]) -> i32 {
    let error = |rate| -> i32 { start_table(rate).iter().zip(table).map(|(a, b)| (b - a).abs() >> 8).sum() };
    let mut least = error(0);
    let mut rate = 0;
    loop {
        let next = error(rate + 1);
        if next >= least {
            return rate;
        }
        least = next;
        rate += 1;
    }
}

/// The high mode's prediction for one channel.
#[derive(Clone, Copy, Default)]
struct Filter {
    /// Five smoothed versions of the signal, and the slope of the last.
    f1: i32,
    f2: i32,
    f3: i32,
    f4: i32,
    f5: i32,
    slope: i32,
    /// How much the slope counts.
    factor: i32,
    value: i32,
}
impl Filter {
    /// From five filters and the factor as a block has them.
    fn read(b: &[u8; 7]) -> Self {
        let f = |i: usize| (b[i] as i32) << 12;
        let factor = i16::from_le_bytes([b[5], b[6]]) as i32;
        Self { f1: f(0), f2: f(1), f3: f(2), f4: f(3), f5: f(4), slope: 0, factor, value: 0 }.predict()
    }
    fn bytes(&self) -> [u8; 7] {
        let f = |f: i32| (f >> 12) as u8;
        let [low, high] = (self.factor as i16).to_le_bytes();
        [f(self.f1), f(self.f2), f(self.f3), f(self.f4), f(self.f5), low, high]
    }
    #[inline(always)]
    fn predict(mut self) -> Self {
        self.value = (self.f1 - self.f5).wrapping_add(self.slope.wrapping_mul(self.factor) >> 2);
        self
    }
    /// Which probability is the next bit's.
    #[inline(always)]
    fn slot(&self) -> usize {
        (self.value >> 8) as usize & 255
    }
    /// Takes in a bit, given as 0 or -1.
    #[inline(always)]
    fn update(mut self, bit: i32) -> Self {
        let (above, below) = (self.value.wrapping_add(self.slope * 8), self.value.wrapping_sub(self.slope * 8));
        // Where the slope made a difference to the sign, it counts for more or less.
        self.factor += (((above ^ bit) >> 31) | 1) & ((above ^ below) >> 31);
        let target = bit & ONE;
        self.f1 += (target - self.f1) >> 6;
        self.f2 += (target - self.f2) >> 4;
        self.f3 += (self.f2 - self.f3) >> 4;
        self.f4 += (self.f3 - self.f4) >> 4;
        let slope = (self.f4 - self.f5) >> 4;
        self.f5 += slope;
        self.slope += (slope - self.slope) >> 3;
        self.predict()
    }
    /// After every byte.
    #[inline(always)]
    fn fade(mut self) -> Self {
        self.factor -= (self.factor + 512) >> 10;
        self.predict()
    }
}

fn learn(p: i32, bit: i32) -> i32 {
    p + ((DOWN + (bit & (UP - DOWN)) - p) >> DECAY)
}

/// Decodes a bit of one channel, as 0 or -1.
#[inline(always)]
fn read_bit(r: &mut Reader, table: &mut [i32; 256], f: Filter) -> (Filter, i32) {
    let p = &mut table[f.slot()];
    let part = (r.range >> 8) * (*p >> 16) as u32;
    let bit = -((r.value <= part) as i32);
    *p = learn(*p, bit);
    // For a 0 the range is what comes after the part.
    let after = !bit as u32 & (part + 1);
    r.low = r.low.wrapping_add(after);
    r.value -= after;
    r.range = if bit != 0 { part } else { r.range - after };
    if agreed(r.low, r.range) != 0 {
        r.settle();
    }
    (f.update(bit), bit)
}

/// The high mode's decoder, on its way through a block.
struct HighReader<'a> {
    table: [i32; 256],
    filters: [Filter; 2],
    r: Reader<'a>,
    crc: u32,
}
impl<'a> HighReader<'a> {
    fn new(mut src: &'a [u8], n: usize) -> Result<Self> {
        let head = super::take(&mut src, 2)?;
        ensure!(head[1] as i32 == RATE_S, "unknown DSD filter");
        let mut filters = [Filter::default(); 2];
        for f in &mut filters[..n] {
            *f = Filter::read(super::take(&mut src, 7)?.try_into()?);
        }
        Ok(Self { table: start_table(head[0] as i32), filters, r: Reader::new(src)?, crc: u32::MAX })
    }
    /// Decodes all of `out`.
    fn read<const N: usize>(&mut self, out: &mut [u8]) {
        // Copies, which the compiler can keep in registers.
        let Self { table, filters: [mut a, mut b], ref mut r, mut crc } = *self;
        let mut table = table;
        for out in out.as_chunks_mut::<N>().0 {
            let (mut first, mut second) = (0, 0);
            for _ in 0..8 {
                let bit;
                (a, bit) = read_bit(r, &mut table, a);
                first = first << 1 | (bit & 1);
                if N == 2 {
                    let bit;
                    (b, bit) = read_bit(r, &mut table, b);
                    second = second << 1 | (bit & 1);
                }
            }
            a = a.fade();
            out[0] = first as u8;
            crc = crc_step(crc, first as u8);
            if N == 2 {
                b = b.fade();
                out[1] = second as u8;
                crc = crc_step(crc, second as u8);
            }
        }
        self.crc = crc;
    }
}

fn read_high<const N: usize>(src: &[u8], out: &mut [u8]) -> Result<u32> {
    let mut r = HighReader::new(src, N)?;
    r.read::<N>(out);
    Ok(r.crc)
}

fn read_fast_alone<const N: usize>(src: &[u8], out: &mut [u8]) -> Result<u32> {
    let mut b = [FastReader::new(src)?];
    let len = out.len() / N;
    read_fast::<N, 1>(&mut b, &mut [out], len)?;
    Ok(b[0].crc)
}

/// The rate of a block's DSD in bytes for one of the block's sample rate, from its audio field.
pub(super) fn multiplier(field: &[u8]) -> Option<u32> {
    // No DSD is anywhere near 2 GHz.
    field.first().filter(|&&n| n < 16).map(|n| 1 << n)
}

/// Decodes a block's audio field into `out`, which holds all bytes of its `n` channels. Returns
/// their checksum.
pub(super) fn read(mut field: &[u8], out: &mut [u8], n: usize) -> Result<u32> {
    let head = super::take(&mut field, 2)?;
    match head[1] {
        0 => {
            ensure!(field.len() == out.len(), "invalid DSD block length");
            out.copy_from_slice(field);
            Ok(checksum(u32::MAX, out))
        }
        1 if n == 1 => read_fast_alone::<1>(field, out),
        1 => read_fast_alone::<2>(field, out),
        3 if n == 1 => read_high::<1>(field, out),
        3 => read_high::<2>(field, out),
        _ => bail!("unknown DSD mode"),
    }
}

/// How many blocks are decoded together that have their audio as `field` does, from `n` channels.
pub(super) fn together(field: &[u8], n: usize) -> usize {
    match field {
        #[cfg(target_arch = "x86_64")]
        [_, 1, ..] if (1..=2).contains(&n) && vector::can() => vector::L,
        [_, 1, ..] if (1..=2).contains(&n) => 2,
        [_, 3, ..] if (1..=2).contains(&n) && vector::can() => vector::L,
        _ => 1,
    }
}

/// Blocks' memory, kept for the next ones: new memory costs page faults, on Android above all.
#[derive(Default)]
pub(super) struct Pool(Vec<Vec<u8>>, Vec<Tables>, #[cfg(target_arch = "x86_64")] fast::Fast);
impl Pool {
    /// `len` bytes, of anything.
    fn take(&mut self, len: usize) -> Vec<u8> {
        let mut v = self.0.pop().unwrap_or_default();
        v.resize(len, 0);
        v
    }
    pub(super) fn held(&self) -> usize {
        self.0.len()
    }
    pub(super) fn put(&mut self, v: Vec<u8>) {
        if self.0.len() < 32 {
            self.0.push(v);
        }
    }
}

/// Decodes blocks that `together` puts together, up to as many as it says, given by their audio
/// fields and lengths in bytes. Returns their audio and its checksums, or nothing when one is
/// damaged or it wouldn't be faster than one after the other.
pub(super) fn read_together(blocks: &[(&[u8], usize)], n: usize, pool: &mut Pool) -> Option<Vec<(Vec<u8>, u32)>> {
    if n == 1 { read_some::<1>(blocks, pool) } else { read_some::<2>(blocks, pool) }
}
fn read_some<const N: usize>(blocks: &[(&[u8], usize)], pool: &mut Pool) -> Option<Vec<(Vec<u8>, u32)>> {
    if let [(field, len)] = blocks {
        // On a thread of its own, or left over.
        let mut out = pool.take(*len);
        return read(field, &mut out, N).ok().map(|crc| vec![(out, crc)]);
    }
    let mut outs: Vec<Vec<u8>> = blocks.iter().map(|b| pool.take(b.1)).collect();
    let shortest = blocks.iter().map(|b| b.1).min()? / N;
    let sums: Vec<u32> = match blocks {
        [(&[_, 1, ref a @ ..], _), (&[_, 1, ref b @ ..], _)] => {
            let [x, y] = [0; 2].map(|_| pool.1.pop().unwrap_or_default());
            let mut two = [FastReader::within(a, x).ok()?, FastReader::within(b, y).ok()?];
            let [a, b] = &mut outs[..] else { return None };
            read_fast::<N, 2>(&mut two, &mut [&mut a[..], &mut b[..]], shortest).ok()?;
            for (r, out) in two.iter_mut().zip([a, b]) {
                let rest = &mut out[shortest * N..];
                let len = rest.len() / N;
                read_fast::<N, 1>(std::array::from_mut(r), &mut [rest], len).ok()?;
            }
            let sums = two.iter().map(|r| r.crc).collect();
            pool.1.extend(two.map(|r| Tables(r.bins, r.lookup)));
            sums
        }
        #[cfg(target_arch = "x86_64")]
        _ if (3..=vector::L).contains(&blocks.len()) && blocks.iter().all(|b| matches!(b.0, [_, 1, ..])) => {
            if blocks.len() < fast::LEAST {
                // Two at a time.
                outs.into_iter().for_each(|v| pool.put(v));
                let mut all = Vec::with_capacity(blocks.len());
                for two in blocks.chunks(2) {
                    match two {
                        [(field, len)] => {
                            let mut out = pool.take(*len);
                            let crc = read(field, &mut out, N).ok()?;
                            all.push((out, crc));
                        }
                        _ => all.extend(read_some::<N>(two, pool)?),
                    }
                }
                return Some(all);
            }
            // Lanes that are left do the first block again, for nothing.
            let mut spare: Vec<Vec<u8>> = (blocks.len()..vector::L).map(|_| pool.take(shortest * N)).collect();
            let mut readers = Vec::with_capacity(vector::L);
            for l in 0..vector::L {
                let field = blocks.get(l).unwrap_or(&blocks[0]).0;
                readers.push(FastReader::within(&field[2..], pool.1.pop().unwrap_or_default()).ok()?);
            }
            let mut readers: [FastReader; vector::L] = readers.try_into().ok()?;
            let mut slices: Vec<&mut [u8]> = outs.iter_mut().chain(&mut spare).map(|o| &mut o[..]).collect();
            if !fast::read_fast::<N>(&mut readers, slices.as_mut_slice().try_into().ok()?, shortest, &mut pool.2) {
                return None;
            }
            for (r, out) in readers.iter_mut().zip(&mut outs) {
                let rest = &mut out[shortest * N..];
                let len = rest.len() / N;
                read_fast::<N, 1>(std::array::from_mut(r), &mut [rest], len).ok()?;
            }
            let sums = readers.iter().take(blocks.len()).map(|r| r.crc).collect();
            spare.into_iter().for_each(|v| pool.put(v));
            pool.1.extend(readers.map(|r| Tables(r.bins, r.lookup)));
            sums
        }
        _ if blocks.len() >= vector::WORTH && blocks.len() <= vector::L && blocks.iter().all(|b| matches!(b.0, [_, 3, ..])) => {
            // Lanes that are left do the first block again, for nothing.
            let mut spare: Vec<Vec<u8>> = (blocks.len()..vector::L).map(|_| pool.take(shortest * N)).collect();
            let mut readers = Vec::with_capacity(vector::L);
            for l in 0..vector::L {
                readers.push(HighReader::new(&blocks.get(l).unwrap_or(&blocks[0]).0[2..], N).ok()?);
            }
            let mut readers: [HighReader; vector::L] = readers.try_into().ok()?;
            let mut slices: Vec<&mut [u8]> = outs.iter_mut().chain(&mut spare).map(|o| &mut o[..]).collect();
            vector::read_high::<N>(&mut readers, slices.as_mut_slice().try_into().ok()?, shortest);
            for (r, out) in readers.iter_mut().zip(&mut outs) {
                r.read::<N>(&mut out[shortest * N..]);
            }
            let sums = readers.iter().take(blocks.len()).map(|r| r.crc).collect();
            spare.into_iter().for_each(|v| pool.put(v));
            sums
        }
        _ => return None,
    };
    Some(outs.into_iter().zip(sums).collect())
}

/// Probabilities from how often each byte comes: none above `MOST_PROBABILITY`, and none 0 for a
/// byte that does come.
fn probabilities(counts: &[u32; 256]) -> [u8; 256] {
    let most = *counts.iter().max().unwrap();
    let limit = MOST_PROBABILITY as u32;
    if most <= limit {
        return counts.map(|n| n as u8);
    }
    let mut divisor = ((most << 8) + (limit >> 1)) / limit;
    let scaled = |n: u32, divisor: u32| if n == 0 { 0 } else { (((n << 8) + (divisor >> 1)) / divisor).max(1) };
    while scaled(most, divisor) > limit {
        divisor += 1;
    }
    counts.map(|n| scaled(n, divisor) as u8)
}

fn write_probabilities(tables: &[[u8; 256]], out: &mut Vec<u8>) {
    let mut zeros = 0;
    let end_run = |zeros: &mut usize, out: &mut Vec<u8>| {
        while *zeros > 0 {
            let n = (*zeros).min((0xff - MOST_PROBABILITY) as usize);
            out.push(MOST_PROBABILITY + n as u8);
            *zeros -= n;
        }
    };
    for &p in tables.as_flattened() {
        if p == 0 {
            zeros += 1;
        } else {
            end_run(&mut zeros, out);
            out.push(p);
        }
    }
    end_run(&mut zeros, out);
    out.push(0);
}

/// How often each byte comes after each other one of its channel, of which only the bits in `mask`
/// count: they times 256, and the byte, are the place.
fn count_pairs<const N: usize>(data: &[u8], mask: u8) -> Box<[u32; MOST_TABLES * 256]> {
    let mut counts = Box::new([0; MOST_TABLES * 256]);
    let mut add = |place: usize| counts[place & (MOST_TABLES * 256 - 1)] += 1;
    let start = data.len().min(N);
    data[..start].iter().for_each(|&b| add(b as usize));
    let (last, bytes) = (&data[..data.len() - start], &data[start..]);
    let ((last, last_rest), (bytes, rest)) = (last.as_chunks::<8>(), bytes.as_chunks::<8>());
    // Eight places at a time, those of every second byte in the four quarters of a number.
    let (low, high) = (0x00ff_00ff_00ff_00ff_u64, u64::from_le_bytes([0, mask, 0, mask, 0, mask, 0, mask]));
    for (last, bytes) in last.iter().zip(bytes) {
        let (last, bytes) = (u64::from_le_bytes(*last), u64::from_le_bytes(*bytes));
        for places in [last << 8 & high | bytes & low, last & high | bytes >> 8 & low] {
            add(places as u16 as usize);
            add((places >> 16) as u16 as usize);
            add((places >> 32) as u16 as usize);
            add((places >> 48) as usize);
        }
    }
    for (last, byte) in last_rest.iter().zip(rest) {
        add(((last & mask) as usize) << 8 | *byte as usize);
    }
    counts
}

/// The fast mode's tables as the encoder wants them.
#[repr(C)]
struct Shares {
    /// The reciprocals of what the tables add up to, as in `Bin`.
    inverses: [u64; MOST_TABLES],
    /// By table and byte: in the high half what the bytes before this one add up to, in the low half
    /// the byte's own share.
    shares: [[u64; 256]; MOST_TABLES],
}

/// The fast mode's encoder in assembly, on its way through a block.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
struct Writer {
    tables: *const Shares,
    data: *const u8,
    out: *mut u8,
    /// As in `write_fast`.
    low: u64,
    size: u64,
}

/// What the fast mode needs to know of a block's data before it writes it.
struct FastPlan {
    tables: Box<Shares>,
    /// Which bits of the byte before choose the table.
    mask: usize,
    /// How many of the encoded bytes are the tables.
    head: usize,
    /// Fewer bytes than this are fewer than those of the best that can come after the tables.
    least: usize,
}
impl FastPlan {
    /// Appends the tables to `out`. None when there is too little data to be worth it.
    fn new<const N: usize>(data: &[u8], out: &mut Vec<u8>, memory: &mut Vec<Box<Shares>>) -> Option<Self> {
        let history = match data.len() {
            ..FEWEST => return None,
            ..560 => 0,
            ..1725 => 1,
            ..5000 => 2,
            ..14000 => 3,
            ..28000 => 4,
            _ => MOST_HISTORY,
        };
        let count = 1usize << history;
        let mask = count - 1;
        let counts = count_pairs::<N>(data, mask as u8);
        let counts = &counts.as_chunks::<256>().0[..count];
        let mut tables: Vec<[u8; 256]> = counts.iter().map(probabilities).collect();
        let mut sums: Vec<usize> = tables.iter().map(|t| t.iter().map(|&p| p as usize).sum()).collect();
        // The decoder's tables have a fixed size: the largest are halved until they fit.
        while sums.iter().sum::<usize>() > count * MOST_PER_BIN {
            let most = *sums.iter().max().unwrap();
            let i = sums.iter().position(|&s| s == most).unwrap();
            tables[i] = tables[i].map(|p| (p + 1) >> 1);
            sums[i] = tables[i].iter().map(|&p| p as usize).sum();
        }
        let start = out.len();
        out.extend([1, history as u8, MOST_PROBABILITY]);
        write_probabilities(&tables, out);
        // The range coder only ever loses against what the probabilities say.
        let mut bits = 0.0;
        for ((counts, table), &sum) in counts.iter().zip(&tables).zip(&sums) {
            for (&n, &p) in counts.iter().zip(table).filter(|c| *c.0 > 0) {
                bits += n as f64 * (sum as f64 / p as f64).log2();
            }
        }
        let head = out.len() - start;
        let mut to = memory.pop().unwrap_or_else(|| Box::new(Shares { inverses: [0; MOST_TABLES], shares: [[0; 256]; MOST_TABLES] }));
        for (i, table) in tables.iter().enumerate() {
            let mut sum = 0u64;
            for (share, &p) in to.shares[i].iter_mut().zip(table) {
                *share = sum << 32 | p as u64;
                sum += p as u64;
            }
            to.inverses[i] = u64::MAX / sum.max(1);
        }
        Some(Self { tables: to, mask, head, least: ((bits / 8.0) as usize).saturating_sub(SPARE) })
    }
}

/// Appends the fast mode's form of each of `W` blocks as long as each other. False when one of them
/// isn't smaller than its data, which is then to be known from it alone; what is appended is
/// anything.
#[inline(always)]
fn write_fast<const N: usize, const W: usize>(data: [&[u8]; W], plans: [&FastPlan; W], outs: [&mut Vec<u8>; W]) -> bool {
    let len = data[0].len();
    let limits: [usize; W] = std::array::from_fn(|w| outs[w].len() - plans[w].head + len - 10);
    let mut at: [usize; W] = std::array::from_fn(|w| outs[w].len());
    let outs = outs.map(|out| {
        out.resize(out.len() + len + SPARE, 0);
        out
    });
    // The range's start is in the high half, so that what is shifted out of it is gone, and its
    // size, which is one more than `Coder::range`, may be 1 << 32.
    let mut low = [0u64; W];
    let mut size = [1u64 << 32; W];
    let mut last = [[0usize; N]; W];
    let data = data.map(|d| d.as_chunks::<N>().0);
    let frames = data[0].len();
    // Frames, or fewer when one isn't smaller.
    macro_rules! frames {
        ($frames:expr) => {
            'all: for i in $frames {
                for c in 0..N {
                    for w in 0..W {
                        if at[w] >= limits[w] {
                            break 'all;
                        }
                        let plan = plans[w];
                        let byte = data[w][i][c];
                        let table = last[w][c] & plan.mask & (MOST_TABLES - 1);
                        let part = |size: u64| ((size as u128 * plan.tables.inverses[table] as u128) >> 64) as u64;
                        let mut unit = part(size[w]);
                        if unit == 0 {
                            outs[w][at[w]..at[w] + 4].copy_from_slice(&((low[w] >> 32) as u32).to_be_bytes());
                            at[w] += 4;
                            (low[w], size[w]) = (0, 1 << 32);
                            unit = part(size[w]);
                        }
                        // Both halves of the entry at once: the byte's own share of the range fits the low one.
                        let both = plan.tables.shares[table][byte as usize].wrapping_mul(unit);
                        let own = both as u32 as u64;
                        let start = low[w].wrapping_add(both - own);
                        let bits = (start ^ start.wrapping_add((own << 32).wrapping_sub(1))).leading_zeros() & !7;
                        outs[w][at[w]..at[w] + 8].copy_from_slice(&start.to_be_bytes());
                        (low[w], size[w]) = (start << bits, own << bits);
                        at[w] += bits as usize / 8;
                        last[w][c] = byte as usize;
                    }
                }
            }
        };
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let first = if W == 2 && plans.iter().all(|p| p.mask == MOST_TABLES - 1) && assembly::fast_encoding() {
        frames!(0..1.min(frames));
        let mut i = 1.min(frames);
        while (0..W).all(|w| at[w] < limits[w]) {
            // For so many there is room, whatever they are.
            let n = (0..2).map(|w| (outs[w].len() - at[w]) / (8 * N)).min().unwrap_or(0).min(frames - i + 1);
            if n < 32 {
                break;
            }
            let n = n - 1;
            // SAFETY: all of them have as much data, and there is some before `i`.
            unsafe {
                let mut b: [Writer; 2] = std::array::from_fn(|w| Writer {
                    tables: &raw const *plans[w].tables,
                    data: data[w].as_ptr().add(i).cast(),
                    out: outs[w].as_mut_ptr().add(at[w]),
                    low: low[w],
                    size: size[w],
                });
                assembly::write_fast::<N>(&mut b, n);
                i += n;
                for w in 0..2 {
                    at[w] = b[w].out.offset_from(outs[w].as_ptr()) as usize;
                    (low[w], size[w]) = (b[w].low, b[w].size);
                    last[w] = data[w][i - 1].map(usize::from);
                }
            }
        }
        i
    } else {
        0
    };
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let first = 0;
    frames!(first..frames);
    let mut smaller = true;
    for w in 0..W {
        outs[w][at[w]..at[w] + 4].copy_from_slice(&((low[w] >> 32) as u32).to_be_bytes());
        outs[w].truncate(at[w] + 4);
        smaller &= at[w] + 4 < limits[w];
    }
    smaller
}

/// What the high mode carries from block to block.
struct High {
    table: [i32; 256],
    filters: [Filter; 2],
}

/// Appends the high mode's form of `data`. False when that isn't smaller; `out` is then anything.
fn write_high<const N: usize>(data: &[u8], state: &mut Option<High>, out: &mut Vec<u8>) -> bool {
    if data.len() < FEWEST {
        return false;
    }
    let limit = out.len() + data.len() - 10;
    let rate = state.as_ref().map_or(FIRST_RATE, |s| nearest_rate(&s.table));
    out.extend([3, rate as u8, RATE_S as u8]);
    let state = state.get_or_insert_with(|| High { table: [0; 256], filters: [Filter::read(&[128, 128, 128, 128, 128, 0, 0]); 2] });
    state.table = start_table(rate);
    for f in &mut state.filters[..N] {
        // The decoder starts from what is written.
        let bytes = f.bytes();
        out.extend(bytes);
        *f = Filter::read(&bytes);
    }
    let start = out.len();
    out.resize(start.max(limit) + MOST_AFTER + SPARE, 0);
    let mut c = Coder::new();
    let at = if vector::can() {
        vector::write_high::<N>(data, state, &mut c, out, start, limit)
    } else {
        write_plain::<N>(data, state, &mut c, out, start, limit)
    };
    let end = c.flush(out, at);
    out.truncate(end);
    end < limit
}

/// Encodes a bit, given as 0 or -1, that takes the probability in `slot`.
#[inline(always)]
fn write_bit(c: &mut Coder, table: &mut [i32; 256], slot: u8, bit: i32, out: &mut [u8], at: usize) -> usize {
    let p = &mut table[slot as usize];
    let part = (c.range >> 8) * (*p >> 16) as u32;
    *p = learn(*p, bit);
    // `part` for a 1, and what comes after it for a 0.
    let zero = !bit as u32;
    c.low = c.low.wrapping_add(zero & (part + 1));
    c.range = (c.range & zero).wrapping_add(part ^ zero);
    if agreed(c.low, c.range) != 0 { c.settle(out, at) } else { at }
}

/// Encodes blocks of `N` channels until the end of `data` or `limit`, and returns where in `out` it
/// ended. The filters stop there too: the next block goes on from them.
fn write_plain<const N: usize>(data: &[u8], state: &mut High, c: &mut Coder, out: &mut [u8], mut at: usize, limit: usize) -> usize {
    for bytes in data.as_chunks::<N>().0 {
        if at >= limit {
            break;
        }
        for k in 0..8 {
            for (f, byte) in state.filters.iter_mut().zip(bytes) {
                let bit = -((byte >> (7 - k) & 1) as i32);
                at = write_bit(c, &mut state.table, f.slot() as u8, bit, out, at);
                *f = f.update(bit);
            }
        }
        for f in &mut state.filters[..N] {
            *f = f.fade();
        }
    }
    at
}

/// Encodes one stream of one or two channels.
#[derive(Default)]
pub(super) struct Packer {
    high: Option<High>,
    other: Vec<u8>,
    /// Memory for the fast mode's tables.
    tables: Vec<Box<Shares>>,
}
impl Packer {
    /// Puts a block's audio field for `data` into `out`, and returns the checksum. `power` is the
    /// `multiplier`'s.
    pub(super) fn pack(&mut self, data: &[u8], n: usize, power: u8, high: bool, out: &mut Vec<u8>) -> u32 {
        out.clear();
        out.push(power);
        self.other.clear();
        self.other.push(power);
        let better = match n {
            _ if !high => false,
            1 => write_high::<1>(data, &mut self.high, &mut self.other),
            _ => write_high::<2>(data, &mut self.high, &mut self.other),
        };
        let plan = if n == 1 { FastPlan::new::<1>(data, out, &mut self.tables) } else { FastPlan::new::<2>(data, out, &mut self.tables) };
        let mut smaller = false;
        if let Some(p) = plan {
            // At the same size it is the high mode's.
            if !better || out.len() + p.least < self.other.len() {
                smaller = match n {
                    1 => write_fast::<1, 1>([data], [&p], [out]),
                    _ => write_fast::<2, 1>([data], [&p], [out]),
                };
            }
            self.tables.push(p.tables);
        }
        if better && (!smaller || self.other.len() <= out.len()) {
            std::mem::swap(out, &mut self.other);
        } else if !smaller {
            store(data, power, out);
        }
        checksum(u32::MAX, data)
    }
    /// The fast mode for two blocks of the same length: as `pack` for each, in less time, as the CPU
    /// can go on with one while it waits for the other.
    fn pack_two(&mut self, data: [&[u8]; 2], n: usize, power: u8, outs: [&mut Vec<u8>; 2]) -> [u32; 2] {
        let [a, b] = outs;
        let mut plan = |data: &[u8], out: &mut Vec<u8>| {
            out.clear();
            out.push(power);
            if n == 1 { FastPlan::new::<1>(data, out, &mut self.tables) } else { FastPlan::new::<2>(data, out, &mut self.tables) }
        };
        let plans = (plan(data[0], a), plan(data[1], b));
        let done = match &plans {
            (Some(p), Some(q)) if n == 1 => write_fast::<1, 2>(data, [p, q], [a, b]),
            (Some(p), Some(q)) => write_fast::<2, 2>(data, [p, q], [a, b]),
            _ => false,
        };
        self.tables.extend([plans.0, plans.1].into_iter().flatten().map(|p| p.tables));
        if !done {
            return [self.pack(data[0], n, power, false, a), self.pack(data[1], n, power, false, b)];
        }
        data.map(|d| checksum(u32::MAX, d))
    }
}

fn store(data: &[u8], power: u8, out: &mut Vec<u8>) {
    out.clear();
    out.extend([power, 0]);
    out.extend(data);
}

/// `crc_step` for all of `data`.
fn checksum(mut sum: u32, data: &[u8]) -> u32 {
    // Eight at a time, so that no step waits for the last: bytes by twos, then by fours, each
    // in a part of the same number.
    let (groups, rest) = data.as_chunks::<8>();
    for g in groups {
        let g = u64::from_le_bytes(*g);
        let twos = (g & 0x00ff_00ff_00ff_00ff) * 3 + (g >> 8 & 0x00ff_00ff_00ff_00ff);
        let fours = (twos & 0x0000_ffff_0000_ffff) * 9 + (twos >> 16 & 0x0000_ffff_0000_ffff);
        sum = sum.wrapping_mul(6561).wrapping_add(fours as u32 * 81 + (fours >> 32) as u32);
    }
    super::sum3(sum, rest.iter().map(|&b| b as u32))
}

/// The header of the DFF that a file is said to come from, so that `wvunpack` makes one.
fn dff_header(layout: &[i32], rate: u32, bytes: u64) -> Vec<u8> {
    let chunk = |id: &[u8; 4], body: &[u8]| [&id[..], &(body.len() as u64).to_be_bytes(), body].concat();
    let mut channels = (layout.len() as u16).to_be_bytes().to_vec();
    for (i, &speaker) in layout.iter().enumerate() {
        let id = match speaker {
            0 if layout.len() == 2 => "SLFT".into(),
            1 if layout.len() == 2 => "SRGT".into(),
            0 => "MLFT".into(),
            1 => "MRGT".into(),
            2 => "C   ".into(),
            3 => "LFE ".into(),
            4 => "LS  ".into(),
            5 => "RS  ".into(),
            _ => format!("C{i:03}"),
        };
        channels.extend(id.bytes());
    }
    let properties = [
        &b"SND "[..],
        &chunk(b"FS  ", &(rate * 8).to_be_bytes()),
        &chunk(b"CHNL", &channels),
        &chunk(b"CMPR", b"DSD \x0enot compressed\0"),
    ]
    .concat();
    let mut h = [&b"DSD "[..], &chunk(b"FVER", &[1, 5, 0, 0]), &chunk(b"PROP", &properties), b"DSD ", &bytes.to_be_bytes()].concat();
    let size = h.len() as u64 + bytes + bytes % 2;
    h.splice(..0, [&b"FRM8"[..], &size.to_be_bytes()].concat());
    h
}

struct Stream {
    channels: usize,
    packer: Packer,
}

/// A stream's data for a block, as it is to be encoded.
struct Part {
    data: Vec<u8>,
    n: usize,
    flags: u32,
}
impl Part {
    fn new(all: &[u8], place: std::ops::Range<usize>, channels: usize, offset: usize, n: usize, mut data: Vec<u8>) -> Self {
        let all = &all[place.start * channels..place.end * channels];
        match n {
            _ if n == channels => data.extend_from_slice(all),
            1 => data.extend(all.iter().skip(offset).step_by(channels)),
            _ => {
                data.resize(all.len() / channels * 2, 0);
                for (out, f) in data.as_chunks_mut::<2>().0.iter_mut().zip(all.chunks_exact(channels)) {
                    *out = [f[offset], f[offset + 1]];
                }
            }
        }
        if n == 1 {
            Self { data, n, flags: MONO }
        } else if data.as_chunks::<2>().0.iter().all(|f| f[0] == f[1]) {
            Self { data: data.into_iter().step_by(2).collect(), n: 1, flags: FALSE_STEREO }
        } else {
            Self { data, n, flags: 0 }
        }
    }
}

/// Writes a DSD file: that of `wavpack --no-threads` given a plain DFF, byte for byte but for the
/// length, which only the first block has here.
pub struct Encoder {
    out: BufWriter<File>,
    streams: Vec<Stream>,
    layout: Vec<i32>,
    mask: u32,
    /// Bytes a second for each channel, and as the blocks have it: a code and a power of two.
    rate: u32,
    base_rate: u32,
    rate_code: u32,
    power: u8,
    high: bool,
    /// Bytes for each channel in a block.
    block: usize,
    buffer: Vec<u8>,
    index: u64,
    first: Vec<u8>,
    hash: Md5,
    pool: Pool,
}
impl Encoder {
    /// `rate`: bytes a second for each channel, an eighth of the DSD rate. `layout` is in WAV
    /// order and `mask` its speakers. `high`: smaller files, for much more work.
    pub fn new(file: File, layout: &[i32], mask: u32, rate: u32, high: bool) -> Result<Self> {
        let channels = layout.len();
        ensure!((1..=32).contains(&channels) && (1..1 << 24).contains(&rate), "invalid DSD format");
        let known = super::RATES.iter().enumerate().rev().find(|&(_, &r)| rate % r == 0 && (rate / r).is_power_of_two());
        let (rate_code, base_rate) = known.map_or((15, rate), |(i, &r)| (i as u32, r));
        let mut block = if base_rate % 7 == 0 { 44100 } else { 48000 };
        if high {
            block /= 2;
        }
        if channels == 1 {
            block *= 2;
        }
        while block > 12000 && block * channels > 300_000 {
            block /= 2;
        }
        Ok(Self {
            out: BufWriter::new(file),
            streams: super::encode::pairs(layout).into_iter().map(|channels| Stream { channels, packer: Packer::default() }).collect(),
            layout: layout.to_vec(),
            mask,
            rate,
            base_rate,
            rate_code,
            power: (rate / base_rate).ilog2() as u8,
            high,
            block,
            buffer: Vec::new(),
            index: 0,
            first: Vec::new(),
            hash: Md5::new(),
            pool: Pool::default(),
        })
    }
    /// Takes bytes of the channels in turn, the first sample in the highest bit.
    pub fn write(&mut self, dsd: &[u8]) -> Result<()> {
        let channels = self.layout.len();
        ensure!(dsd.len() % channels == 0, "incomplete DSD frame");
        self.hash.update(dsd);
        self.buffer.extend_from_slice(dsd);
        let mut done = 0;
        // As many blocks as `Packer::pack_two` takes, but the last are up to one and a half long.
        let two = !self.high;
        while self.buffer.len() / channels - done >= self.block * (1 + two as usize) + self.block / 2 {
            let next = done + self.block;
            if two {
                self.groups(&[done..next, next..next + self.block])?;
                done = next + self.block;
            } else {
                self.groups(&[done..next])?;
                done = next;
            }
        }
        self.buffer.drain(..done * channels);
        Ok(())
    }
    /// Encodes one stretch of the buffer or two, which have the same length.
    fn groups(&mut self, places: &[std::ops::Range<usize>]) -> Result<()> {
        let mut streams = Vec::new();
        let mut offset = 0;
        for stream in &mut self.streams {
            let parts: Vec<Part> = places.iter().map(|p| Part::new(&self.buffer, p.clone(), self.layout.len(), offset, stream.channels, self.pool.take(0))).collect();
            offset += stream.channels;
            let mut audio: Vec<Vec<u8>> = parts.iter().map(|_| self.pool.take(0)).collect();
            let sums: Vec<u32> = match (&parts[..], &mut audio[..]) {
                ([a, b], [x, y]) if a.n == b.n && !self.high => stream.packer.pack_two([&a.data, &b.data], a.n, self.power, [x, y]).into(),
                _ => parts.iter().zip(&mut audio).map(|(p, out)| stream.packer.pack(&p.data, p.n, self.power, self.high, out)).collect(),
            };
            let mut blocks = Vec::new();
            for ((part, audio), crc) in parts.into_iter().zip(audio).zip(sums) {
                blocks.push((part.flags, audio, crc));
                self.pool.put(part.data);
            }
            streams.push(blocks);
        }
        for (i, place) in places.iter().enumerate() {
            for (k, stream) in streams.iter().enumerate() {
                let (flags, audio, crc) = &stream[i];
                self.block(place.len(), k, *flags, audio, *crc)?;
            }
        }
        streams.into_iter().flatten().for_each(|b| self.pool.put(b.1));
        Ok(())
    }
    /// Writes the block of stream `k`.
    fn block(&mut self, frames: usize, k: usize, flags: u32, audio: &[u8], crc: u32) -> Result<()> {
        let first = k == 0;
        // The samples' size in bits is always given as 7.
        let mut flags = flags | DSD | 7 << 18 | self.rate_code << 23;
        if first {
            flags |= FIRST;
        }
        let last = k + 1 == self.streams.len();
        if last {
            flags |= LAST;
        }
        let mut b = header(self.index, frames, flags, crc);
        if first && self.index == 0 {
            field(&mut b, 40, b"dff");
            field(&mut b, 35, &dff_header(&self.layout, self.rate, 0));
        }
        if self.rate_code == 15 {
            field(&mut b, 39, &self.base_rate.to_le_bytes()[..3]);
        }
        if first {
            if let Some(layout) = super::encode::layout_field(self.layout.len(), self.mask) {
                field(&mut b, 13, &layout);
            }
            if self.index == 0 {
                field(&mut b, 37, &[if self.high { 8 } else { 0 }, 0, 8]);
            }
            // From a DFF: its number, and that the first sample is in the highest bit.
            field(&mut b, 42, &[3, 0x20]);
        }
        field(&mut b, AUDIO as u8, audio);
        if self.index == 0 && first {
            self.first = b.clone();
        }
        seal(&mut b, 0);
        self.out.write_all(&b)?;
        if last {
            self.index += frames as u64;
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<()> {
        let channels = self.layout.len();
        let mut done = 0;
        let end = self.buffer.len() / channels;
        while end - done >= self.block + self.block / 2 {
            self.groups(&[done..done + self.block])?;
            done += self.block;
        }
        if end - done > self.block {
            let half = done + (end - done) / 2;
            self.groups(&[done..half])?;
            done = half;
        }
        if end > done {
            self.groups(&[done..end])?;
        }
        ensure!(self.index > 0 && self.index < 256 * u32::MAX as u64, "invalid DSD length");
        let mut tail = header(0, 0, 0, 0);
        field(&mut tail, MD5 as u8, &self.hash.finalize());
        seal(&mut tail, 0);
        self.out.write_all(&tail)?;
        self.out.rewind()?;
        // Header, extension field and the field's own start come before the DFF's header.
        let start = 32 + 6 + 2;
        let wrapper = dff_header(&self.layout, self.rate, self.index * channels as u64);
        self.first[start..start + wrapper.len()].copy_from_slice(&wrapper);
        seal(&mut self.first, self.index);
        self.out.write_all(&self.first)?;
        self.out.flush()?;
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn tests_agree(data: &[u8]) {
    fn check<const N: usize>(data: &[u8], limit: usize) {
        if !vector::can() {
            return;
        }
        let start = || High { table: start_table(FIRST_RATE), filters: [Filter::read(&[128, 100, 128, 7, 128, 9, 1]); 2] };
        let (mut a, mut b) = (start(), start());
        let (mut c, mut d) = (Coder::new(), Coder::new());
        let (mut out, mut other) = (vec![0; data.len() * 2], vec![0; data.len() * 2]);
        let at = write_plain::<N>(data, &mut a, &mut c, &mut out, 0, limit);
        assert_eq!(at, vector::write_high::<N>(data, &mut b, &mut d, &mut other, 0, limit));
        assert!(out[..at] == other[..at] && a.table == b.table && (c.low, c.range) == (d.low, d.range));
        for (f, g) in a.filters[..N].iter().zip(&b.filters) {
            assert_eq!((f.bytes(), f.slope, f.value, f.f1), (g.bytes(), g.slope, g.value, g.f1));
        }
    }
    for limit in [1, 1000, 12_345, usize::MAX] {
        check::<1>(data, limit);
        check::<2>(data, limit);
    }
}

/// Has this thread's tests do without AVX-512, or not any more.
#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn tests_narrow(on: bool) {
    x86::lanes::NARROW.set(on);
}
