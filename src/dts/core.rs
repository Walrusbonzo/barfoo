// Ported from the DTS decoder of the Rust crates karbon-audio and karbon-audio-lgpl 0.3.6, which
// follows FFmpeg's (libavcodec/dca*.c).
//
// Copyright 2016 foo86 and FFmpeg's other authors
// Copyright 2026 LaRevueGeeK
//
// Licensed under the GNU Lesser General Public License, version 2.1 or later: see COPYING.DTS at
// the root of this repository for the full text.

//! The lossy core: up to five channels and the LFE at up to 48 kHz, in 32 bands, as whole numbers. Its
//! arithmetic is exact, as the lossless part is the difference to what comes out here.
//!
//! A frame has up to 16 subframes, each with its bands' scale factors and up to four parts of
//! eight samples a band. Channels beyond the five come in extensions of the same form: XCH, one
//! in the middle at the back, and XXCH.

use super::bits::{crc16, sound, word, Bits, Code, Codes, CODES};
use super::fast::{compiled, number, Lanes, Scale, LANES, ZERO};
use super::synth::{interpolate, lfe_to_double_rate, Synth};
use super::tables::{DMIX, INV_DMIX, JOINT_SCALE, LOSSLESS_STEP, LOSSY_STEP, SCALE_6, SCALE_7};
use super::vq::{HIGH_BANDS, PREDICTORS};
use super::x96::X96;
use super::{clip23, damaged, norm, speaker, unsupported, Result};

pub const SYNC: u32 = 0x7ffe_8001;
const XCH_SYNC: u32 = 0x5a5a_5a5a;
const XXCH_SYNC: u32 = 0x4700_4a03;

/// The most channels a core has with its extensions, without the LFE.
pub const CHANNELS: usize = 8;
const BANDS: usize = 32;
/// The most samples of a band in a frame, each of which makes 32 of the output.
const BLOCKS: usize = 128;
/// The samples of a part of a subframe.
pub const PART: usize = 8;
/// Samples of the frame before that a band's prediction needs. They lie before the frame's.
pub const PAST: usize = 4;
pub const ROW: usize = PAST + BLOCKS;
/// The LFE's samples kept for its filter.
const LFE_PAST: usize = 8;
const MOST_ALLOCATION: i32 = 26;

/// How many bits choose the code of each allocation from 1 to 10, and how many of the choices are
/// Huffman codes.
pub const CHOICE_BITS: [u32; 10] = [1, 2, 2, 2, 2, 3, 3, 3, 3, 3];
const HUFFMAN_CHOICES: [u8; 10] = [1, 3, 3, 3, 3, 7, 7, 7, 7, 7];
/// What a Huffman code's scale factor is multiplied by, times 2^22.
const ADJUSTMENTS: [i32; 4] = [4_194_304, 4_718_592, 5_242_880, 6_029_312];
/// The length of a code for four samples, for the allocations from 1 to 7.
const FOUR_BITS: [u32; 7] = [7, 10, 12, 13, 15, 17, 19];
/// The LFE's step, 0.035 times 2^27.
const LFE_STEP: i64 = 4_697_620;

const RATES: [u32; 16] = [0, 8_000, 16_000, 32_000, 0, 0, 11_025, 22_050, 44_100, 0, 0, 12_000, 24_000, 48_000, 0, 0];
/// The speakers of a frame's channels, by its arrangement.
const ARRANGEMENTS: [&[usize]; 10] = {
    use speaker::*;
    [
        &[C],
        &[L, R],
        &[L, R],
        &[L, R],
        &[L, R],
        &[C, L, R],
        &[L, R, CS],
        &[C, L, R, CS],
        &[L, R, LS, RS],
        &[C, L, R, LS, RS],
    ]
};

/// A frame's header.
#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub crc: bool,
    /// Samples of each band.
    pub blocks: usize,
    /// Bytes of the frame with the extensions inside it.
    pub size: usize,
    arrangement: usize,
    pub rate: u32,
    /// The finer quantisation steps.
    pub fine: bool,
    dynamic_range: bool,
    extension: Option<u32>,
    /// A sync word follows each part, and not only each subframe.
    pub part_syncs: bool,
    /// 0: none, 1: one sample for 128 of the output, 2: for 64.
    lfe: usize,
    /// Prediction goes on from the frame before.
    pub goes_on: bool,
    perfect: bool,
    /// The surround channels hold the one in the middle too.
    surround_mixed: bool,
    front_sums: bool,
    surround_sums: bool,
    /// Where the header ends, in bits.
    end: usize,
}

