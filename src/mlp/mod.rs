// Ported from the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd): its reading of
// access units, major syncs, substreams, blocks, filters and matrices, and its decoding of them.
// Changed for barfoo: no diagnostics, damaged data never stops it.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! MLP (Meridian Lossless Packing), the lossless format of DVD-Audio, and Dolby TrueHD, the same
//! format taken further for Blu-ray.
//!
//! The stream is a row of access units, each worth 40 samples per channel at 44.1 and 48 kHz (80
//! and 160 at the higher rates). Now and then one holds a major sync with the format, and only
//! there can decoding begin. A unit has one or two substreams: with two, the first has the
//! channels of a stereo mix, and the second the others with the matrices that make the full set
//! out of all of them. barfoo always decodes the full set.
//!
//! TrueHD has up to four substreams and says which of them each set of channels (presentation)
//! takes: stereo, up to 5.1, and up to 7.1, which barfoo decodes when there is one. The fourth
//! substream has Atmos's objects and is passed over unless they are asked for (`objects`). From the second substream on another kind of
//! noise can be added to a matrix's sum, instead of the two channels of it.
//!
//! A substream's samples come in blocks: for each channel a residual (Huffman code and low bits),
//! which goes through a predictor of up to eight past outputs and four past errors. Then each
//! matrix replaces a channel by a sum of all of them and of two channels of noise.

mod bits;
pub mod oamd;
pub mod objects;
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
use bits::{crc16, crc8_bits, Bits, DITHER};
#[cfg(target_arch = "aarch64")]
use arm::sums;
#[cfg(target_arch = "x86_64")]
use x86::sums;

/// The four bytes that open a major sync, four bytes into an access unit: MLP's, and TrueHD's.
pub const SYNC: [u8; 4] = [0xf8, 0x72, 0x6f, 0xbb];
pub const SYNC_TRUEHD: [u8; 4] = [0xf8, 0x72, 0x6f, 0xba];

/// Most samples per channel in an access unit.
pub const MAX_UNIT: usize = 160;
/// Channels at most. A row has room for them and the two of noise that the matrices see.
const MAX_CHANNELS: usize = 8;
const ROW: usize = 16;
/// The most channels a matrix takes, noise included.
const TERMS: usize = MAX_CHANNELS + 2;
const MAX_MATRICES: usize = 16;
/// Substreams of up to eight channels: the fourth is Atmos's.
const MAX_SUBSTREAMS: usize = 3;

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
            Error::Damaged(what) => write!(f, "damaged MLP or TrueHD data: {what}"),
            Error::Waiting => f.write_str("no MLP or TrueHD restart point yet"),
            Error::Unsupported(what) => write!(f, "MLP or TrueHD with {what} isn't supported"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

/// What a major sync says of the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub truehd: bool,
    pub rate: u32,
    /// 16, 20 or 24.
    pub bits: u8,
    /// The channels' FFmpeg ids in the stream's order, `channels` of them.
    order: [u8; MAX_CHANNELS],
    channels: usize,
    substreams: usize,
    /// The substreams to decode, a bit for each. The last one's matrices make the channels.
    mask: u8,
    /// The channels are Atmos's: a bed of these speakers, then objects.
    pub objects: Option<objects::Bed>,
    /// What follows the substreams can have the objects' metadata.
    metadata: bool,
}

/// A major sync as it is read. TrueHD's leaves open which of its sets of channels the substreams
/// make: that takes a look at a restart header, see `Sync::format`.
struct Sync {
    truehd: bool,
    rate: u32,
    bits: u8,
    /// MLP's channel assignment, or TrueHD's for the sets of up to six and of up to eight.
    assignments: [u16; 2],
    /// TrueHD: the fifth pair of eight is at the sides, above, and not in front.
    side: bool,
    substreams: usize,
    /// The substreams that make each set of channels, a bit for each. 0 for none.
    masks: [u8; 3],
    /// Those of the set with Atmos's objects, and its bed.
    objects: Option<(u8, objects::Bed)>,
    metadata: bool,
    /// Its length in bytes.
    len: usize,
}

