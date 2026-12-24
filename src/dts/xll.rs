// Ported from the DTS decoder of the Rust crates karbon-audio and karbon-audio-lgpl 0.3.6, which
// follows FFmpeg's (libavcodec/dca*.c).
//
// Copyright 2016 foo86 and FFmpeg's other authors
// Copyright 2026 LaRevueGeeK
//
// Licensed under the GNU Lesser General Public License, version 2.1 or later: see COPYING.DTS at
// the root of this repository for the full text.

//! The lossless extension (XLL), which makes DTS-HD Master Audio.
//!
//! A frame has sets of channels. The first one is stereo or 5.1 as a rule, and each of the others
//! has channels that were mixed into those before, which is undone here. A set's samples are in
//! segments: Rice codes of what is left after prediction, with the lowest bits apart. A channel
//! holds all of the sound or only the difference to the core's. Above 96 kHz there are two bands,
//! the lower and the upper half of the spectrum.
//!
//! A frame may reach into the next substream, so that the bit rate has no peaks.

use super::bits::{sound, Bits};
use super::exss;
use super::tables::{BAND_JOIN, DMIX, INV_DMIX, REFLECTION};
use super::{clip23, damaged, norm, speaker, unsupported, Result};

const SYNC: u32 = 0x41a2_9547;
const CHANNELS: usize = 16;
const ORDER: usize = 16;
/// Samples before a band's first, which joining two bands needs.
const PAST: usize = 8;
/// More than frames may leave for later.
const MOST_KEPT: usize = 256 << 10;

pub const RATES: [u32; 16] = [
    8_000, 16_000, 32_000, 64_000, 128_000, 22_050, 44_100, 88_200, 176_400, 352_800, 12_000, 24_000, 48_000, 96_000, 192_000, 384_000,
];
/// The channels of the mixes a first set may describe.
const FIRST_MIXES: [usize; 7] = [1, 2, 2, 3, 3, 4, 4];

fn times(a: i32, b: i32, bits: u32) -> i32 {
    norm(a as i64 * b as i64, bits)
}

/// One band of a set's channels.
#[derive(Default)]
struct Band {
    /// Channels are the difference to the one before, times this over 8, and in another order.
    paired: bool,
    order: [u8; CHANNELS],
    pair: [i32; CHANNELS / 2],
    /// The adaptive predictors' orders and their reflection coefficients, or else how many times
    /// the samples are summed up.
    adaptive: [u8; CHANNELS],
    fixed: [u8; CHANNELS],
    reflection: [[i32; ORDER]; CHANNELS],
    mixed: bool,
    /// The bytes of the low bits in each segment, and how many of a sample's.
    low_bytes: usize,
    low_bits: [u8; CHANNELS],
    /// Low bits that are 0 and left out.
    zero_bits: [u8; CHANNELS],
    /// By channel, after `PAST` samples.
    samples: Vec<Vec<i32>>,
    low: Vec<Vec<i32>>,
}

/// How a segment's samples are coded. A segment may go on with what the one before had.
#[derive(Clone, Copy, Default)]
struct Coding {
    /// All channels alike.
    same: bool,
    rice: [bool; CHANNELS],
    /// The length of single large samples among the Rice codes, or 0.
    large: [u32; CHANNELS],
    /// The parameter for the first samples, those a predictor starts with, and for the rest.
    first: [u32; CHANNELS],
    rest: [u32; CHANNELS],
    firsts: [usize; CHANNELS],
}

#[derive(Default)]
struct Set {
    channels: usize,
    /// The channels that are whole and not a difference to the core.
    whole: u32,
    pcm_bits: u32,
    storage_bits: u32,
    /// Of one band.
    rate: u32,
    two_bands: bool,
    first: bool,
    mixed: bool,
    hierarchical: bool,
    /// Channels of the hierarchy in the sets before.
    before: usize,
    /// For each of those, how much of each of this set's channels is in it (times 2^15), how it
    /// was scaled (2^15), and one divided by that (2^16).
    mix: Vec<i32>,
    scale: Vec<i32>,
    inverse: Vec<i32>,
    mask: u32,
    speakers: [u8; CHANNELS],
    /// How many bits a coding parameter has.
    parameter_bits: u32,
    bands: [Band; 2],
    coding: Coding,
    /// The upper band's samples before the frame, which come with it.
    past: [[i32; PAST]; CHANNELS],
}