impl Header {
    pub fn read(data: &[u8]) -> Result<Self> {
        let mut b = Bits::new(data, 32);
        b.skip(1);
        let short = b.get(5) != 31;
        let crc = b.flag();
        let blocks = b.get(7) as usize + 1;
        let size = b.get(14) as usize + 1;
        let arrangement = b.get(6) as usize;
        let rate = RATES[b.get(4) as usize];
        let fine = b.get(5) == 31;
        let reserved = b.flag();
        let dynamic_range = b.flag();
        b.skip(3);
        let id = b.get(3);
        let extension = b.flag().then_some(id);
        let part_syncs = b.flag();
        let lfe = b.get(2) as usize;
        let goes_on = b.flag();
        if crc {
            b.skip(16);
        }
        let perfect = b.flag();
        b.skip(6);
        let resolution = b.get(3);
        let (front_sums, surround_sums) = (b.flag(), b.flag());
        b.skip(4);
        if b.overran() || size < 96 || rate == 0 || reserved || lfe == 3 || matches!(resolution, 4 | 7) {
            return damaged("core header");
        }
        if short || blocks % PART != 0 {
            return unsupported("a core frame of odd length");
        }
        if arrangement >= ARRANGEMENTS.len() {
            return unsupported("this arrangement of the core's channels");
        }
        Ok(Header {
            crc,
            blocks,
            size,
            arrangement,
            rate,
            fine,
            dynamic_range,
            extension,
            part_syncs,
            lfe,
            goes_on,
            perfect,
            surround_mixed: resolution & 1 == 1,
            front_sums,
            surround_sums,
            end: b.at(),
        })
    }

    /// Samples per channel at the core's own rate.
    pub fn samples(&self) -> usize {
        self.blocks * BANDS
    }

    fn speakers(&self) -> &'static [usize] {
        ARRANGEMENTS[self.arrangement]
    }
}

/// How a channel is coded, for the whole frame.
#[derive(Clone, Copy, Default)]
struct Coding {
    /// Bands with samples of their own.
    bands: usize,
    /// Those from here on come from the codebook of vectors.
    vectors_from: usize,
    /// The channel that further bands are taken from, plus one, or 0.
    joint: usize,
    transition: usize,
    scale: usize,
    allocation: usize,
    choice: [u8; 10],
    adjustment: [i32; 10],
}

/// What a subframe says about a channel's bands.
#[derive(Clone, Copy, Default)]
struct Side {
    /// The predictor, where the band has one.
    predictor: [Option<u16>; BANDS],
    allocation: [u8; BANDS],
    /// From this part on the second scale factor counts, unless it is 0.
    transition: [u8; BANDS],
    scales: [[i32; 2]; BANDS],
    joint_scales: [i32; BANDS],
}

/// The channels an XXCH extension adds.
#[derive(Clone, Copy)]
struct Xxch {
    /// The core's speakers as the extension has them, and those added.
    core: u32,
    added: u32,
    channels: usize,
    /// The added channels are part of the core's too: one divided by the core's scale (times
    /// 2^16), and for each added channel the speakers it was added to and by how much (2^15).
    mixed: Option<(i32, [[i32; 32]; CHANNELS])>,
}

#[derive(Clone, Copy)]
enum Extension {
    None,
    Xch,
    Xxch(Xxch),
}

pub struct Core {
    /// The channels of the frame decoded last, without the LFE.
    pub channels: usize,
    coding: [Coding; CHANNELS],
    side: [Side; CHANNELS],
    /// The parts of each subframe.
    parts: Vec<usize>,
    extension: Extension,
    /// By channel and band: a row of the past and the frame's samples.
    bands: Vec<i32>,
    lfe: [i32; LFE_PAST + BLOCKS / 2],
    lfe_count: usize,
    lfe_last: i32,
    synths: Vec<Synth>,
    x96: X96,
    /// The first whole word after the core's channels, where that extension may begin.
    x96_from: usize,
    /// The rate was doubled the last time.
    doubled: bool,
    /// The output: the channels, then the LFE.
    pub planes: Vec<Vec<i32>>,
    /// Which plane has a speaker's samples.
    pub plane_of: [Option<usize>; speaker::COUNT],
}

fn row(channel: usize, band: usize) -> usize {
    (channel * BANDS + band) * ROW + PAST
}

/// The scale factor that code `kind` calls `index`. Reserved ones are 0.
pub fn scale(kind: usize, index: i32) -> Result<i32> {
    let (table, codes): (&[i32], _) = if kind == 6 { (&SCALE_7, 128) } else { (&SCALE_6, 64) };
    match usize::try_from(index) {
        Ok(i) if i < codes => Ok(table.get(i).copied().unwrap_or(0)),
        _ => damaged("scale factor"),
    }
}

/// The next scale factor's index: the difference to the one before, or for kinds 5 and 6 itself.
pub fn scale_index(b: &mut Bits, codes: &[Code; 5], kind: usize, before: i32) -> i32 {
    match codes.get(kind) {
        Some(code) => before + b.code(code),
        None => b.get(kind as u32 + 1) as i32,
    }
}

pub fn joint_scale(b: &mut Bits, codes: &[Code; 5], kind: usize) -> Result<i32> {
    match usize::try_from(scale_index(b, codes, kind, 0) + 64).ok().and_then(|i| JOINT_SCALE.get(i)) {
        Some(&s) => Ok(s),
        None => damaged("joint scale factor"),
    }
}