const SYNC_BYTES: usize = 28;

fn rate_of(code: u8) -> Option<u32> {
    match code {
        0..=2 => Some(48000 << code),
        8..=10 => Some(44100 << (code - 8)),
        _ => None,
    }
}

impl Sync {
    /// The major sync at the start of `d`, if one is there.
    fn read(d: &[u8]) -> Result<Option<Sync>> {
        let truehd = match d.first_chunk::<4>() {
            Some(&SYNC) => false,
            Some(&SYNC_TRUEHD) => true,
            _ => return Ok(None),
        };
        const SHORT: Error = Error::Damaged("a major sync is cut short");
        // TrueHD's may say more of its fourth substream, which makes it longer.
        let more = match d.get(25..27).ok_or(SHORT)? {
            [flags, len] if truehd && flags & 1 != 0 => 2 * (*len as usize >> 4) + 2,
            _ => 0,
        };
        let len = SYNC_BYTES + more;
        let d = d.get(..len).ok_or(SHORT)?;
        if crc16(&d[..len - 2]) != u16::from_be_bytes([d[len - 2], d[len - 1]]) {
            return Err(Error::Damaged("a major sync's checksum"));
        }
        let sync = if truehd { Self::truehd(d) } else { Self::mlp(d) }?;
        if !(1..=if truehd { 4 } else { 2 }).contains(&sync.substreams) {
            return Err(Error::Unsupported("this number of substreams"));
        }
        Ok(Some(sync))
    }

    fn mlp(d: &[u8]) -> Result<Sync> {
        let bits = |code: u8| match code {
            0..=2 => Some(16 + 4 * code),
            _ => None,
        };
        let (Some(first), Some(rate)) = (bits(d[4] >> 4), rate_of(d[5] >> 4)) else {
            return Err(Error::Unsupported("this rate or number of bits"));
        };
        if rate_of(d[5] & 15).is_some_and(|second| second != rate) {
            return Err(Error::Unsupported("two sample rates"));
        }
        let assignment = d[7] & 0x1f;
        if assignment > 20 {
            return Err(Error::Unsupported("this channel assignment"));
        }
        let substreams = (d[16] >> 4) as usize;
        let bits = bits(d[4] & 15).map_or(first, |second| second.max(first));
        Ok(Sync { truehd: false, rate, bits, assignments: [assignment as u16, 0], side: false, substreams, masks: [(1 << substreams) - 1, 0, 0], objects: None, metadata: false, len: d.len() })
    }

    fn truehd(d: &[u8]) -> Result<Sync> {
        let rate = rate_of(d[4] >> 4).ok_or(Error::Unsupported("this sample rate"))?;
        // Four bits of the rate, four flags, two for each set's kind of stereo, and the channels.
        let info = u32::from_be_bytes([d[4], d[5], d[6], d[7]]);
        Ok(Sync {
            truehd: true,
            rate,
            bits: 24,
            assignments: [(info >> 15 & 0x1f) as u16, (info & 0x1fff) as u16],
            side: d[10] & 8 != 0,
            substreams: (d[16] >> 4) as usize,
            masks: [1, d[17] >> 2 & 3, d[17] >> 4 & 7],
            objects: objects::described(d),
            metadata: d[10] & 0x10 != 0,
            len: d.len(),
        })
    }

    /// The set with Atmos's objects, if the stream has one and it is `wanted`.
    fn wide(&self, wanted: bool) -> Option<(u8, objects::Bed)> {
        self.objects.filter(|_| wanted && self.substreams == 4)
    }

    /// The substreams to decode: those of the largest set of channels.
    fn mask(&self, objects: bool) -> u8 {
        if let Some((mask, _)) = self.wide(objects) {
            return mask;
        }
        self.masks.iter().rev().copied().find(|m| *m != 0 && *m < 1 << self.substreams).unwrap_or(1)
    }