/// The common header's fields that the sets' headers need.
struct Frame {
    speakers: bool,
    sets: usize,
    mask_bits: u32,
    segment: usize,
    size_bits: u32,
    checks: u32,
    low: bool,
    size: usize,
}

/// The core's output, for the channels that are the difference to it.
pub struct CoreSamples<'a> {
    pub planes: &'a [Vec<i32>],
    pub plane_of: &'a [Option<usize>; speaker::COUNT],
    pub rate: u32,
    pub samples: usize,
}

impl CoreSamples<'_> {
    /// A speaker's samples. The core's surrounds may be the lossless part's at the sides.
    pub fn of(&self, s: usize) -> Option<&[i32]> {
        use speaker::*;
        let plane = self.plane_of.get(s).copied().flatten().or_else(|| match s {
            LSS => self.plane_of[LS],
            RSS => self.plane_of[RS],
            _ => None,
        })?;
        Some(&self.planes[plane])
    }
}

/// What a substream led to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Got {
    Frame,
    /// A frame whose segments couldn't all be read: they are silent.
    Damaged,
    /// No frame begins here, or it isn't complete yet.
    Nothing,
}

#[derive(Default)]
pub struct Xll {
    /// The beginning of a frame that a substream before had, and how many are still to come.
    kept: Vec<u8>,
    delay: u32,
    stream: Option<u32>,
    sets: Vec<Set>,
    /// How many of them the frame has.
    count: usize,
    bands: usize,
    segments: usize,
    segment: usize,
    size: usize,
    low: bool,
    fixed_low_bits: u32,
    /// The headers of the frame last begun were all read, so that they fit each other.
    known: bool,
    /// The rate, the samples per channel and the speakers after `finish`.
    pub rate: u32,
    pub samples: usize,
    pub mask: u32,
    /// The two bands joined, by set and channel.
    joined: Vec<Vec<Vec<i32>>>,
}

impl Xll {
    /// Forget what was kept.
    pub fn reset(&mut self) {
        self.kept.clear();
        self.delay = 0;
        self.stream = None;
    }

    /// Can the channels of the frame before stand in for one whose sync is missing?
    pub fn known(&self) -> bool {
        self.known
    }

    pub fn band_rate(&self) -> u32 {
        self.sets[0].rate
    }

    /// Bits of a sample as it is delivered: 16 or 24.
    pub fn bits(&self) -> u16 {
        if self.sets[0].storage_bits == 16 { 16 } else { 24 }
    }

    /// Do channels need the core? Several sets are only right when it was there for the packet
    /// before too.
    pub fn has_differences(&self) -> bool {
        self.sets[..self.count].iter().any(|s| s.whole != all(s.channels))
    }

    pub fn has_sets(&self) -> bool {
        self.count > 1
    }

    /// Read this substream's part.
    pub fn read(&mut self, data: &[u8], about: &exss::Xll) -> Result<Got> {
        if self.stream != Some(about.stream) {
            self.reset();
            self.stream = Some(about.stream);
        }
        if self.kept.is_empty() {
            return self.read_here(data, about);
        }
        let mut kept = std::mem::take(&mut self.kept);
        if kept.len() + data.len() > MOST_KEPT {
            self.delay = 0;
            return damaged("lossless frame too long");
        }
        kept.extend_from_slice(data);
        self.delay = self.delay.saturating_sub(1);
        if self.delay > 0 {
            self.kept = kept;
            return Ok(Got::Nothing);
        }
        let got = self.read_frame(&kept, about.speakers)?;
        if got == Got::Nothing || self.size > kept.len() {
            return damaged("lossless frame's sync");
        }
        kept.drain(..self.size);
        self.kept = kept;
        Ok(got)
    }

    fn read_here(&mut self, mut data: &[u8], about: &exss::Xll) -> Result<Got> {
        let mut got = self.read_frame(data, about.speakers)?;
        if let (Got::Nothing, Some((at, delay))) = (got, about.sync) {
            // The rest of a frame that began earlier. The next one begins further on.
            let Some(rest) = data.get(at..).filter(|r| !r.is_empty()) else { return Ok(got) };
            data = rest;
            if delay > 0 {
                self.kept.extend_from_slice(data);
                self.delay = delay;
                return Ok(got);
            }
            got = self.read_frame(data, about.speakers)?;
        }
        if got != Got::Nothing {
            let Some(rest) = data.get(self.size..) else { return damaged("lossless frame cut off") };
            self.kept.extend_from_slice(rest);
        }
        Ok(got)
    }