/// All pairs of digits of the numbers of levels that codes for four samples have, the lower first.
const fn pairs<const N: usize>() -> [[i8; 2]; N] {
    let (mut to, mut levels) = ([[0; 2]; N], 1);
    while levels * levels < N {
        levels += 1;
    }
    let mut i = 0;
    while i < N {
        to[i] = [(i % levels) as i8 - (levels as i8 - 1) / 2, (i / levels) as i8 - (levels as i8 - 1) / 2];
        i += 1;
    }
    to
}

/// A code for four samples: a number of four digits, the lowest first. `SQUARE`: the levels each
/// can have, squared.
#[inline(always)]
fn four<const SQUARE: usize>(code: u32, to: &mut [i32]) -> bool {
    struct Pairs<const SQUARE: usize>;
    impl<const SQUARE: usize> Pairs<SQUARE> {
        const ALL: &'static [[i8; 2]; SQUARE] = &pairs();
    }
    let (first, second) = (code as usize % SQUARE, code as usize / SQUARE);
    let Some(last) = Pairs::<SQUARE>::ALL.get(second) else { return false };
    let first = Pairs::<SQUARE>::ALL[first];
    to.copy_from_slice(&[first[0], first[1], last[0], last[1]].map(|v| v as i32));
    true
}

/// Do quantised samples come in Huffman codes?
#[inline(always)]
pub fn in_huffman(codes: &Codes, choice: &[u8; 10], allocation: usize) -> bool {
    allocation <= 10 && codes.samples[allocation - 1].get(choice[allocation - 1] as usize).is_some()
}

/// Read the eight quantised samples of a band's part.
#[inline(always)]
pub fn quantised(b: &mut Bits, codes: &Codes, choice: &[u8; 10], allocation: usize, to: &mut [i32; PART]) -> Result<()> {
    if allocation <= 10 {
        if let Some(code) = codes.samples[allocation - 1].get(choice[allocation - 1] as usize) {
            b.codes(code, to);
            return Ok(());
        }
        if allocation <= 7 {
            for to in to.chunks_exact_mut(4) {
                let code = b.get(FOUR_BITS[allocation - 1]);
                let good = match allocation {
                    1 => four::<9>(code, to),
                    2 => four::<25>(code, to),
                    3 => four::<49>(code, to),
                    4 => four::<81>(code, to),
                    5 => four::<169>(code, to),
                    6 => four::<289>(code, to),
                    _ => four::<625>(code, to),
                };
                if !good {
                    return damaged("block of samples");
                }
            }
            return Ok(());
        }
    }
    b.all_signed(allocation as u32 - 3, to);
    Ok(())
}

/// What quantised samples are multiplied by: their step (2^22) times their scale, a product that
/// keeps 23 bits.
#[inline(always)]
pub fn step(step: i32, scale: i32) -> Scale {
    let factor = step as i64 * scale as i64;
    let shift = if factor > 1 << 23 { (factor >> 23).ilog2() + 1 } else { 0 };
    Scale::new((factor >> shift) as i32, 22u32.saturating_sub(shift))
}

/// A row of the codebook of vectors, scaled. Products have at most 31 bits.
#[inline(always)]
pub fn vector(from: &[i8; 32], scale: i32, to: &mut [i32]) {
    for (to, v) in to.iter_mut().zip(from) {
        *to = ((*v as i32 * scale + 8) >> 4).clamp(-(1 << 23), (1 << 23) - 1);
    }
}

/// Add to a row's samples from `PAST` on what is predicted from the four before each.
#[inline(always)]
pub fn predict(row: &mut [i32], predictor: u16) {
    let c = PREDICTORS[predictor as usize].map(|c| c as i64);
    let (past, row) = row.split_at_mut(PAST);
    let mut last: [i64; PAST] = std::array::from_fn(|k| past[PAST - 1 - k] as i64);
    for v in row {
        let sum = c[3] * last[3] + c[2] * last[2] + c[1] * last[1] + (1 << 12) + c[0] * last[0];
        *v = clip23(*v as i64 + clip23(sum >> 13) as i64);
        last = [*v as i64, last[0], last[1], last[2]];
    }
}

/// The same for two rows, whose sums don't wait for each other.
#[inline(always)]
fn predict_two(rows: [&mut [i32]; 2], predictors: [u16; 2]) {
    let c = predictors.map(|p| PREDICTORS[p as usize].map(|c| c as i64));
    let [a, b] = rows;
    let ((past_a, a), (past_b, b)) = (a.split_at_mut(PAST), b.split_at_mut(PAST));
    let mut x: [i64; PAST] = std::array::from_fn(|k| past_a[PAST - 1 - k] as i64);
    let mut y: [i64; PAST] = std::array::from_fn(|k| past_b[PAST - 1 - k] as i64);
    for (a, b) in a.iter_mut().zip(b) {
        let sum_a = c[0][3] * x[3] + c[0][2] * x[2] + c[0][1] * x[1] + (1 << 12) + c[0][0] * x[0];
        let sum_b = c[1][3] * y[3] + c[1][2] * y[2] + c[1][1] * y[1] + (1 << 12) + c[1][0] * y[0];
        *a = clip23(*a as i64 + clip23(sum_a >> 13) as i64);
        *b = clip23(*b as i64 + clip23(sum_b >> 13) as i64);
        x = [*a as i64, x[0], x[1], x[2]];
        y = [*b as i64, y[0], y[1], y[2]];
    }
}

