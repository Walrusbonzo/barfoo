// Ported from the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd): its reading of
// access units, major syncs, substreams, blocks, filters and matrices, and its decoding of them.
// Changed for barfoo: MLP alone (no TrueHD), no diagnostics, damaged data never stops it.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! MLP (Meridian Lossless Packing), the lossless format of DVD-Audio.
//!
//! The stream is a row of access units, each worth 40 samples per channel at 44.1 and 48 kHz (80
//! and 160 at the higher rates). Now and then one holds a major sync with the format, and only
//! there can decoding begin. A unit has one or two substreams: with two, the first has the
//! channels of a stereo mix, and the second the others with the matrices that make the full set
//! out of all of them. barfoo always decodes the full set.
//!
//! A substream's samples come in blocks: for each channel a residual (Huffman code and low bits),
//! which goes through a predictor of up to eight past outputs and four past errors. Then each
//! matrix replaces a channel by a sum of all of them and of two channels of noise.

mod bits;
#[cfg(test)]
pub mod tests;
#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod fast;
#[cfg(target_arch = "x86_64")]
mod x86;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
use bits::sums;
use bits::{crc16, crc8_bits, Bits};
#[cfg(target_arch = "aarch64")]
use arm::sums;
#[cfg(target_arch = "x86_64")]
use x86::sums;

/// The four bytes that open a major sync, four bytes into an access unit.
pub const SYNC: [u8; 4] = [0xf8, 0x72, 0x6f, 0xbb];

/// Most samples per channel in an access unit.
const MAX_UNIT: usize = 160;
/// Channels of a DVD-Audio stream at most, and with the two of noise that the matrices see.
const MAX_CHANNELS: usize = 6;
const ROW: usize = MAX_CHANNELS + 2;
const MAX_MATRICES: usize = 16;

/// Samples that decoding may write past the unit's own, for a moment.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const SPARE: usize = fast::SPARE;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const SPARE: usize = 0;