    fn read_frame(&mut self, data: &[u8], speakers: bool) -> Result<Got> {
        let mut b = Bits::new(data, 0);
        if b.get(32) != SYNC {
            return Ok(Got::Nothing);
        }
        self.known = false;
        if b.get(4) > 0 {
            return unsupported("this version of the lossless part");
        }
        let head = 8 * (b.get(8) as usize + 1);
        let bits = b.get(5) + 1;
        let size = b.get(bits) as usize;
        self.count = b.get(4) as usize + 1;
        let segments = b.get(4);
        let segment = b.get(4);
        let size_bits = b.get(5) + 1;
        let checks = b.get(2);
        self.low = b.flag();
        let mask_bits = b.get(5) + 1;
        self.fixed_low_bits = if self.low { b.get(4) } else { 0 };
        if size >= MOST_KEPT || segments > 10 || !(1..=9).contains(&segment) || segments + segment > 16 || b.at() > head || !sound(data, 32, head) {
            return damaged("lossless header");
        }
        (self.size, self.segments, self.segment) = (size + 1, 1 << segments, 1 << segment);
        let frame = Frame { speakers, sets: self.count, mask_bits, segment: self.segment, size_bits, checks, low: self.low, size: self.size };
        if self.sets.len() < self.count {
            self.sets.resize_with(self.count, Set::default);
        }
        let (mut at, mut before) = (head, 0);
        for i in 0..self.count {
            let (first, rest) = self.sets.split_at_mut(i);
            let set = &mut rest[0];
            set.before = before;
            at += set.read_header(data, at, first.first(), &frame)?;
            if set.hierarchical {
                before += set.channels;
            }
        }
        self.bands = self.sets[0].band_count();
        // A later set's scales count for the sets before it.
        for i in (1..self.count).rev() {
            if let Some(next) = self.next_mixed(i).filter(|_| self.sets[i].mixed_down()) {
                let (sets, later) = self.sets.split_at_mut(next);
                sets[i].scale_by(&later[0]);
            }
        }
        // How long each part is, then a check.
        let mut b = Bits::new(data, at);
        let parts = self.bands * self.segments * self.count;
        if parts > 1024 {
            return damaged("lossless parts");
        }
        let sizes: Vec<usize> = (0..parts).map(|_| b.get(size_bits) as usize + 1).collect();
        let start = b.at().next_multiple_of(8) + 16;
        if !sound(data, at, start) {
            return damaged("lossless parts' check");
        }
        let samples = self.segments * self.segment;
        for set in &mut self.sets[..self.count] {
            set.prepare(self.bands, samples);
        }
        self.known = true;
        let mut from = start / 8;
        let mut got = Got::Frame;
        let mut sizes = sizes.into_iter();
        for band in 0..self.bands {
            for segment in 0..self.segments {
                for set in &mut self.sets[..self.count] {
                    let to = from + sizes.next().unwrap_or(0);
                    if to > data.len().min(self.size) {
                        return damaged("lossless part's place");
                    }
                    let range = segment * self.segment..(segment + 1) * self.segment;
                    if set.read_part(&data[..to], from, band, range.clone()).is_err() {
                        set.silence(band, range);
                        got = Got::Damaged;
                    }
                    from = to;
                }
            }
        }
        Ok(got)
    }

    /// The next set after `i` whose channels were mixed into it.
    fn next_mixed(&self, i: usize) -> Option<usize> {
        (i + 1..self.count).find(|n| self.sets[i].hierarchical && self.sets[*n].mixed_down())
    }