/// `n` samples at `from`, scaled (2^17), to `to`, which is another row.
#[inline(always)]
pub fn take_joint<const FMA: bool>(bands: &mut [i32], from: usize, to: usize, n: usize, scale: i32) {
    if let Ok([from, to]) = bands.get_disjoint_mut([from..from + n, to..to + n]) {
        to.copy_from_slice(from);
        Scale::new(scale, 17).row::<FMA>(to);
    }
}

impl Core {
    pub fn new() -> Self {
        Core {
            channels: 0,
            coding: Default::default(),
            side: Default::default(),
            parts: Vec::new(),
            extension: Extension::None,
            bands: vec![0; CHANNELS * BANDS * ROW],
            lfe: [0; LFE_PAST + BLOCKS / 2],
            lfe_count: 0,
            lfe_last: 0,
            synths: (0..CHANNELS).map(|_| Synth::new()).collect(),
            x96: X96::new(),
            x96_from: 0,
            doubled: false,
            planes: Vec::new(),
            plane_of: [None; speaker::COUNT],
        }
    }

    /// Forget the past.
    pub fn reset(&mut self) {
        self.bands.fill(0);
        self.lfe.fill(0);
        self.x96.reset();
        self.forget_output();
    }

    fn forget_output(&mut self) {
        self.lfe_last = 0;
        self.synths.iter_mut().for_each(Synth::reset);
    }

    /// Read a frame at the beginning of `packet`, with its extensions but X96. `xxch`: the bytes
    /// of one outside the frame.
    pub fn read(&mut self, packet: &[u8], h: &Header, xxch: Option<&[u8]>) -> Result<()> {
        // The end of a file may be cut off behind what matters.
        let frame = &packet[..h.size.min(packet.len())];
        let mut b = Bits::new(frame, h.end);
        let subframes = b.get(4) as usize + 1;
        let channels = b.get(3) as usize + 1;
        if channels != h.speakers().len() {
            return damaged("number of channels");
        }
        self.channels = 0;
        self.lfe_count = 0;
        self.parts.clear();
        self.parts.resize(subframes, 0);
        self.extension = Extension::None;
        self.x96.channels = 0;
        self.read_channels(&mut b, h, channels, None)?;
        // An extension that can't be read leaves the core.
        self.extension = match (xxch, h.extension) {
            (Some(data), _) => self.read_xxch(data, 0, h, true),
            (None, Some(6)) => match find_xxch(packet, h.size, b.at().div_ceil(32)) {
                Some(at) => self.read_xxch(packet, at, h, false),
                None => Ok(Extension::None),
            },
            (None, Some(0)) if !matches!(h.arrangement, 6 | 7) => self.read_xch(frame, b.at() / 32, h),
            _ => Ok(Extension::None),
        }
        .unwrap_or_else(|_| {
            self.channels = channels;
            Extension::None
        });
        self.x96_from = b.at().div_ceil(32);
        Ok(())
    }

    /// Read the X96 extension, from `outside` or the frame itself. One that can't be read is left
    /// out.
    pub fn read_x96(&mut self, packet: &[u8], h: &Header, outside: Option<&[u8]>) {
        let frame = &packet[..h.size.min(packet.len())];
        let _ = match outside {
            Some(data) => self.x96.read_outside(data, h, &self.parts, self.channels),
            None if h.extension == Some(2) => self.x96.read_inside(frame, self.x96_from, h, &self.parts, self.channels),
            None => Ok(()),
        }
        .inspect_err(|_| self.x96.channels = 0);
    }

    pub fn has_x96(&self) -> bool {
        self.x96.channels > 0
    }

    /// Look for XCH from the end of the frame on, as its sync word may be found by chance in
    /// front of it: its size must reach just to the frame's end.
    fn read_xch(&mut self, frame: &[u8], first_word: usize, h: &Header) -> Result<Extension> {
        for at in (first_word..frame.len() / 4).rev().map(|w| 4 * w) {
            if word(frame, at) != XCH_SYNC {
                continue;
            }
            let next = word(frame, at + 4);
            let (size, distance) = ((next >> 22) as usize + 1, frame.len() - at);
            // One channel. Old streams count one byte less.
            if size >= 96 && (size == distance || size - 1 == distance) && next >> 15 & 0x7f == 8 {
                self.read_channels(&mut Bits::new(frame, 8 * at + 49), h, 1, None)?;
                return Ok(Extension::Xch);
            }
        }
        Ok(Extension::None)
    }