/// Why an access unit gives no audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The data is damaged: nothing more until the next restart point.
    Damaged(&'static str),
    /// No restart point was seen yet since the start, a seek or damage.
    Waiting,
    /// The stream is sound but of a kind barfoo doesn't decode.
    Unsupported(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Damaged(what) => write!(f, "damaged MLP data: {what}"),
            Error::Waiting => f.write_str("no MLP restart point yet"),
            Error::Unsupported(what) => write!(f, "MLP with {what} isn't supported"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

/// What a major sync says of the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    /// 16, 20 or 24.
    pub bits: u8,
    /// DVD-Audio's channel assignment, see `dvda::channel_order`.
    pub assignment: u8,
    substreams: usize,
}

impl Format {
    /// Samples per channel in each access unit.
    pub fn unit(&self) -> usize {
        40 * (self.rate as usize / 44100)
    }

    pub fn channels(&self) -> usize {
        crate::dvda::channel_order(self.assignment).len()
    }

    /// The major sync at the start of `d`, whose length is `SYNC_BYTES`.
    fn read(d: &[u8]) -> Result<Format> {
        let d = d.get(..SYNC_BYTES).ok_or(Error::Damaged("a major sync is cut short"))?;
        if crc16(&d[..SYNC_BYTES - 2]) != u16::from_be_bytes([d[SYNC_BYTES - 2], d[SYNC_BYTES - 1]]) {
            return Err(Error::Damaged("a major sync's checksum"));
        }
        let bits = |code: u8| match code {
            0..=2 => Some(16 + 4 * code),
            _ => None,
        };
        let rate = |code: u8| match code {
            0..=2 => Some(48000 << code),
            8..=10 => Some(44100 << (code - 8)),
            _ => None,
        };
        let (Some(first), Some(hz)) = (bits(d[4] >> 4), rate(d[5] >> 4)) else {
            return Err(Error::Unsupported("this rate or number of bits"));
        };
        if rate(d[5] & 15).is_some_and(|second| second != hz) {
            return Err(Error::Unsupported("two sample rates"));
        }
        let assignment = d[7] & 0x1f;
        if assignment > 20 {
            return Err(Error::Unsupported("this channel assignment"));
        }
        let substreams = (d[16] >> 4) as usize;
        if !(1..=2).contains(&substreams) {
            return Err(Error::Unsupported("this number of substreams"));
        }
        Ok(Format { rate: hz, bits: bits(d[4] & 15).map_or(first, |second| second.max(first)), assignment, substreams })
    }
}

const SYNC_BYTES: usize = 28;

/// A matrix: channel `dest` becomes the sum of every channel times its number in `coeffs`, in
/// 1/16384, plus a bit of the stream.
#[derive(Clone, Copy, Default)]
struct Matrix {
    dest: usize,
    /// Which of a row's bypassed bits is its own; `NO_BIT`, which is never set, for none.
    bit: u32,
    /// The channels whose number isn't zero, `terms` of them, and those numbers.
    terms: usize,
    from: [u8; ROW],
    coeffs: [i32; ROW],
}

const NO_BIT: u32 = 15;

/// How one channel's residual is stored and predicted.
#[derive(Clone, Copy)]
struct Channel {
    /// Past outputs' and past errors' coefficients, zero beyond the filters' orders.
    a: [i32; 8],
    b: [i32; 4],
    orders: [usize; 2],
    shifts: [u32; 2],
    /// Past outputs and errors, the newest first.
    outputs: [i32; 8],
    errors: [i32; 4],
    offset: i32,
    /// Which Huffman table, 0 for none.
    huffman: usize,
    lsbs: u32,
    /// `errors` came from a header, for `fast`.
    given: bool,
}

impl Default for Channel {
    fn default() -> Self {
        Channel { a: [0; 8], b: [0; 4], orders: [0; 2], shifts: [0; 2], outputs: [0; 8], errors: [0; 4], offset: 0, huffman: 0, lsbs: 24, given: false }
    }
}

/// Which parameters a block header may change: the bits of its `guards` byte.
mod guard {
    pub const GUARDS: u8 = 1;
    pub const OFFSET: u8 = 1 << 1;
    pub const FILTER_B: u8 = 1 << 2;
    pub const FILTER_A: u8 = 1 << 3;
    pub const QUANTISER: u8 = 1 << 4;
    pub const SHIFT: u8 = 1 << 5;
    pub const MATRICES: u8 = 1 << 6;
    pub const BLOCK_SIZE: u8 = 1 << 7;
}

/// A substream's state between blocks, all of it set anew by a restart header.
#[derive(Clone)]
struct Substream {
    /// A restart header was read, and nothing went wrong since.
    ready: bool,
    /// The channels it holds, and the last one its matrices work on.
    min: usize,
    max: usize,
    last: usize,
    noise_shift: u32,
    seed: u32,
    protected: bool,
    /// Where each channel goes in the stream's channel order.
    places: [usize; MAX_CHANNELS],
    guards: u8,
    block: usize,
    matrices: [Matrix; MAX_MATRICES],
    matrix_count: usize,
    /// How many of the matrices take a bit of the stream, and whether any takes noise.
    bypass: u32,
    noisy: bool,
    /// Samples since the noise was last made: nobody asked for it.
    quiet: usize,
    output_shift: [i32; ROW],
    quantiser: [u32; ROW],
    channels: [Channel; MAX_CHANNELS],
    /// The outputs folded together, for the next restart header's check.
    check: u32,
    /// For `fast`, which keeps the past itself: a header came, a restart header came.
    changed: bool,
    #[cfg_attr(not(any(target_arch = "x86_64", target_arch = "aarch64")), allow(dead_code))]
    fresh: bool,
}

impl Default for Substream {
    fn default() -> Self {
        Substream {
            ready: false,
            min: 0,
            max: 0,
            last: 0,
            noise_shift: 0,
            seed: 0,
            protected: false,
            places: [0; MAX_CHANNELS],
            guards: 0xff,
            block: 8,
            matrices: [Matrix::default(); MAX_MATRICES],
            matrix_count: 0,
            bypass: 0,
            noisy: false,
            quiet: 0,
            output_shift: [0; ROW],
            quantiser: [0; ROW],
            channels: [Channel::default(); MAX_CHANNELS],
            check: 0,
            changed: true,
            fresh: true,
        }
    }
}

/// An access unit's samples, a row for each moment: the channels, then the noise.
type Rows = [[i32; ROW]; MAX_UNIT];

/// Room for the past outputs and errors of two channels' predictors, the newest first: filled from
/// the back.
struct Past {
    outputs: [[i32; 2]; MAX_UNIT + 8],
    errors: [[i32; 2]; MAX_UNIT + 4],
}

pub struct Decoder {
    format: Option<Format>,
    substreams: [Substream; 2],
    rows: Box<Rows>,
    past: Box<Past>,
    /// Each row's bypassed bits for the block being read, the last matrix's lowest.
    bypassed: Box<[u16; MAX_UNIT]>,
    /// The output channel for each place in the stream's channel order.
    slots: [usize; MAX_CHANNELS],
    /// The samples since the restart header before didn't match the check in the last one read.
    mismatch: bool,
    /// The way for this processor, when there is one.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fast: Option<Box<fast::Fast>>,
    /// Decode substreams whose checksum is wrong, to test what damaged data does.
    #[cfg(test)]
    unchecked: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Decoder {
            format: None,
            substreams: Default::default(),
            rows: Box::new([[0; ROW]; MAX_UNIT]),
            past: Box::new(Past { outputs: [[0; 2]; MAX_UNIT + 8], errors: [[0; 2]; MAX_UNIT + 4] }),
            bypassed: Box::new([0; MAX_UNIT]),
            slots: [0; MAX_CHANNELS],
            mismatch: false,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            fast: fast::Fast::new(),
            #[cfg(test)]
            unchecked: false,
        }
    }

    /// The format in the last major sync, once there was one.
    pub fn format(&self) -> Option<Format> {
        self.format
    }

    /// Forget what came before, for data from elsewhere in the stream.
    pub fn reset(&mut self) {
        self.substreams.iter_mut().for_each(|s| s.ready = false);
        self.mismatch = false;
    }

    /// Did the last unit show, by the encoder's own check, that audio already given was wrong?
    pub fn mismatched(&mut self) -> bool {
        std::mem::take(&mut self.mismatch)
    }

    /// Decode an access unit, adding its samples to `out`: interleaved, left-justified, the
    /// channels in the order of their FFmpeg ids. Gives the number of samples per channel, which
    /// is less than `Format::unit` where the stream ends. After an error `out` is as it was.
    pub fn decode(&mut self, unit: &[u8], out: &mut Vec<i32>) -> Result<usize> {
        let before = out.len();
        let got = self.unit(unit, out);
        if got.is_err() {
            out.truncate(before);
            self.reset();
        }
        got
    }

    fn unit(&mut self, unit: &[u8], out: &mut Vec<i32>) -> Result<usize> {
        const SHORT: Error = Error::Damaged("an access unit is cut short");
        let head = unit.get(..4).ok_or(SHORT)?;
        let len = 2 * ((head[0] as usize & 15) << 8 | head[1] as usize);
        let unit = unit.get(..len).ok_or(SHORT)?;
        let mut at = 4;
        let sync = unit.get(4..8) == Some(&SYNC[..]);
        let format = match self.format {
            _ if sync => {
                at += SYNC_BYTES;
                Format::read(&unit[4..])?
            }
            Some(f) => f,
            None => return Err(Error::Waiting),
        };
        let directory = unit.get(at..at + 2 * format.substreams).ok_or(SHORT)?;
        let parity = head.iter().chain(directory).fold(0, |p, b| p ^ b);
        if (parity ^ parity >> 4) & 15 != 15 {
            return Err(Error::Damaged("an access unit's parity"));
        }
        // Only now is the sync known to be one.
        if self.format != Some(format) {
            self.format = Some(format);
            self.reset();
            let order = crate::dvda::channel_order(format.assignment);
            for (slot, id) in self.slots.iter_mut().zip(order) {
                *slot = order.iter().filter(|other| *other < id).count();
            }
        }
        let segments = &unit[at + directory.len()..];
        let channels = format.channels();
        let (mut from, mut dropped) = (0, 0);
        let start = out.len();
        out.resize(start + format.unit() * channels + SPARE, 0);
        for (n, entry) in directory.chunks_exact(2).enumerate() {
            let entry = u16::from_be_bytes([entry[0], entry[1]]);
            if entry & 0x8000 != 0 {
                return Err(Error::Damaged("a substream's directory entry"));
            }
            let to = 2 * (entry as usize & 0xfff);
            let segment = segments.get(from..to).ok_or(Error::Damaged("a substream's length"))?;
            from = to;
            let output = (n + 1 == format.substreams).then(|| &mut out[start..]);
            dropped = self.segment(n, segment, entry & 0x2000 != 0, &format, output)?;
        }
        let kept = format.unit() - dropped.min(format.unit());
        out.truncate(start + kept * channels);
        Ok(kept)
    }

    /// Decode a substream's part of an access unit. The last substream has the matrices, and
    /// gives the `output`. Returns how many samples at the end are only there to fill the unit.
    fn segment(&mut self, n: usize, data: &[u8], checked: bool, format: &Format, mut output: Option<&mut [i32]>) -> Result<usize> {
        let mut data = data;
        if checked {
            let (body, stored) = data.split_at_checked(data.len().wrapping_sub(2)).ok_or(Error::Damaged("a substream is cut short"))?;
            let (parity, crc) = sums(body);
            #[cfg(test)]
            let stored = if self.unchecked { &[parity ^ 0xa9, crc] } else { stored };
            if [parity ^ 0xa9, crc] != *stored {
                return Err(Error::Damaged("a substream's checksum"));
            }
            data = body;
        }
        let s = &mut self.substreams[n];
        let mut bits = Bits::new(data);
        let mut done = 0;
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if let Some(fast) = &mut self.fast {
            fast.load(data);
        }
        loop {
            if bits.flag() {
                if bits.flag() {
                    let check = s.restart(&mut bits, format.channels())?;
                    self.mismatch |= output.is_some() && check;
                }
                if !s.ready {
                    return Err(Error::Waiting);
                }
                s.header(&mut bits)?;
            }
            if !s.ready {
                return Err(Error::Waiting);
            }
            let to = done + s.block;
            if to > format.unit() {
                return Err(Error::Damaged("a block runs past its access unit"));
            }
            if s.protected {
                // How many bits the block has. Reading them tells as much.
                bits.skip(16);
            }
            if bits.overran() {
                return Err(Error::Damaged("a substream ends too early"));
            }
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            if let Some(fast) = &mut self.fast {
                let output = output.as_deref_mut().map(|out| (out, format.channels()));
                fast::block(s, n, fast, &mut bits, done, to - done, output, &self.slots)?;
                done = to;
                if bits.flag() {
                    break;
                }
                continue;
            }
            let rows = &mut self.rows[done..to];
            let bypassed = &mut self.bypassed[..to - done];
            s.residuals(&mut bits, rows, bypassed)?;
            if s.protected {
                bits.skip(8);
            }
            if bits.overran() {
                return Err(Error::Damaged("a substream ends too early"));
            }
            s.predict(rows, &mut self.past);
            if let Some(out) = output.as_deref_mut() {
                s.rematrix(rows, bypassed);
                let channels = format.channels();
                s.deliver(rows, &mut out[done * channels..to * channels], &self.slots)?;
            }
            done = to;
            if bits.flag() {
                break;
            }
        }
        if done != format.unit() {
            return Err(Error::Damaged("an access unit lacks samples"));
        }
        // At the end of a stream there is a mark, with the number of samples too many.
        bits.align16();
        if bits.left() >= 32 && bits.peek(18) == 0x348d3 {
            bits.skip(18);
            if bits.flag() {
                return Ok(bits.get(13) as usize);
            }
        }
        Ok(0)
    }
}

impl Substream {
    /// Read a restart header. Says whether the samples before it fail its check.
    fn restart(&mut self, bits: &mut Bits, channels: usize) -> Result<bool> {
        let start = bits.at();
        if bits.get(14) != 0x31ea {
            return Err(Error::Damaged("a restart header's mark"));
        }
        bits.skip(16);
        let mut new = Substream { min: bits.get(4) as usize, max: bits.get(4) as usize, last: bits.get(4) as usize, ..Default::default() };
        if new.min > new.max || new.max > new.last || new.last >= channels {
            return Err(Error::Damaged("a restart header's channels"));
        }
        new.noise_shift = bits.get(4);
        new.seed = bits.get(23);
        // The most the outputs are shifted, and the most bits numbers have (twice).
        bits.skip(4 + 5 + 5 + 5);
        new.protected = bits.flag();
        let check = bits.get(8);
        bits.skip(16);
        let mut taken = 0u8;
        for place in &mut new.places[..=new.last] {
            *place = bits.get(6) as usize;
            if *place >= channels || taken >> *place & 1 != 0 {
                return Err(Error::Damaged("a restart header's channel order"));
            }
            taken |= 1 << *place;
        }
        let end = bits.at();
        if bits.get(8) != crc8_bits(bits, start, end) as u32 || bits.overran() {
            return Err(Error::Damaged("a restart header's checksum"));
        }
        let folded = self.check ^ self.check >> 16;
        let wrong = self.ready && (folded ^ folded >> 8) & 0xff != check;
        new.ready = true;
        *self = new;
        Ok(wrong)
    }

    /// Read a block header: the parameters that change.
    fn header(&mut self, bits: &mut Bits) -> Result<()> {
        self.changed = true;
        if self.guards & guard::GUARDS != 0 && bits.flag() {
            self.guards = bits.get(8) as u8;
        }
        if self.guards & guard::BLOCK_SIZE != 0 && bits.flag() {
            self.block = bits.get(9) as usize;
            if !(8..=MAX_UNIT).contains(&self.block) {
                return Err(Error::Damaged("a block's size"));
            }
        }
        if self.guards & guard::MATRICES != 0 && bits.flag() {
            self.matrix_count = bits.get(4) as usize;
            (self.bypass, self.noisy) = (0, false);
            for m in &mut self.matrices[..self.matrix_count] {
                let (dest, fraction) = (bits.get(4) as usize, bits.get(4));
                if dest > self.last || fraction > 14 {
                    return Err(Error::Damaged("a matrix"));
                }
                *m = Matrix { dest, bit: NO_BIT, ..Default::default() };
                if bits.flag() {
                    // Counted from the first matrix for now.
                    m.bit = self.bypass;
                    self.bypass += 1;
                }
                for from in 0..self.last + 3 {
                    let c = if bits.flag() { bits.signed(fraction + 2) << (14 - fraction) } else { 0 };
                    if c != 0 {
                        (m.from[m.terms], m.coeffs[m.terms]) = (from as u8, c);
                        m.terms += 1;
                        self.noisy |= from > self.last;
                    }
                }
            }
            for m in self.matrices[..self.matrix_count].iter_mut().filter(|m| m.bit != NO_BIT) {
                m.bit = self.bypass - 1 - m.bit;
            }
        }
        if self.guards & guard::SHIFT != 0 && bits.flag() {
            for s in &mut self.output_shift[..=self.last] {
                *s = bits.signed(4);
            }
        }
        if self.guards & guard::QUANTISER != 0 && bits.flag() {
            for q in &mut self.quantiser[..=self.max] {
                *q = bits.get(4);
            }
        }
        for c in &mut self.channels[self.min..=self.max] {
            if bits.flag() {
                c.header(bits, self.guards)?;
            }
        }
        Ok(())
    }

    /// Read a block's residuals into the rows, and the bits that go past the matrices.
    fn residuals(&self, bits: &mut Bits, rows: &mut [[i32; ROW]], bypassed: &mut [u16]) -> Result<()> {
        #[derive(Clone, Copy)]
        struct Reading {
            table: &'static bits::Table,
            low: u32,
            add: i32,
            quantiser: u32,
            /// The window may not have enough bits left for this one.
            refill: bool,
        }
        let mut readings = [Reading { table: bits::table(0), low: 0, add: 0, quantiser: 0, refill: false }; MAX_CHANNELS];
        // The most bits read since the refill that begins every row.
        let mut most = self.bypass;
        for c in self.min..=self.max {
            let (ch, quantiser) = (&self.channels[c], self.quantiser[c]);
            let low = ch.lsbs.checked_sub(quantiser).ok_or(Error::Damaged("a residual's size"))?;
            // Numbers are stored from the middle of their range.
            let middle = match (ch.huffman, low) {
                (0, 0) => 0,
                (0, _) => 1 << (low - 1),
                (kind, _) => (4i32 << low) >> kind,
            };
            let bits = low + if ch.huffman > 0 { 9 } else { 0 };
            let refill = most + bits > 56;
            most = bits + if refill { 0 } else { most };
            readings[c] = Reading { table: bits::table(ch.huffman), low, add: ch.offset - middle, quantiser, refill };
        }
        let readings = &readings[self.min..=self.max];
        let mut run = bits.run();
        for (row, saved) in rows.iter_mut().zip(bypassed) {
            run.refill();
            *saved = run.take(self.bypass) as u16;
            for (to, r) in row[self.min..=self.max].iter_mut().zip(readings) {
                if r.refill {
                    run.refill();
                }
                *to = (run.residual(r.table, r.low) + r.add) << r.quantiser;
            }
        }
        bits.go_on_from(&run);
        Ok(())
    }

    /// Turn a block's residuals into the channels' samples.
    fn predict(&mut self, rows: &mut [[i32; ROW]], past: &mut Past) {
        let mut c = self.min;
        while c <= self.max {
            if c < self.max {
                let [one, two] = &mut self.channels[c..c + 2] else { return };
                let quantiser = [self.quantiser[c], self.quantiser[c + 1]];
                // Two channels in one loop: a sample waits for the one before it, and meanwhile
                // there is time for the other channel's.
                if one.orders != [0, 0] && two.orders != [0, 0] {
                    predict::<2>([one, two], rows, c, quantiser, past);
                    c += 2;
                    continue;
                }
            }
            if self.channels[c].orders == [0, 0] {
                self.channels[c].unpredicted(rows, c);
            } else {
                predict::<1>([&mut self.channels[c]], rows, c, [self.quantiser[c]], past);
            }
            c += 1;
        }
    }

    /// The noise generator's next state.
    #[inline(always)]
    fn stir(seed: u32) -> u32 {
        let high = seed >> 7;
        (high ^ high << 5 ^ seed << 16) & 0x7f_ffff
    }

    /// The noise of the next `rows` rows, both channels' eight bits in one number. A few more are
    /// written.
    ///
    /// The generator multiplies its state by x^16 modulo x^23 + x^5 + 1 for each row, and the noise
    /// is the state's upper 16 bits. Those are the next 16 of a row of bits, each of which is the
    /// one 18 before it plus the one 23 before it, and so, squared twice, the ones 72 and 92 before
    /// it: 64 can be made at once. The state's lower five bits differ from that row's.
    fn make_noise(&mut self, rows: usize, noise: &mut [i16; MAX_UNIT + 16]) {
        let mut seed = (0..std::mem::take(&mut self.quiet)).fold(self.seed, |s, _| Self::stir(s));
        let mut words = [0u64; 2];
        for w in &mut words {
            for _ in 0..4 {
                *w = *w << 16 | (seed >> 7) as u64;
                seed = Self::stir(seed);
            }
        }
        let [mut a, mut b] = words;
        // Two rows more than asked, for the state after them.
        for four in noise.as_chunks_mut::<4>().0.iter_mut().take(rows / 4 + 1) {
            *four = [(a >> 48) as i16, (a >> 32) as i16, (a >> 16) as i16, a as i16];
            (a, b) = (b, (a << 56 | b >> 8) ^ (a << 36 | b >> 28));
        }
        // `a` begins where the last four written end.
        let next = |row: usize| if row < rows / 4 * 4 + 4 { noise[row] as u16 as u32 } else { (a >> 48) as u32 };
        let bits = next(rows) << 7 | next(rows + 1) >> 9;
        self.seed = bits ^ bits >> 18;
    }

    /// Fill in the noise and apply the matrices, one after the other.
    fn rematrix(&mut self, rows: &mut [[i32; ROW]], bypassed: &[u16]) {
        if self.noisy {
            let mut noise = [0; MAX_UNIT + 16];
            self.make_noise(rows.len(), &mut noise);
            for (row, v) in rows.iter_mut().zip(noise) {
                row[self.last + 1] = (v as i32 >> 8) << self.noise_shift;
                row[self.last + 2] = (v as i8 as i32) << self.noise_shift;
            }
        } else {
            self.quiet += rows.len();
        }
        for m in &self.matrices[..self.matrix_count] {
            let mask = -1i32 << self.quantiser[m.dest];
            match m.terms {
                0 => m.apply::<0>(rows, bypassed, mask),
                1 => m.apply::<1>(rows, bypassed, mask),
                2 => m.apply::<2>(rows, bypassed, mask),
                3 => m.apply::<3>(rows, bypassed, mask),
                4 => m.apply::<4>(rows, bypassed, mask),
                5 => m.apply::<5>(rows, bypassed, mask),
                6 => m.apply::<6>(rows, bypassed, mask),
                7 => m.apply::<7>(rows, bypassed, mask),
                _ => m.apply::<8>(rows, bypassed, mask),
            }
        }
    }

    /// Hand out a block's rows, each channel shifted and in its place.
    fn deliver(&mut self, rows: &[[i32; ROW]], out: &mut [i32], slots: &[usize; MAX_CHANNELS]) -> Result<()> {
        let range = match out.len() / rows.len() {
            1 => self.deliver_to::<1>(rows, out, slots),
            2 => self.deliver_to::<2>(rows, out, slots),
            3 => self.deliver_to::<3>(rows, out, slots),
            4 => self.deliver_to::<4>(rows, out, slots),
            5 => self.deliver_to::<5>(rows, out, slots),
            _ => self.deliver_to::<6>(rows, out, slots),
        };
        if range >> 23 != 0 {
            return Err(Error::Damaged("samples out of range"));
        }
        Ok(())
    }

    /// `deliver` for `N` channels. Gives all the bits in use, whatever the numbers' signs.
    fn deliver_to<const N: usize>(&mut self, rows: &[[i32; ROW]], out: &mut [i32], slots: &[usize; MAX_CHANNELS]) -> i32 {
        let (out, _) = out.as_chunks_mut::<N>();
        let mut range = 0;
        for c in 0..=self.last {
            let slot = slots[self.places[c]];
            if slot >= N || c >= ROW {
                break;
            }
            let (left, right) = (self.output_shift[c].max(0), (-self.output_shift[c]).max(0));
            let mut fold = 0;
            for (row, out) in rows.iter().zip(out.iter_mut()) {
                let v = row[c] << left >> right;
                fold ^= v;
                range |= v ^ v >> 31;
                out[slot] = v << 8;
            }
            self.check ^= (fold as u32 & 0xff_ffff) << c;
        }
        range
    }
}

impl Matrix {
    /// Work out channel `dest` of every row; `N` is the number of terms.
    fn apply<const N: usize>(&self, rows: &mut [[i32; ROW]], bypassed: &[u16], mask: i32) {
        let from: [usize; N] = std::array::from_fn(|i| self.from[i] as usize % ROW);
        let coeffs: [i64; N] = std::array::from_fn(|i| self.coeffs[i] as i64);
        let (dest, bit) = (self.dest % ROW, self.bit);
        for (row, bypassed) in rows.iter_mut().zip(bypassed) {
            let mut sum = 0i64;
            for i in 0..N {
                sum += row[from[i] % ROW] as i64 * coeffs[i];
            }
            row[dest] = ((sum >> 14) as i32 & mask).wrapping_add((bypassed >> bit & 1) as i32);
        }
    }
}

impl Channel {
    fn header(&mut self, bits: &mut Bits, guards: u8) -> Result<()> {
        const BAD: Error = Error::Damaged("a prediction filter");
        for (n, guard, most) in [(0, guard::FILTER_A, 8), (1, guard::FILTER_B, 4)] {
            if guards & guard == 0 || !bits.flag() {
                continue;
            }
            let order = bits.get(4) as usize;
            if order > most {
                return Err(BAD);
            }
            let mut coeffs = [0; 8];
            if order > 0 {
                self.shifts[n] = bits.get(4);
                let (width, shift) = (bits.get(5), bits.get(3));
                if self.shifts[n] < 8 || !(1..=16).contains(&width) || width + shift > 16 {
                    return Err(BAD);
                }
                for c in &mut coeffs[..order] {
                    *c = bits.signed(width) << shift;
                }
                if bits.flag() {
                    // Only the second filter can be given a past.
                    if n == 0 {
                        return Err(BAD);
                    }
                    let (width, shift) = (bits.get(4), bits.get(4));
                    self.errors = [0; 4];
                    self.given = true;
                    for e in &mut self.errors[..order] {
                        *e = bits.signed(width) << shift;
                    }
                }
            }
            self.orders[n] = order;
            match n {
                0 => self.a = coeffs,
                _ => self.b.copy_from_slice(&coeffs[..4]),
            }
        }
        let [a, b] = self.orders;
        if a + b > 8 || a > 0 && b > 0 && self.shifts[0] != self.shifts[1] {
            return Err(BAD);
        }
        if guards & guard::OFFSET != 0 && bits.flag() {
            self.offset = bits.signed(15);
        }
        self.huffman = bits.get(2) as usize;
        self.lsbs = bits.get(5);
        if self.lsbs > 24 {
            return Err(Error::Damaged("a residual's size"));
        }
        Ok(())
    }

    /// Take note of a block that has no prediction: its samples are the residuals, and so are its
    /// errors. A block has eight rows or more.
    fn unpredicted(&mut self, rows: &[[i32; ROW]], c: usize) {
        for (output, row) in self.outputs.iter_mut().zip(rows.iter().rev()) {
            *output = row[c];
        }
        self.errors.copy_from_slice(&self.outputs[..4]);
    }
}

/// Turn a block's residuals in the columns from `c` on into the samples of `C` channels, 1 or 2.
fn predict<const C: usize>(channels: [&mut Channel; C], rows: &mut [[i32; ROW]], c: usize, quantiser: [u32; C], past: &mut Past) {
    // One version for each pair of orders. The shorter filters of two channels have zeros at
    // their ends, which count as well as any.
    let orders = channels.iter().fold([0, 0], |[a, b], ch| [ch.orders[0].max(a), ch.orders[1].max(b)]);
    macro_rules! orders {
        ($($a:literal: $($b:literal)*;)*) => {
            match orders {
                $($([$a, $b] => filter::<C, $a, $b>(channels, rows, c, quantiser, past),)*)*
                _ => filter::<C, 8, 4>(channels, rows, c, quantiser, past),
            }
        };
    }
    orders! {
        0: 1 2 3 4;
        1: 0 1 2 3 4;
        2: 0 1 2 3 4;
        3: 0 1 2 3 4;
        4: 0 1 2 3 4;
        5: 0 1 2 3;
        6: 0 1 2;
        7: 0 1;
        8: 0;
    }
}

/// `predict` with `A` past outputs and `B` past errors.
fn filter<const C: usize, const A: usize, const B: usize>(
    channels: [&mut Channel; C],
    rows: &mut [[i32; ROW]],
    c: usize,
    quantiser: [u32; C],
    past: &mut Past,
) {
    let Past { outputs, errors } = past;
    let (mut a, mut b) = ([[0i32; C]; A], [[0i32; C]; B]);
    let (mut mask, mut shift) = ([0i64; C], [0u32; C]);
    // The last output and error stay in registers, as the next prediction waits for them.
    let (mut output, mut error) = ([0i32; C], [0i32; C]);
    for (k, ch) in channels.iter().enumerate() {
        for i in 0..A {
            a[i][k] = ch.a[i];
        }
        for i in 0..B {
            b[i][k] = ch.b[i];
        }
        for i in 0..8 {
            outputs[MAX_UNIT + i][k] = ch.outputs[i];
        }
        for i in 0..4 {
            errors[MAX_UNIT + i][k] = ch.errors[i];
        }
        mask[k] = -1i64 << quantiser[k];
        shift[k] = ch.shifts[(ch.orders[0] == 0) as usize] & 63;
        (output[k], error[k]) = (ch.outputs[0], ch.errors[0]);
    }
    let mut at = MAX_UNIT;
    for row in rows.iter_mut().take(MAX_UNIT) {
        let Some(row) = row.get_mut(c..c + C) else { return };
        let mut sum = [0i64; C];
        for (v, a) in outputs[at..at + A].iter().zip(&a).skip(1) {
            for k in 0..C {
                sum[k] += v[k] as i64 * a[k] as i64;
            }
        }
        for (v, b) in errors[at..at + B].iter().zip(&b).skip(1) {
            for k in 0..C {
                sum[k] += v[k] as i64 * b[k] as i64;
            }
        }
        at -= 1;
        for k in 0..C {
            if B > 0 {
                sum[k] += error[k] as i64 * b[0][k] as i64;
            }
            if A > 0 {
                sum[k] += output[k] as i64 * a[0][k] as i64;
            }
        }
        for k in 0..C {
            let predicted = sum[k] >> shift[k];
            output[k] = (row[k] as i64 + (predicted & mask[k])) as i32;
            error[k] = (output[k] as i64 - predicted) as i32;
            row[k] = output[k];
            outputs[at][k] = output[k];
            errors[at][k] = error[k];
        }
    }
    for (k, ch) in channels.into_iter().enumerate() {
        for i in 0..8 {
            ch.outputs[i] = outputs[at + i][k];
        }
        for i in 0..4 {
            ch.errors[i] = errors[at + i][k];
        }
    }
}