    /// Make the samples of the frame read last. `lossy`: only of the core, with silence for the
    /// channels it hasn't.
    pub fn finish(&mut self, core: Option<&CoreSamples>, lossy: bool) -> Result<()> {
        let samples = self.segments * self.segment;
        if lossy {
            for set in &mut self.sets[..self.count] {
                for band in 0..self.bands {
                    set.silence(band, 0..samples);
                    set.bands[band].low_bits = [0; CHANNELS];
                    set.bands[band].zero_bits = [0; CHANNELS];
                    // Nothing is left to predict from.
                    set.bands[band].paired = false;
                }
                for ch in 0..set.channels {
                    if core.is_some_and(|c| c.of(set.speakers[ch] as usize).is_some()) {
                        set.whole &= !(1 << ch);
                    }
                }
                set.mixed &= set.first;
                for band in &mut set.bands {
                    band.mixed &= set.first;
                }
            }
            (self.low, self.fixed_low_bits) = (false, 0);
        }
        self.mask = 0;
        for i in 0..self.count {
            let next = self.next_mixed(i);
            let (sets, later) = self.sets.split_at_mut(i + 1);
            let set = &mut sets[i];
            set.bands[0].predict(set.channels, samples);
            if set.whole != all(set.channels) {
                let Some(core) = core.filter(|c| c.rate == set.rate && c.samples == samples) else { return damaged("lossless part without its core") };
                set.add_core(core, next.map(|n| &later[n - i - 1].inverse[..]), self.fixed_low_bits)?;
            }
            if self.low {
                set.add_low(0, self.fixed_low_bits, samples);
            }
            if self.bands > 1 {
                set.bands[1].predict(set.channels, samples);
                set.add_low(1, self.fixed_low_bits, samples);
            }
            self.mask |= set.mask;
        }
        for i in 1..self.count {
            if self.sets[i].mixed_down() {
                for band in 0..self.bands {
                    if self.sets[i].bands[band].mixed {
                        self.unmix(i, band);
                    }
                }
            }
        }
        if self.bands > 1 {
            self.joined.resize_with(self.count.max(self.joined.len()), Vec::new);
            for (set, to) in self.sets[..self.count].iter_mut().zip(&mut self.joined) {
                set.join(to, samples);
            }
        }
        self.rate = self.sets[0].rate * self.bands as u32;
        self.samples = samples * self.bands;
        Ok(())
    }

    /// Take the channels of the set `i` out of those before it.
    fn unmix(&mut self, i: usize, band: usize) {
        let (sets, later) = self.sets.split_at_mut(i);
        let from = &later[0];
        let mut by = from.mix.iter();
        let mut left = from.before;
        for set in sets.iter_mut().filter(|s| s.hierarchical) {
            if left == 0 {
                break;
            }
            left = left.saturating_sub(set.channels);
            for ch in 0..set.channels {
                for (source, &by) in by.by_ref().take(from.channels).enumerate() {
                    if by == 0 {
                        continue;
                    }
                    for (to, v) in set.bands[band].samples[ch][PAST..].iter_mut().zip(&from.bands[band].samples[source][PAST..]) {
                        *to = to.wrapping_sub(times(*v, by, 15));
                    }
                    if band > 0 {
                        for (to, v) in set.past[ch].iter_mut().zip(&from.past[source]) {
                            *to = to.wrapping_sub(times(*v, by, 15));
                        }
                    }
                }
            }
        }
    }

    /// A speaker's samples after `finish`, left-justified in 32 bits.
    pub fn put<'a>(&self, speaker: usize, to: impl Iterator<Item = &'a mut i32>) {
        // The last set that has it.
        for (i, set) in self.sets[..self.count].iter().enumerate().rev() {
            let Some(ch) = set.speakers[..set.channels].iter().position(|s| *s as usize == speaker) else { continue };
            let samples = if self.bands > 1 { &self.joined[i][ch][..] } else { &set.bands[0].samples[ch][PAST..] };
            let bits = self.bits() as u32;
            let (shift, most) = (bits - set.pcm_bits.min(bits), 1 << (bits - 1));
            for (to, v) in to.zip(samples) {
                *to = v.wrapping_shl(shift).clamp(-most, most - 1) << (32 - bits);
            }
            return;
        }
    }
}

/// A mask of the first `channels`.
fn all(channels: usize) -> u32 {
    (1 << channels) - 1
}

impl Set {
    /// Not the first set, and mixed into those before it.
    fn mixed_down(&self) -> bool {
        !self.first && self.mixed && self.hierarchical
    }

    fn band_count(&self) -> usize {
        if self.two_bands { 2 } else { 1 }
    }