    /// Read the XXCH extension at the bit `start`.
    fn read_xxch(&mut self, data: &[u8], start: usize, h: &Header, check: bool) -> Result<Extension> {
        use speaker::*;
        let mut b = Bits::new(data, start);
        if b.get(32) != XXCH_SYNC {
            return damaged("XXCH sync");
        }
        let head = start + 8 * (b.get(6) as usize + 1);
        if check && !sound(data, start + 32, head) {
            return damaged("XXCH header's check");
        }
        let set_check = b.flag();
        let mask_bits = b.get(5) + 1;
        if mask_bits as usize <= CS {
            return damaged("XXCH speakers");
        }
        if b.get(2) > 0 {
            return unsupported("several sets of channels in XXCH");
        }
        let size = 8 * (b.get(14) as usize + 1);
        let core = b.get(mask_bits);
        // The core's surrounds may be said to be at the sides.
        let mut have = h.speakers().iter().fold(0, |m, s| m | 1 << s) | u32::from(h.lfe > 0) << LFE;
        for (back, side) in [(LS, LSS), (RS, RSS)] {
            if have >> back & 1 == 1 && core >> side & 1 == 1 {
                have ^= 1 << back | 1 << side;
            }
        }
        if core != have || b.at() > head {
            return damaged("XXCH header");
        }
        let mut b = Bits::new(data, head);
        let end = head + 8 * (b.get(7) as usize + 1);
        if set_check && !sound(data, head, end) {
            return damaged("XXCH channels' check");
        }
        let channels = b.get(3) as usize + 1;
        let added = b.get(mask_bits - CS as u32) << CS;
        if self.channels + channels > CHANNELS || added.count_ones() as usize != channels || added & core != 0 {
            return damaged("XXCH speakers");
        }
        let mut mixed = None;
        if b.flag() {
            let embedded = b.flag();
            let index = (4 * b.get(6) as usize).wrapping_sub(44);
            let Some(&inverse) = INV_DMIX.get(index) else { return damaged("XXCH downmix") };
            let mut masks = [0; CHANNELS];
            for m in &mut masks[..channels] {
                *m = b.get(mask_bits);
                if *m & !core != 0 {
                    return damaged("XXCH downmix");
                }
            }
            let mut by = [[0; 32]; CHANNELS];
            for (by, mask) in by.iter_mut().zip(masks) {
                for (_, by) in by.iter_mut().enumerate().filter(|(s, _)| mask >> s & 1 == 1) {
                    let (positive, level) = (b.flag(), b.get(6) as usize);
                    let v = match level {
                        0 => 0,
                        l => match DMIX.get(4 * l - 4) {
                            Some(v) => *v,
                            None => return damaged("XXCH downmix"),
                        },
                    };
                    *by = norm(if positive { v } else { -v } as i64 * inverse as i64, 16);
                }
            }
            mixed = embedded.then_some((inverse, by));
        }
        self.read_channels(&mut b, h, channels, Some(end))?;
        if b.at() > head + size {
            return damaged("XXCH channels");
        }
        Ok(Extension::Xxch(Xxch { core, added, channels, mixed }))
    }

    /// Read `count` channels more. The first ones are the core's and have the LFE with them;
    /// `xxch` is where the coding header of that extension ends.
    fn read_channels(&mut self, b: &mut Bits, h: &Header, count: usize, xxch: Option<usize>) -> Result<()> {
        let first = self.channels;
        let end = first + count;
        if end > CHANNELS {
            return damaged("too many channels");
        }
        self.read_coding(b, h, first, end, xxch)?;
        if !h.goes_on {
            for r in row(first, 0) / ROW..row(end, 0) / ROW {
                self.bands[r * ROW..][..PAST].fill(0);
            }
        }
        let codes = &*CODES;
        let mut at = 0;
        for subframe in 0..self.parts.len() {
            if first == 0 {
                self.parts[subframe] = b.get(2) as usize + 1;
                b.skip(3);
            }
            let parts = self.parts[subframe];
            if at + parts * PART > h.blocks {
                return damaged("subframes too long");
            }
            self.read_side(b, h, codes, first, end, parts)?;
            read_samples(self, b, h, codes, first, end, parts, at)?;
            at += parts * PART;
        }
        if at != h.blocks || b.overran() {
            return damaged("subframes too short");
        }
        self.channels = end;
        // The last samples are the next frame's past. Bands without any are silent.
        for channel in first..end {
            for band in 0..BANDS {
                let r = row(channel, band);
                if band < self.used(channel) {
                    self.bands.copy_within(r + h.blocks - PAST..r + h.blocks, r - PAST);
                } else {
                    self.bands[r - PAST..r + h.blocks].fill(0);
                }
            }
        }
        Ok(())
    }