    /// `last` is the last channel by the restart header of the last substream to decode.
    fn format(&self, last: usize, objects: bool) -> Result<Format> {
        let mask = self.mask(objects);
        let mut format =
            Format { truehd: self.truehd, rate: self.rate, bits: self.bits, order: [0; MAX_CHANNELS], channels: 0, substreams: self.substreams, mask, objects: None, metadata: self.metadata };
        if let Some((_, bed)) = self.wide(objects) {
            (format.channels, format.objects) = (last + 1, Some(bed));
            return Ok(format);
        }
        let mut set = |ids: &[u8]| {
            format.channels = ids.len();
            format.order.iter_mut().zip(ids).for_each(|(to, id)| *to = *id);
        };
        if !self.truehd {
            let ids: Vec<u8> = crate::dvda::channel_order(self.assignments[0] as u8).iter().map(|id| *id as u8).collect();
            set(&ids);
            return Ok(format);
        }
        // The same substreams may stand for several sets: the one of so many channels it is.
        let top = mask.ilog2();
        for (n, _) in self.masks.iter().enumerate().filter(|(_, m)| m.checked_ilog2() == Some(top)) {
            let mut ids = [0; 24];
            let mut count = 0;
            let mut add = |some: &[u8]| {
                ids[count..count + some.len()].copy_from_slice(some);
                count += some.len();
            };
            match n {
                0 if last == 0 => add(&[2]),
                0 => add(&[0, 1]),
                _ => {
                    let bits = if n == 1 || self.side { 5 } else { 13 };
                    for (bit, some) in SPEAKERS.iter().enumerate().take(bits) {
                        if self.assignments[n - 1] >> bit & 1 != 0 {
                            add(if n == 2 && self.side && bit == 4 { &[36, 37] } else { some });
                        }
                    }
                }
            }
            if count == last + 1 && count <= MAX_CHANNELS {
                set(&ids[..count]);
                return Ok(format);
            }
        }
        Err(Error::Unsupported("this channel assignment"))
    }
}

/// The speakers for each bit of TrueHD's channel assignments, as FFmpeg's ids: front pair, centre,
/// LFE, surrounds, front pair above, inner front pair, back pair, back centre, above, a second
/// surround pair, wide pair, front centre above, second LFE.
const SPEAKERS: [&[u8]; 13] =
    [&[0, 1], &[2], &[3], &[9, 10], &[12, 14], &[6, 7], &[4, 5], &[8], &[11], &[33, 34], &[31, 32], &[13], &[35]];

impl Format {
    /// Samples per channel in each access unit.
    pub fn unit(&self) -> usize {
        40 * (self.rate as usize / 44100)
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The channels' FFmpeg ids, in the order they are given out in. None for objects.
    pub fn chmap(&self) -> Vec<i32> {
        if self.objects.is_some() {
            return vec![];
        }
        let mut ids: Vec<i32> = self.order[..self.channels].iter().map(|id| *id as i32).collect();
        ids.sort();
        ids
    }
}

/// A matrix: channel `dest` becomes the sum of every channel times its number in `coeffs`, in
/// 1/16384, plus a bit of the stream.
#[derive(Clone, Copy, Default)]
struct Matrix {
    dest: usize,
    /// Which of a row's bypassed bits is its own; `NO_BIT`, which is never set, for none.
    bit: u32,
    /// The channels whose number isn't zero, `terms` of them, and those numbers.
    terms: usize,
    from: [u8; TERMS],
    coeffs: [i32; TERMS],
    /// The last term is TrueHD's second kind of noise, which `dithered` makes for each matrix.
    dithered: bool,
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
    /// The noise is TrueHD's second kind, a table for each access unit. Then `noisy` says whether
    /// any matrix takes it, and `quiet` counts units. `drawn`: this unit's table is made.
    second: bool,
    drawn: bool,
    /// The time the access unit is to be heard, in samples, as TrueHD's restart headers have it.
    time: u16,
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
    output_shift: [i32; MAX_CHANNELS],
    quantiser: [u32; MAX_CHANNELS],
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
            second: false,
            drawn: false,
            time: 0,
            protected: false,
            places: [0; MAX_CHANNELS],
            guards: 0xff,
            block: 8,
            matrices: [Matrix::default(); MAX_MATRICES],
            matrix_count: 0,
            bypass: 0,
            noisy: false,
            quiet: 0,
            output_shift: [0; MAX_CHANNELS],
            quantiser: [0; MAX_CHANNELS],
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

/// TrueHD's second kind of noise: a number for each row of an access unit, and up to the next
/// power of two.
type Dither = [i8; 256];

pub struct Decoder {
    format: Option<Format>,
    substreams: [Substream; MAX_SUBSTREAMS],
    rows: Box<Rows>,
    past: Box<Past>,
    /// Each row's bypassed bits for the block being read, the last matrix's lowest.
    bypassed: Box<[u16; MAX_UNIT]>,
    /// TrueHD's second kind of noise for the access unit.
    dither: Box<Dither>,
    /// The output channel for each place in the stream's channel order.
    slots: [usize; MAX_CHANNELS],
    /// The samples since the restart header before didn't match the check in the last one read.
    mismatch: bool,
    /// Atmos's substream, when it is wanted.
    objects: Option<Box<objects::Objects>>,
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
            dither: Box::new([0; 256]),
            slots: [0; MAX_CHANNELS],
            mismatch: false,
            objects: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            fast: fast::Fast::new(),
            #[cfg(test)]
            unchecked: false,
        }
    }