    /// Read the header at the bit `start`, and return its length.
    fn read_header(&mut self, data: &[u8], start: usize, first: Option<&Set>, f: &Frame) -> Result<usize> {
        let mut b = Bits::new(data, start);
        let size = 8 * (b.get(10) as usize + 1);
        if !sound(data, start, start + size) {
            return damaged("lossless channels' check");
        }
        self.channels = b.get(4) as usize + 1;
        self.whole = b.get(self.channels as u32);
        self.pcm_bits = b.get(5) + 1;
        self.storage_bits = b.get(5) + 1;
        if !matches!(self.storage_bits, 16 | 20 | 24) {
            return unsupported("samples of this size");
        }
        if self.pcm_bits > self.storage_bits {
            return damaged("lossless sample size");
        }
        self.rate = RATES[b.get(4) as usize];
        if self.rate > 192_000 || b.get(2) > 0 {
            return unsupported("this sample rate");
        }
        if b.get(2) > 0 {
            return unsupported("channels in place of others");
        }
        (self.mix.clear(), self.scale.clear(), self.inverse.clear());
        if f.speakers {
            self.first = b.flag();
            if self.first != first.is_none() {
                return damaged("lossless channels' order");
            }
            let mix = b.flag();
            self.mixed = mix && b.flag();
            let mut to = self.before;
            if mix && self.first {
                match FIRST_MIXES.get(b.get(3) as usize) {
                    Some(n) => to = *n,
                    None => return damaged("lossless mix"),
                }
            }
            self.hierarchical = b.flag();
            if !self.hierarchical && f.sets > 1 {
                return unsupported("channels apart from the others");
            }
            if mix {
                self.read_mix(&mut b, to)?;
            }
            if !b.flag() {
                return unsupported("channels without a speaker");
            }
            self.mask = b.get(f.mask_bits);
            if self.mask.count_ones() as usize != self.channels {
                return damaged("lossless speakers");
            }
            for (to, s) in self.speakers.iter_mut().zip((0..32).filter(|s| self.mask >> s & 1 == 1)) {
                *to = s;
            }
        } else {
            if self.channels != 2 || f.sets > 1 || b.flag() {
                return unsupported("channels without a speaker");
            }
            (self.first, self.mixed, self.hierarchical) = (true, false, false);
            self.mask = speaker::STEREO;
            self.speakers[..2].copy_from_slice(&[speaker::L as u8, speaker::R as u8]);
        }
        self.two_bands = self.rate > 96_000;
        if self.two_bands {
            if b.flag() {
                return unsupported("more than two bands");
            }
            self.rate /= 2;
        }
        if first.is_some_and(|f| (f.two_bands, f.rate, f.pcm_bits, f.storage_bits) != (self.two_bands, self.rate, self.pcm_bits, self.storage_bits)) {
            return unsupported("channels of different kinds");
        }
        self.parameter_bits = if self.storage_bits > 16 { 5 } else { 4 };
        if (f.sets > 1 || self.two_bands) && self.parameter_bits < 5 {
            self.parameter_bits += 1;
        }
        for i in 0..self.band_count() {
            self.bands[i].read_header(&mut b, i > 0, self.channels, self.mixed, f)?;
        }
        if b.at() > start + size {
            return damaged("lossless channels' header");
        }
        Ok(size)
    }

    fn read_mix(&mut self, b: &mut Bits, to: usize) -> Result<()> {
        for _ in 0..to {
            let mut inverse = 0;
            if !self.first {
                let (positive, index) = (b.flag(), b.get(8) as usize);
                let mut scale = 0;
                if index > 0 {
                    match (DMIX.get(index - 1), (index - 1).checked_sub(40).and_then(|i| INV_DMIX.get(i))) {
                        (Some(s), Some(i)) => (scale, inverse) = (*s, *i),
                        _ => return damaged("lossless mix"),
                    }
                }
                self.scale.push(if positive { scale } else { -scale });
                self.inverse.push(if positive { inverse } else { -inverse });
            }
            for _ in 0..self.channels {
                let (positive, index) = (b.flag(), b.get(8) as usize);
                let mut by = match index {
                    0 => 0,
                    i => match DMIX.get(i - 1) {
                        Some(v) => *v,
                        None => return damaged("lossless mix"),
                    },
                };
                if !self.first {
                    by = times(inverse, by, 16);
                }
                self.mix.push(if positive { by } else { -by });
            }
        }
        Ok(())
    }