    /// How many bands of a channel have samples, their own or another channel's.
    fn used(&self, channel: usize) -> usize {
        let c = &self.coding[channel];
        if c.joint > 0 { c.bands.max(self.coding[c.joint - 1].bands) } else { c.bands }
    }

    fn read_coding(&mut self, b: &mut Bits, h: &Header, first: usize, end: usize, xxch: Option<usize>) -> Result<()> {
        let set = &mut self.coding[first..end];
        for c in &mut *set {
            c.bands = b.get(5) as usize + 2;
        }
        for c in &mut *set {
            c.vectors_from = b.get(5) as usize + 1;
        }
        for c in &mut *set {
            c.joint = b.get(3) as usize;
            if c.joint > 0 && xxch.is_some() {
                c.joint += first - 1;
            }
        }
        for c in &mut *set {
            c.transition = b.get(2) as usize;
        }
        for c in &mut *set {
            c.scale = b.get(3) as usize;
        }
        for c in &mut *set {
            c.allocation = b.get(3) as usize;
        }
        if set.iter().any(|c| c.bands > BANDS || c.joint > end || c.scale == 7 || c.allocation == 7) {
            return damaged("coding header");
        }
        for (i, &bits) in CHOICE_BITS.iter().enumerate() {
            for c in &mut *set {
                c.choice[i] = b.get(bits) as u8;
            }
        }
        for (i, &huffman) in HUFFMAN_CHOICES.iter().enumerate() {
            for c in &mut *set {
                c.adjustment[i] = ADJUSTMENTS[if c.choice[i] < huffman { b.get(2) as usize } else { 0 }];
            }
        }
        match xxch {
            Some(end) if b.at() > end => return damaged("XXCH coding header"),
            Some(end) => b.skip(end - b.at()),
            None if h.crc => b.skip(16),
            None => {}
        }
        Ok(())
    }

    fn read_side(&mut self, b: &mut Bits, h: &Header, codes: &Codes, first: usize, end: usize, parts: usize) -> Result<()> {
        for ch in first..end {
            for p in &mut self.side[ch].predictor[..self.coding[ch].bands] {
                *p = b.flag().then_some(0);
            }
        }
        for ch in first..end {
            for p in self.side[ch].predictor[..self.coding[ch].bands].iter_mut().flatten() {
                *p = b.get(12) as u16;
            }
        }
        for ch in first..end {
            let c = &self.coding[ch];
            for a in &mut self.side[ch].allocation[..c.vectors_from] {
                let v = match codes.allocation.get(c.allocation) {
                    Some(code) => b.code(code),
                    None => b.get(c.allocation as u32 - 1) as i32,
                };
                if !(0..=MOST_ALLOCATION).contains(&v) {
                    return damaged("allocation");
                }
                *a = v as u8;
            }
        }
        for ch in first..end {
            let (c, s) = (&self.coding[ch], &mut self.side[ch]);
            s.transition = [0; BANDS];
            // With one part there is nothing to change.
            if parts > 1 {
                for band in (0..c.vectors_from).filter(|b| s.allocation[*b] > 0) {
                    s.transition[band] = b.code(&codes.transition[c.transition]) as u8;
                }
            }
        }
        for ch in first..end {
            let (c, s) = (&self.coding[ch], &mut self.side[ch]);
            let mut index = 0;
            for band in 0..c.bands.max(c.vectors_from) {
                let vector = band >= c.vectors_from;
                s.scales[band] = [0; 2];
                if !vector && s.allocation[band] == 0 {
                    continue;
                }
                index = scale_index(b, &codes.scale, c.scale, index);
                s.scales[band][0] = scale(c.scale, index)?;
                if !vector && s.transition[band] > 0 {
                    index = scale_index(b, &codes.scale, c.scale, index);
                    s.scales[band][1] = scale(c.scale, index)?;
                }
            }
        }
        let mut kinds = [0; CHANNELS];
        for ch in (first..end).filter(|c| self.coding[*c].joint > 0) {
            kinds[ch] = b.get(3) as usize;
            if kinds[ch] == 7 {
                return damaged("joint scale factors");
            }
        }
        for ch in first..end {
            let c = &self.coding[ch];
            if c.joint > 0 {
                for band in c.bands..self.coding[c.joint - 1].bands {
                    self.side[ch].joint_scales[band] = joint_scale(b, &codes.scale, kinds[ch])?;
                }
            }
        }
        if h.dynamic_range && first == 0 {
            b.skip(8);
        }
        if h.crc {
            b.skip(16);
        }
        Ok(())
    }