    /// A decoder that gives Atmos's objects where a stream has them: then `decode` adds nothing to
    /// `out`, and the samples are in `objects`. Other streams are decoded as ever.
    pub fn with_objects() -> Self {
        Decoder { objects: Some(Box::new(objects::Objects::new())), ..Self::new() }
    }

    /// Decode ordinary channels only, from the next major sync on.
    pub fn without_objects(&mut self) {
        self.objects = None;
    }

    /// The last access unit's objects and their metadata.
    pub fn objects(&self) -> Option<&objects::Objects> {
        self.objects.as_deref()
    }

    /// The format in the last major sync, once there was one.
    pub fn format(&self) -> Option<Format> {
        self.format
    }

    /// Forget what came before, for data from elsewhere in the stream.
    pub fn reset(&mut self) {
        self.substreams.iter_mut().for_each(|s| s.ready = false);
        if let Some(o) = &mut self.objects {
            o.reset();
        }
        self.mismatch = false;
    }

    /// Did the last unit show, by the encoder's own check, that audio already given was wrong?
    pub fn mismatched(&mut self) -> bool {
        std::mem::take(&mut self.mismatch)
    }

    /// Decode an access unit, adding its samples to `out`: interleaved, left-justified, the
    /// channels in the order of their FFmpeg ids. Gives the number of samples per channel, which
    /// is less than `Format::unit` where the stream ends, and 0 for a unit that says the one before
    /// it again: TrueHD can have those where two streams were joined. After an error `out` is as it
    /// was.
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
        let sync = if unit.get(4..7) == Some(&SYNC[..3]) { Sync::read(&unit[4..])? } else { None };
        let at = 4 + sync.as_ref().map_or(0, |s| s.len);
        let (truehd, substreams, mask) = match (&sync, &self.format) {
            (Some(s), _) => (s.truehd, s.substreams, s.mask(self.objects.is_some())),
            (None, Some(f)) => (f.truehd, f.substreams, f.mask),
            (None, None) => return Err(Error::Waiting),
        };
        // Where each substream ends, and whether it has a checksum.
        let mut parts = [(0, false); 4];
        let mut directory = at;
        let word = |at: usize| unit.get(at..).and_then(|d| d.first_chunk()).map(|d| u16::from_be_bytes(*d)).ok_or(SHORT);
        let mut parity = word(0)? ^ word(2)?;
        for part in &mut parts[..substreams] {
            let entry = word(directory)?;
            parity ^= entry;
            *part = (2 * (entry as usize & 0xfff), entry & 0x2000 != 0);
            directory += 2;
            if entry & 0x8000 != 0 {
                // A gain for quiet listening, which isn't applied.
                if !truehd {
                    return Err(Error::Damaged("a substream's directory entry"));
                }
                parity ^= word(directory)?;
                directory += 2;
            }
        }
        let parity = parity ^ parity >> 8;
        if (parity ^ parity >> 4) & 15 != 15 {
            return Err(Error::Damaged("an access unit's parity"));
        }
        let body = &unit[directory..];
        let segment = |n: usize| {
            let from = if n > 0 { parts[n - 1].0 } else { 0 };
            body.get(from..parts[n].0).ok_or(Error::Damaged("a substream's length"))
        };
        let top = mask.ilog2() as usize;
        // Only now is the sync known to be one.
        let format = match (sync, self.format) {
            (Some(sync), _) => {
                let mut last = 0;
                if truehd {
                    let mut bits = Bits::new(segment(top)?);
                    if !(bits.flag() && bits.flag()) {
                        return Err(Error::Damaged("a restart header is missing"));
                    }
                    last = Restart::read(&mut bits, if top == 3 { ROW } else { MAX_CHANNELS }, true)?.last;
                }
                let format = sync.format(last, self.objects.is_some())?;
                if self.format != Some(format) {
                    self.format = Some(format);
                    self.reset();
                    let order = &format.order[..if top == 3 { 0 } else { format.channels }];
                    for (slot, id) in self.slots.iter_mut().zip(order) {
                        *slot = order.iter().filter(|other| *other < id).count();
                    }
                }
                format
            }
            (None, Some(f)) => f,
            (None, None) => return Err(Error::Waiting),
        };
        if top == 3 {
            for n in (0..3).filter(|n| mask >> n & 1 != 0) {
                self.segment(n, segment(n)?, parts[n].1, &format, None)?;
            }
            let after = if format.metadata { &body[parts[substreams - 1].0..] } else { &[] };
            return self.wide(segment(3)?, parts[3].1, &format, after);
        }
        let channels = format.channels();
        let mut ending = End::default();
        let start = out.len();
        out.resize(start + format.unit() * channels + SPARE, 0);
        for n in (0..=top).filter(|n| mask >> n & 1 != 0) {
            let output = (n == top).then(|| &mut out[start..]);
            ending = self.segment(n, segment(n)?, parts[n].1, &format, output)?;
        }
        let kept = if ending.again { 0 } else { format.unit() - ending.spare.min(format.unit()) };
        out.truncate(start + kept * channels);
        Ok(kept)
    }

    /// A substream's data without its checksum, which has to be right.
    fn checked<'a>(&self, data: &'a [u8]) -> Result<&'a [u8]> {
        let (body, stored) = data.split_at_checked(data.len().wrapping_sub(2)).ok_or(Error::Damaged("a substream is cut short"))?;
        let (parity, crc) = sums(body);
        #[cfg(test)]
        let stored = if self.unchecked { &[parity ^ 0xa9, crc] } else { stored };
        if [parity ^ 0xa9, crc] != *stored {
            return Err(Error::Damaged("a substream's checksum"));
        }
        Ok(body)
    }

    /// Decode Atmos's substream, once those below it are, and read what is `after` it.
    fn wide(&mut self, data: &[u8], checked: bool, format: &Format, after: &[u8]) -> Result<usize> {
        let data = if checked { self.checked(data)? } else { data };
        let Some(objects) = &mut self.objects else { return Err(Error::Waiting) };
        objects.metadata.clear();
        let unit = format.unit();
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if let Some(fast) = &self.fast {
            // The substreams below left their channels there.
            for (n, s) in self.substreams.iter().enumerate().filter(|(n, _)| format.mask >> n & 1 != 0) {
                debug_assert!(s.ready, "substream {n}");
                for c in s.min..s.max + 1 {
                    for (row, v) in self.rows[..unit].iter_mut().zip(&fast.columns[c]) {
                        row[c] = *v;
                    }
                }
            }
        }
        let (ending, wrong) = objects.segment(data, unit, &mut self.rows, &mut self.past, &mut self.dither)?;
        self.mismatch |= wrong;
        if ending.again {
            return Ok(0);
        }
        objects.metadata.extend(objects::payloads(after).iter().filter_map(|(at, payload)| oamd::read(payload, *at)));
        Ok(unit - ending.spare.min(unit))
    }

    /// Decode a substream's part of an access unit. The last substream has the matrices, and
    /// gives the `output`.
    fn segment(&mut self, n: usize, data: &[u8], checked: bool, format: &Format, mut output: Option<&mut [i32]>) -> Result<End> {
        let data = if checked { self.checked(data)? } else { data };
        let s = &mut self.substreams[n];
        let mut bits = Bits::new(data);
        let mut done = 0;
        let mut end = End::default();
        s.next_unit(format.unit());
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let mut fast = self.fast.as_mut();
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if let Some(fast) = &mut fast {
            fast.load(data);
        }
        loop {
            if bits.flag() {
                if bits.flag() {
                    let (ready, due) = (s.ready, s.time);
                    let mut wrong = s.restart(&Restart::read(&mut bits, format.channels().min(MAX_CHANNELS), format.truehd)?);
                    if format.truehd {
                        // Where another stream was joined on, the check is of samples that were cut.
                        wrong &= s.time == due.wrapping_add(done as u16);
                        end.again |= ready && done == 0 && s.time == due.wrapping_sub(format.unit() as u16);
                        s.time = s.time.wrapping_sub(done as u16);
                    }
                    self.mismatch |= output.is_some() && wrong;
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
            if let Some(fast) = &mut fast {
                if s.max + 1 - s.min <= fast::CHANNELS {
                    fast::read(s, n, fast, &mut bits, done, to - done)?;
                } else {
                    // More than the loops there take at once.
                    let (rows, bypassed) = (&mut self.rows[done..to], &mut self.bypassed[..to - done]);
                    s.residuals(&mut bits, rows, bypassed)?;
                    s.predict(rows, &mut self.past);
                    fast.take(rows, bypassed, s.min..=s.max, done);
                }
                if s.protected {
                    bits.skip(8);
                }
                if bits.overran() {
                    return Err(Error::Damaged("a substream ends too early"));
                }
                if let Some(out) = output.as_deref_mut() {
                    fast::finish(s, fast, done, to - done, out, format.channels(), &self.slots, &mut self.dither)?;
                }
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
                s.rematrix(rows, bypassed, done, format.unit(), &mut self.dither);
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
        end.spare = spare(&mut bits);
        Ok(end)
    }
}

/// At the end of a stream there is a mark after a substream's blocks, with the number of samples too
/// many.
fn spare(bits: &mut Bits) -> usize {
    bits.align16();
    if bits.left() >= 32 && bits.peek(18) == 0x348d3 {
        bits.skip(18);
        if bits.flag() {
            return bits.get(13) as usize;
        }
    }
    0
}

/// What is to be known of an access unit once a substream's part of it was decoded.
#[derive(Default)]
struct End {
    /// Samples at the end that are only there to fill the unit.
    spare: usize,
    /// It has the time of the unit before it once more.
    again: bool,
}

/// A restart header's contents.
#[derive(Default)]
struct Restart {
    min: usize,
    max: usize,
    last: usize,
    second: bool,
    time: u16,
    noise_shift: u32,
    seed: u32,
    protected: bool,
    check: u32,
    places: [usize; ROW],
    /// It is Atmos's substream.
    wide: bool,
}

impl Restart {
    /// Read the restart header of a substream, in a stream of so many `channels`.
    fn read(bits: &mut Bits, channels: usize, truehd: bool) -> Result<Restart> {
        let start = bits.at();
        let (second, wide) = match bits.get(14) {
            0x31ea => (false, false),
            0x31eb if truehd => (true, false),
            0x31ec if truehd && channels == ROW => (true, true),
            _ => return Err(Error::Damaged("a restart header's mark")),
        };
        let time = bits.get(16) as u16;
        let mut new = Restart { min: bits.get(4) as usize, max: bits.get(4) as usize, last: bits.get(4) as usize, second, time, wide, ..Default::default() };
        // One past the last channel is the first of none: a substream may have matrices alone.
        if new.min > new.max + 1 || new.max > new.last || new.last >= channels {
            return Err(Error::Damaged("a restart header's channels"));
        }
        new.noise_shift = bits.get(4);
        new.seed = bits.get(23);
        // The most the outputs are shifted, and the most bits numbers have (twice).
        bits.skip(4 + 5 + 5 + 5);
        new.protected = bits.flag();
        new.check = bits.get(8);
        bits.skip(16);
        let mut taken = 0u16;
        for place in &mut new.places[..=new.last] {
            *place = bits.get(6) as usize;
            if *place >= if truehd { new.last + 1 } else { channels } || taken >> *place & 1 != 0 {
                return Err(Error::Damaged("a restart header's channel order"));
            }
            taken |= 1 << *place;
        }
        let end = bits.at();
        if bits.get(8) != crc8_bits(bits, start, end) as u32 || bits.overran() {
            return Err(Error::Damaged("a restart header's checksum"));
        }
        Ok(new)
    }
}

impl Substream {
    /// Start anew with a restart header. Says whether the samples before it fail its check.
    fn restart(&mut self, r: &Restart) -> bool {
        let folded = self.check ^ self.check >> 16;
        let wrong = self.ready && (folded ^ folded >> 8) & 0xff != r.check;
        // The matrices stay as they are, being many: there are none until a header gives some.
        self.matrix_count = 0;
        (self.bypass, self.noisy, self.quiet) = (0, false, 0);
        (self.min, self.max, self.last) = (r.min, r.max, r.last);
        (self.noise_shift, self.seed) = (r.noise_shift, r.seed);
        (self.second, self.drawn, self.time) = (r.second, false, r.time);
        self.protected = r.protected;
        self.places.copy_from_slice(&r.places[..MAX_CHANNELS]);
        (self.guards, self.block) = (0xff, 8);
        (self.output_shift, self.quantiser) = ([0; MAX_CHANNELS], [0; MAX_CHANNELS]);
        self.channels[r.min..=r.max].fill(Channel::default());
        self.check = 0;
        (self.ready, self.changed, self.fresh) = (true, true, true);
        wrong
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
                for from in 0..self.last + if self.second { 1 } else { 3 } {
                    let c = if bits.flag() { bits.signed(fraction + 2) << (14 - fraction) } else { 0 };
                    if c != 0 {
                        (m.from[m.terms], m.coeffs[m.terms]) = (from as u8, c);
                        m.terms += 1;
                        self.noisy |= from > self.last;
                    }
                }
                if self.second {
                    let scale = bits.get(4);
                    if scale > 0 {
                        (m.from[m.terms], m.coeffs[m.terms]) = (self.last as u8 + 1, 1 << (7 + scale));
                        m.terms += 1;
                        m.dithered = true;
                        self.noisy = true;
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
                c.header(bits, self.guards, 24)?;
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
        predict_all(&mut self.channels, &self.quantiser, self.min, self.max, rows, past);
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

    /// Take note of a new access unit of `unit` rows.
    fn next_unit(&mut self, unit: usize) {
        self.time = self.time.wrapping_add(unit as u16);
        if self.second {
            self.quiet += !self.drawn as usize;
            self.drawn = false;
        }
    }

    /// Have the second kind of noise for an access unit of `unit` rows in `table`, if a matrix
    /// takes any and it isn't there yet. It is numbers looked up by the bytes of the first kind's
    /// row of bits.
    fn draw(&mut self, unit: usize, table: &mut Dither) {
        if !self.noisy || std::mem::replace(&mut self.drawn, true) {
            return;
        }
        let size = unit.next_power_of_two();
        self.quiet *= size / 2;
        let mut noise = [0; MAX_UNIT + 16];
        self.make_noise(size / 2, &mut noise);
        for (two, v) in table[..size].as_chunks_mut::<2>().0.iter_mut().zip(&noise) {
            *two = v.to_be_bytes().map(|b| DITHER[b as usize]);
        }
    }

    /// Fill in the noise and apply the matrices, one after the other, to the rows from `done` on of
    /// a unit of `unit`.
    fn rematrix(&mut self, rows: &mut [[i32; ROW]], bypassed: &[u16], done: usize, unit: usize, dither: &mut Dither) {
        if self.second {
            self.draw(unit, dither);
        } else if self.noisy {
            let mut noise = [0; MAX_UNIT + 16];
            self.make_noise(rows.len(), &mut noise);
            for (row, v) in rows.iter_mut().zip(&noise) {
                row[self.last + 1] = (*v as i32 >> 8) << self.noise_shift;
                row[self.last + 2] = (*v as i8 as i32) << self.noise_shift;
            }
        } else {
            self.quiet += rows.len();
        }
        for (n, m) in self.matrices[..self.matrix_count].iter().enumerate() {
            let mask = -1i32 << self.quantiser[m.dest];
            if m.dithered {
                for (row, v) in rows.iter_mut().zip(dithered(dither, self.matrix_count - n, done, unit)) {
                    row[self.last + 1] = v;
                }
            }
            match m.terms {
                0 => m.apply::<0>(rows, bypassed, mask),
                1 => m.apply::<1>(rows, bypassed, mask),
                2 => m.apply::<2>(rows, bypassed, mask),
                3 => m.apply::<3>(rows, bypassed, mask),
                4 => m.apply::<4>(rows, bypassed, mask),
                5 => m.apply::<5>(rows, bypassed, mask),
                6 => m.apply::<6>(rows, bypassed, mask),
                7 => m.apply::<7>(rows, bypassed, mask),
                8 => m.apply::<8>(rows, bypassed, mask),
                9 => m.apply::<9>(rows, bypassed, mask),
                _ => m.apply::<10>(rows, bypassed, mask),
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
            6 => self.deliver_to::<6>(rows, out, slots),
            7 => self.deliver_to::<7>(rows, out, slots),
            _ => self.deliver_to::<8>(rows, out, slots),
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

/// TrueHD's second kind of noise for the rows from `done` on in a unit of `unit`. `step` is 1 for
/// the last matrix, and one more for each before it.
#[inline(always)]
fn dithered(table: &Dither, step: usize, done: usize, unit: usize) -> impl Iterator<Item = i32> + '_ {
    let mask = (unit.next_power_of_two() - 1) & 255;
    (done..).map(move |row| table[(step * (2 * row + 1) + row) & mask] as i32)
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
    /// Read a channel's parameters; its residuals may have `most` low bits.
    fn header(&mut self, bits: &mut Bits, guards: u8, most: u32) -> Result<()> {
        const BAD: Error = Error::Damaged("a prediction filter");
        for (n, guard, longest) in [(0, guard::FILTER_A, 8), (1, guard::FILTER_B, 4)] {
            if guards & guard == 0 || !bits.flag() {
                continue;
            }
            let order = bits.get(4) as usize;
            if order > longest {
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
        if self.lsbs > most {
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

/// Turn a block's residuals in the columns from `min` to `max` into samples.
// In place it is 9% faster on ARM and 2% slower on Zen 4.
#[cfg_attr(target_arch = "aarch64", inline(always))]
fn predict_all(channels: &mut [Channel], quantiser: &[u32], min: usize, max: usize, rows: &mut [[i32; ROW]], past: &mut Past) {
    let mut c = min;
    while c <= max {
        if c < max {
            let [one, two] = &mut channels[c..c + 2] else { return };
            let quantiser = [quantiser[c], quantiser[c + 1]];
            // Two channels in one loop: a sample waits for the one before it, and meanwhile
            // there is time for the other channel's.
            if one.orders != [0, 0] && two.orders != [0, 0] {
                predict::<2>([one, two], rows, c, quantiser, past);
                c += 2;
                continue;
            }
        }
        if channels[c].orders == [0, 0] {
            channels[c].unpredicted(rows, c);
        } else {
            predict::<1>([&mut channels[c]], rows, c, [quantiser[c]], past);
        }
        c += 1;
    }
}

/// Turn a block's residuals in the columns from `c` on into the samples of `C` channels, 1 or 2.
#[inline(always)]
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