    /// Bring the mix to the scale that the later set `next` left the channels in.
    fn scale_by(&mut self, next: &Set) {
        for to in 0..self.before.min(next.scale.len()) {
            self.scale[to] = times(self.scale[to], next.scale[to], 15);
            self.inverse[to] = times(self.inverse[to], next.inverse[to], 16);
            for ch in 0..self.channels {
                let by = &mut self.mix[to * self.channels + ch];
                let scale = next.scale.get(self.before + ch).copied().unwrap_or(0);
                *by = times(times(*by, next.inverse[to], 16), scale, 15);
            }
        }
    }

    /// Have room for a frame's samples.
    fn prepare(&mut self, bands: usize, samples: usize) {
        for band in &mut self.bands[..bands] {
            band.samples.resize_with(self.channels, Vec::new);
            band.samples.iter_mut().for_each(|s| s.resize(PAST + samples, 0));
            if band.low_bytes > 0 {
                band.low.resize_with(self.channels, Vec::new);
                band.low.iter_mut().for_each(|s| s.resize(samples, 0));
            }
        }
    }

    fn silence(&mut self, band: usize, at: std::ops::Range<usize>) {
        if band > 0 && at.start == 0 {
            self.past = Default::default();
        }
        let band = &mut self.bands[band];
        for s in &mut band.samples {
            s[PAST + at.start..PAST + at.end].fill(0);
        }
        if band.low_bytes > 0 {
            for s in &mut band.low {
                s[at.clone()].fill(0);
            }
        }
    }

    /// Read a segment of a band, the samples `at`: from the byte `from` to the end of `data`.
    fn read_part(&mut self, data: &[u8], from: usize, band: usize, at: std::ops::Range<usize>) -> Result<()> {
        let mut b = Bits::new(data, 8 * from);
        let (first, count) = (at.start == 0, at.len());
        let location_bits = count.ilog2();
        let which = band;
        let band = &mut self.bands[band];
        let c = &mut self.coding;
        if first || !b.flag() {
            c.same = b.flag();
            let kinds = if c.same { 1 } else { self.channels };
            for i in 0..kinds {
                c.rice[i] = b.flag();
                c.large[i] = if !c.same && c.rice[i] && b.flag() { b.get(self.parameter_bits) + 1 } else { 0 };
            }
            for i in 0..kinds {
                // Plain numbers of one bit would be of no use, so 1 is 2.
                let mut parameter = || {
                    let v = b.get(self.parameter_bits);
                    if !c.rice[i] && v > 0 { v + 1 } else { v }
                };
                (c.first[i], c.firsts[i]) = (0, 0);
                if first {
                    c.first[i] = parameter();
                    let order = if c.same { band.adaptive[..self.channels].iter().max().copied().unwrap_or(0) } else { band.adaptive[i] };
                    c.firsts[i] = order as usize;
                }
                c.rest[i] = parameter();
            }
        }
        for ch in 0..self.channels {
            let i = if c.same { 0 } else { ch };
            let to = &mut band.samples[ch][PAST + at.start..PAST + at.end];
            let (firsts, rest) = to.split_at_mut(c.firsts[i].min(count));
            if !c.rice[i] {
                firsts.iter_mut().for_each(|v| *v = b.folded(c.first[i]));
                rest.iter_mut().for_each(|v| *v = b.folded(c.rest[i]));
                continue;
            }
            b.rice(c.first[i], firsts);
            if c.large[i] == 0 {
                b.rice(c.rest[i], rest);
                continue;
            }
            rest.fill(0);
            for _ in 0..b.get(location_bits) {
                match rest.get_mut(b.get(location_bits) as usize) {
                    Some(v) => *v = 1,
                    None => return damaged("lossless samples"),
                }
            }
            for v in rest {
                if *v == 1 {
                    *v = b.folded(c.large[i]);
                } else {
                    b.rice(c.rest[i], std::slice::from_mut(v));
                }
            }
        }
        if first && which > 0 {
            let bits = b.get(5) + 1;
            for past in &mut self.past[..self.channels] {
                for v in &mut past[1..] {
                    *v = b.signed(bits);
                }
            }
        }
        if band.low_bytes > 0 {
            // They end where the part ends.
            let Some(start) = (8 * data.len()).checked_sub(8 * band.low_bytes).filter(|s| *s >= b.at()) else { return damaged("lossless low bits") };
            b = Bits::new(data, start);
            for (low, bits) in band.low.iter_mut().zip(&band.low_bits).filter(|l| *l.1 > 0) {
                for v in &mut low[at.clone()] {
                    *v = b.get(*bits as u32) as i32;
                }
            }
        }
        if b.overran() { damaged("lossless samples") } else { Ok(()) }
    }