    /// Make the frame's samples, at twice the rate if `double`; `x96` adds that extension's bands.
    pub fn synthesise(&mut self, h: &Header, double: bool, x96: bool) -> Result<()> {
        if h.lfe == 1 {
            return unsupported("this rate of the LFE");
        }
        if std::mem::replace(&mut self.doubled, double) != double {
            self.forget_output();
        }
        self.plane_of = [None; speaker::COUNT];
        for (channel, speaker) in self.speakers(h)?.into_iter().enumerate() {
            self.plane_of[speaker] = Some(channel);
        }
        let samples = h.samples() << double as u32;
        let planes = self.channels + usize::from(h.lfe > 0);
        if self.planes.len() < planes {
            self.planes.resize_with(planes, Vec::new);
        }
        for plane in &mut self.planes[..planes] {
            plane.resize(samples, 0);
        }
        for ch in 0..self.channels {
            let used = self.used(ch).min(BANDS);
            let rows = &self.bands[row(ch, 0) - PAST..row(ch + 1, 0) - PAST];
            let (synth, plane) = (&mut self.synths[ch], &mut self.planes[ch]);
            // Frames have a multiple of eight samples in each band.
            let take = |row: &[i32], block: usize| -> Lanes { std::array::from_fn(|t| number(row[PAST + block + t])) };
            if !double {
                let mut bands = [[ZERO; LANES]; 32];
                for (block, to) in plane.chunks_exact_mut(32 * LANES).enumerate() {
                    for (v, row) in bands[..used].iter_mut().zip(rows.chunks_exact(ROW)) {
                        *v = take(row, block * LANES);
                    }
                    synth.make_32(h.perfect, &bands, to);
                }
                continue;
            }
            let high = x96.then(|| self.x96.rows(ch)).flatten();
            for (block, to) in plane.chunks_exact_mut(64 * LANES).enumerate() {
                let mut bands = [[ZERO; LANES]; 64];
                for (v, row) in bands[..used].iter_mut().zip(rows.chunks_exact(ROW)) {
                    *v = take(row, block * LANES);
                }
                if let Some(high) = high {
                    for (v, row) in bands.iter_mut().zip(high.chunks_exact(ROW)) {
                        let high = take(row, block * LANES);
                        v.iter_mut().zip(high).for_each(|(v, high)| *v += high);
                    }
                }
                synth.make_64(&bands, to);
            }
        }
        if h.lfe > 0 {
            let plane = &mut self.planes[self.channels];
            let n = 64 * self.lfe_count;
            let from = plane.len() - n;
            interpolate(&self.lfe[1..LFE_PAST + self.lfe_count], &mut plane[from..]);
            if double {
                lfe_to_double_rate(plane, &mut self.lfe_last);
            }
            self.lfe.copy_within(self.lfe_count..self.lfe_count + LFE_PAST, 0);
        }
        Ok(())
    }

    /// The speakers of the channels and the LFE.
    pub fn speakers(&self, h: &Header) -> Result<Vec<usize>> {
        use speaker::*;
        let mut all = h.speakers().to_vec();
        match self.extension {
            Extension::None => {}
            Extension::Xch => all.push(CS),
            Extension::Xxch(x) => {
                for s in &mut all {
                    // As the extension has it.
                    *s = match *s {
                        LS if x.core >> LS & 1 == 0 => LSS,
                        RS if x.core >> RS & 1 == 0 => RSS,
                        s => s,
                    };
                }
                all.extend((0..32).filter(|s| x.added >> s & 1 == 1));
            }
        }
        if h.lfe > 0 {
            all.push(LFE);
        }
        if all.iter().any(|s| *s >= COUNT) { damaged("speakers") } else { Ok(all) }
    }

    /// For the core heard by itself: take out of its channels what was mixed into them.
    pub fn unmix(&mut self, h: &Header) {
        use speaker::*;
        let plane_of = self.plane_of;
        match &self.extension {
            Extension::Xch if h.surround_mixed && h.arrangement >= 8 => {
                // The square root of a half.
                for s in [LS, RS] {
                    subtract(&mut self.planes, plane_of[s], h.speakers().len(), 5_931_520, 23);
                }
            }
            Extension::Xxch(Xxch { core, channels, mixed: Some((inverse, by)), .. }) => {
                for plane in (0..COUNT).filter(|s| core >> s & 1 == 1).filter_map(|s| plane_of[s]) {
                    for v in &mut self.planes[plane] {
                        *v = norm(*v as i64 * *inverse as i64, 16);
                    }
                }
                for (ch, by) in by[..*channels].iter().enumerate() {
                    for (to, by) in plane_of.iter().zip(by) {
                        subtract(&mut self.planes, *to, h.speakers().len() + ch, *by, 15);
                    }
                }
            }
            Extension::None => {
                let front = (h.front_sums && h.arrangement > 0) || h.arrangement == 3;
                let surround = h.surround_sums && h.arrangement >= 8;
                for (l, r) in [(front, L, R), (surround, LS, RS)].iter().filter(|p| p.0).map(|p| (p.1, p.2)) {
                    let (Some(l), Some(r)) = (plane_of[l], plane_of[r]) else { continue };
                    if let Ok([l, r]) = self.planes.get_disjoint_mut([l, r]) {
                        for (l, r) in l.iter_mut().zip(r) {
                            (*l, *r) = (l.wrapping_add(*r), l.wrapping_sub(*r));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

compiled! {
    /// Read the samples of a subframe of `parts` parts, which begins `at` that place of the frame.
    read_samples = plain_read_samples(core: &mut Core, b: &mut Bits, h: &Header, codes: &Codes, first: usize, end: usize, parts: usize, at: usize) -> Result<()>
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn plain_read_samples<const FMA: bool>(core: &mut Core, b: &mut Bits, h: &Header, codes: &Codes, first: usize, end: usize, parts: usize, at: usize) -> Result<()> {
    let samples = parts * PART;
    for ch in first..end {
        let c = &core.coding[ch];
        for band in c.vectors_from..c.bands {
            let from = &HIGH_BANDS[b.get(10) as usize];
            vector(from, core.side[ch].scales[band][0], &mut core.bands[row(ch, band) + at..][..samples]);
        }
    }
    if first == 0 && h.lfe > 0 {
        let to = &mut core.lfe[LFE_PAST + core.lfe_count..][..2 * h.lfe * parts];
        core.lfe_count += to.len();
        for v in &mut *to {
            *v = b.signed(8);
        }
        let scale = (scale(6, b.get(8) as i32)? as i64 * LFE_STEP + (1 << 22)) >> 23;
        for v in to {
            *v = clip23((*v as i64 * scale) >> 4);
        }
    }
    for part in 0..parts {
        for ch in first..end {
            let (c, s) = (&core.coding[ch], &core.side[ch]);
            for band in 0..c.vectors_from {
                let to = core.bands[row(ch, band) + at + part * PART..].first_chunk_mut().unwrap();
                let allocation = s.allocation[band] as usize;
                if allocation == 0 {
                    to.fill(0);
                    continue;
                }
                quantised(b, codes, &c.choice, allocation, to)?;
            }
        }
        if (part + 1 == parts || h.part_syncs) && b.get(16) != 0xffff {
            return damaged("subframe's sync");
        }
    }
    // Scaled in whole rows, as vectors can't soon read what was written one by one.
    let steps = if h.fine { &LOSSLESS_STEP } else { &LOSSY_STEP };
    for ch in first..end {
        let (c, s) = (&core.coding[ch], &core.side[ch]);
        for band in (0..c.vectors_from).filter(|b| s.allocation[*b] > 0) {
            let allocation = s.allocation[band] as usize;
            let huffman = in_huffman(codes, &c.choice, allocation);
            let row = &mut core.bands[row(ch, band) + at..][..samples];
            let transition = s.transition[band] as usize;
            let (before, after) = row.split_at_mut(if transition > 0 { samples.min(transition * PART) } else { samples });
            for (row, scale) in [before, after].into_iter().zip(s.scales[band]) {
                if !row.is_empty() {
                    let scale = if huffman { clip23((c.adjustment[allocation - 1] as i64 * scale as i64) >> 22) } else { scale };
                    step(steps[allocation], scale).row::<FMA>(row);
                }
            }
        }
    }
    let mut waiting = None;
    for ch in first..end {
        for band in 0..core.coding[ch].bands {
            let Some(p) = core.side[ch].predictor[band] else { continue };
            let from = row(ch, band) + at - PAST;
            waiting = match waiting {
                None => Some((from, p)),
                Some((other, q)) => {
                    let n = PAST + samples;
                    predict_two(core.bands.get_disjoint_mut([other..other + n, from..from + n]).unwrap(), [q, p]);
                    None
                }
            };
        }
    }
    if let Some((from, p)) = waiting {
        predict(&mut core.bands[from..][..PAST + samples], p);
    }
    for ch in first..end {
        let c = core.coding[ch];
        if c.joint > 0 {
            for band in c.bands..core.coding[c.joint - 1].bands {
                let scale = core.side[ch].joint_scales[band];
                take_joint::<FMA>(&mut core.bands, row(c.joint - 1, band) + at, row(ch, band) + at, samples, scale);
            }
        }
    }
    Ok(())
}

/// Take `by` times (over 2^`bits`) the plane `what` from another.
fn subtract(planes: &mut [Vec<i32>], from: Option<usize>, what: usize, by: i32, bits: u32) {
    let Some(from) = from.filter(|f| *f != what && by != 0) else { return };
    if let Ok([to, what]) = planes.get_disjoint_mut([from, what]) {
        for (to, v) in to.iter_mut().zip(what) {
            *to = to.wrapping_sub(norm(*v as i64 * by as i64, bits));
        }
    }
}

/// Look for XXCH from the end of the frame on: its header must have the right check. The bit it
/// begins at.
fn find_xxch(packet: &[u8], size: usize, first_word: usize) -> Option<usize> {
    (first_word..size.min(packet.len()) / 4).rev().map(|w| 4 * w).find_map(|at| {
        let head = (word(packet, at + 4) >> 26) as usize + 1;
        let found = word(packet, at) == XXCH_SYNC && head >= 11 && packet.get(at + 4..at + head).is_some_and(|d| crc16(d) == 0);
        found.then_some(8 * at)
    })
}