    /// By how much a channel's samples are shifted for the low bits.
    fn low_shift(&self, band: usize, ch: usize, fixed: u32) -> u32 {
        let (low, zero) = (self.bands[band].low_bits[ch] as u32, self.bands[band].zero_bits[ch] as u32);
        match (fixed, low, zero) {
            (0, 1.., 1..) => low + zero - 1,
            (0, ..) => low + zero,
            _ => fixed,
        }
    }

    /// Add the core to the channels that are the difference to it. `inverse`: one divided by the
    /// scales the next set was mixed with, which the core has too.
    fn add_core(&mut self, core: &CoreSamples, inverse: Option<&[i32]>, fixed: u32) -> Result<()> {
        for ch in (0..self.channels).filter(|ch| self.whole >> ch & 1 == 0) {
            let Some(from) = core.of(self.speakers[ch] as usize) else { return damaged("lossless channel without its core") };
            let shift = (24 + self.low_shift(0, ch, fixed)).wrapping_sub(self.pcm_bits);
            if shift > 24 {
                return damaged("lossless sample size");
            }
            let round = (1 << shift) >> 1;
            let to = &mut self.bands[0].samples[ch][PAST..];
            match inverse {
                Some(inverse) => {
                    let by = inverse.get(self.before + ch).copied().unwrap_or(0);
                    for (to, v) in to.iter_mut().zip(from) {
                        *to = to.wrapping_add(clip23((times(*v, by, 16).wrapping_add(round) >> shift) as i64));
                    }
                }
                None => {
                    for (to, v) in to.iter_mut().zip(from) {
                        *to = to.wrapping_add((v + round) >> shift);
                    }
                }
            }
        }
        Ok(())
    }

    fn add_low(&mut self, which: usize, fixed: u32, samples: usize) {
        for ch in 0..self.channels {
            let shift = self.low_shift(which, ch, fixed);
            let band = &mut self.bands[which];
            let to = &mut band.samples[ch][PAST..PAST + samples];
            if band.low_bits[ch] > 0 {
                let zero = band.zero_bits[ch] as u32;
                for (to, low) in to.iter_mut().zip(&band.low[ch]) {
                    *to = to.wrapping_shl(shift).wrapping_add(low.wrapping_shl(zero));
                }
            } else if shift > 0 {
                to.iter_mut().for_each(|v| *v = v.wrapping_shl(shift));
            }
        }
    }

    /// Make one row of samples out of the two bands of each channel.
    fn join(&mut self, to: &mut Vec<Vec<i32>>, samples: usize) {
        to.resize_with(self.channels, Vec::new);
        let [low, high] = &mut self.bands;
        for (ch, to) in to.iter_mut().enumerate() {
            let (low, high) = (&mut low.samples[ch][..], &mut high.samples[ch][PAST..]);
            low[..PAST].copy_from_slice(&self.past[ch]);
            let (by, by_later) = BAND_JOIN.split_at(4);
            lattice(&mut low[PAST..], high, by[0], 22);
            lattice(high, &low[PAST..], by[1], 22);
            lattice(&mut low[PAST..], high, by[2], 22);
            lattice(high, &low[PAST..], by[3], 22);
            for i in 0..8 {
                let low = &mut low[PAST - i..PAST - i + samples];
                lattice(low, high, by_later[i], 23);
                lattice(high, low, by_later[8 + i], 23);
                lattice(low, high, by_later[i], 23);
            }
            to.resize(2 * samples, 0);
            for ((to, high), low) in to.chunks_exact_mut(2).zip(high).zip(&low[1..]) {
                (to[0], to[1]) = (*high, *low);
            }
        }
    }
}

fn lattice(to: &mut [i32], from: &[i32], by: i32, bits: u32) {
    for (to, v) in to.iter_mut().zip(from) {
        *to = to.wrapping_sub(times(*v, by, bits));
    }
}

impl Band {
    fn read_header(&mut self, b: &mut Bits, upper: bool, channels: usize, mixed: bool, f: &Frame) -> Result<()> {
        self.paired = b.flag();
        self.order = std::array::from_fn(|i| i as u8);
        self.pair = [0; CHANNELS / 2];
        if self.paired && channels > 1 {
            let bits = (channels - 1).ilog2() + 1;
            let mut seen = 0;
            for o in &mut self.order[..channels] {
                *o = b.get(bits) as u8;
                seen |= 1 << *o;
            }
            if seen != all(channels) {
                return damaged("lossless channels' order");
            }
            for p in &mut self.pair[..channels / 2] {
                *p = if b.flag() { b.folded(7) } else { 0 };
            }
        }
        for a in &mut self.adaptive[..channels] {
            *a = b.get(4) as u8;
        }
        if self.adaptive[..channels].iter().any(|a| *a as usize > f.segment) {
            return damaged("lossless predictor");
        }
        for (to, a) in self.fixed[..channels].iter_mut().zip(self.adaptive) {
            *to = if a > 0 { 0 } else { b.get(2) as u8 };
        }
        for (to, a) in self.reflection[..channels].iter_mut().zip(self.adaptive) {
            for r in &mut to[..a as usize] {
                let v = b.folded(8);
                let Some(size) = REFLECTION.get(v.unsigned_abs() as usize) else { return damaged("lossless predictor") };
                *r = if v < 0 { -size } else { *size };
            }
        }
        self.mixed = mixed && (!upper || b.flag());
        (self.low_bytes, self.low_bits, self.zero_bits) = (0, [0; CHANNELS], [0; CHANNELS]);
        if if upper { b.flag() } else { f.low } {
            self.low_bytes = b.get(f.size_bits) as usize;
            if self.low_bytes > f.size {
                return damaged("lossless low bits");
            }
            if self.low_bytes > 0 && f.checks > if upper { 2 } else { 1 } {
                // With a check.
                self.low_bytes += 2;
            }
            for bits in &mut self.low_bits[..channels] {
                *bits = b.get(4) as u8;
            }
            if self.low_bytes == 0 && self.low_bits != [0; CHANNELS] {
                return damaged("lossless low bits");
            }
        }
        if if upper { b.flag() } else { f.low } {
            for bits in &mut self.zero_bits[..channels] {
                *bits = b.get(4) as u8;
            }
        }
        Ok(())
    }

    /// Undo the predictors, then the pairs.
    fn predict(&mut self, channels: usize, samples: usize) {
        for ch in 0..channels {
            let row = &mut self.samples[ch][PAST..PAST + samples];
            let order = self.adaptive[ch] as usize;
            if order == 0 {
                for _ in 0..self.fixed[ch] {
                    let mut sum = 0i32;
                    for v in &mut *row {
                        sum = sum.wrapping_add(*v);
                        *v = sum;
                    }
                }
                continue;
            }
            // The reflection coefficients make those of a sum, the oldest sample's first.
            let mut by = [0i32; ORDER];
            for (j, &r) in self.reflection[ch][..order].iter().enumerate() {
                for k in 0..j.div_ceil(2) {
                    let (a, b) = (by[k], by[j - 1 - k]);
                    by[k] = a.wrapping_add(times(r, b, 16));
                    by[j - 1 - k] = b.wrapping_add(times(r, a, 16));
                }
                by[j] = r;
            }
            by[..order].reverse();
            for i in order..samples {
                let mut sum = 0;
                for (v, by) in row[i - order..i].iter().zip(&by) {
                    sum += *v as i64 * *by as i64;
                }
                row[i] = row[i].wrapping_sub(clip23(norm(sum, 16) as i64));
            }
        }
        if self.paired {
            for (pair, by) in self.samples[..channels].chunks_exact_mut(2).zip(self.pair) {
                let [a, b] = pair else { continue };
                if by != 0 {
                    for (b, a) in b[PAST..].iter_mut().zip(&a[PAST..]) {
                        *b = b.wrapping_add(a.wrapping_mul(by).wrapping_add(4) >> 3);
                    }
                }
            }
            let mut coded = std::mem::take(&mut self.samples);
            self.samples.resize_with(channels, Vec::new);
            for (row, to) in coded.iter_mut().zip(self.order) {
                self.samples[to as usize] = std::mem::take(row);
            }
        }
    }
}
