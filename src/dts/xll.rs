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
use super::fast::{compiled, turn};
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

#[inline(always)]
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
    large: [u8; CHANNELS],
    /// The parameter for the first samples, those a predictor starts with, and for the rest.
    first: [u8; CHANNELS],
    rest: [u8; CHANNELS],
    firsts: [u8; CHANNELS],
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
        let mut parts = Vec::with_capacity(sizes.len());
        let mut from = start / 8;
        let mut sizes = sizes.into_iter();
        for band in 0..self.bands {
            for segment in 0..self.segments {
                for set in 0..self.count {
                    let to = from + sizes.next().unwrap_or(0);
                    if to > data.len().min(self.size) {
                        return damaged("lossless part's place");
                    }
                    parts.push(Part { set, band, start: segment * self.segment, from, to });
                    from = to;
                }
            }
        }
        let good = read_parts(&mut self.sets, data, &parts, self.segment);
        let got = if good { Got::Frame } else { Got::Damaged };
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
        for band in 0..self.bands {
            restore_all(&mut self.sets[..self.count], band, samples);
        }
        for i in 0..self.count {
            let next = self.next_mixed(i);
            let (sets, later) = self.sets.split_at_mut(i + 1);
            let set = &mut sets[i];
            set.bands[0].unpair(set.channels);
            if set.whole != all(set.channels) {
                let Some(core) = core.filter(|c| c.rate == set.rate && c.samples == samples) else { return damaged("lossless part without its core") };
                set.add_core(core, next.map(|n| &later[n - i - 1].inverse[..]), self.fixed_low_bits)?;
            }
            if self.low {
                set.add_low(0, self.fixed_low_bits, samples);
            }
            if self.bands > 1 {
                set.bands[1].unpair(set.channels);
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
                    take(&mut set.bands[band].samples[ch][PAST..], &from.bands[band].samples[source][PAST..], by);
                    if band > 0 {
                        take(&mut set.past[ch], &from.past[source], by);
                    }
                }
            }
        }
    }

    /// A speaker's samples after `finish`, and by how much they are still to be shifted for `bits`.
    pub fn samples_of(&self, speaker: usize) -> Option<(&[i32], u32)> {
        // The last set that has it.
        self.sets[..self.count].iter().enumerate().rev().find_map(|(i, set)| {
            let ch = set.speakers[..set.channels].iter().position(|s| *s as usize == speaker)?;
            let samples = if self.bands > 1 { &self.joined[i][ch][..] } else { &set.bands[0].samples[ch][PAST..] };
            let bits = self.bits() as u32;
            Some((&samples[..self.samples], bits - set.pcm_bits.min(bits)))
        })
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
                    add_scaled(to, from, by, shift);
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
            join_steps::<22>(&mut low[PAST..], high, by);
            for i in 0..8 {
                join_steps::<23>(&mut low[PAST - i..PAST - i + samples], high, &[by_later[i], by_later[8 + i], by_later[i]]);
            }
            to.resize(2 * samples, 0);
            for ((to, high), low) in to.chunks_exact_mut(2).zip(high).zip(&low[1..]) {
                (to[0], to[1]) = (*high, *low);
            }
        }
    }
}

compiled! {
    /// Take `by` times (over 2^15) one row from another.
    take = plain_take(to: &mut [i32], from: &[i32], by: i32)
}

#[inline(always)]
fn plain_take<const FMA: bool>(to: &mut [i32], from: &[i32], by: i32) {
    for (to, v) in to.iter_mut().zip(from) {
        *to = to.wrapping_sub(times(*v, by, 15));
    }
}

compiled! {
    /// Add a row of the core's, times `by` (over 2^16) and then over 2^`shift`, rounded both times.
    add_scaled = plain_add_scaled(to: &mut [i32], from: &[i32], by: i32, shift: u32)
}

#[inline(always)]
fn plain_add_scaled<const FMA: bool>(to: &mut [i32], from: &[i32], by: i32, shift: u32) {
    let round = (1 << shift) >> 1;
    for (to, v) in to.iter_mut().zip(from) {
        *to = to.wrapping_add((times(*v, by, 16).wrapping_add(round) >> shift).clamp(-(1 << 23), (1 << 23) - 1));
    }
}

compiled! {
    /// Some steps of joining two bands, by turns: the lower one less the upper one times a factor
    /// over 2^`BITS`, then the other way round.
    join_steps = plain_join_steps<BITS: i32>(low: &mut [i32], high: &mut [i32], by: &[i32])
}

#[inline(always)]
fn plain_join_steps<const FMA: bool, const BITS: i32>(low: &mut [i32], high: &mut [i32], by: &[i32]) {
    let n = low.len().min(high.len());
    let mut done = 0;
    if FMA && super::fast::vectors() {
        done = n - n % 8;
        // SAFETY: AVX2 is there, or NEON.
        unsafe { join_vectors::<BITS>(&mut low[..done], &mut high[..done], by) };
    }
    let (low, high) = (&mut low[done..n], &mut high[done..n]);
    for (i, by) in by.iter().enumerate() {
        let (to, from) = if i % 2 == 0 { (&mut *low, &*high) } else { (&mut *high, &*low) };
        for (to, v) in to.iter_mut().zip(from) {
            *to = to.wrapping_sub(times(*v, *by, BITS as u32));
        }
    }
}

/// The same for a multiple of eight samples, all steps at once for each eight.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn join_vectors<const BITS: i32>(low: &mut [i32], high: &mut [i32], by: &[i32]) {
    use std::arch::x86_64::*;
    let half = _mm256_set1_epi64x(1 << (BITS - 1));
    // The odd ones' results are wanted in the upper halves.
    let (down, up) = (_mm_cvtsi32_si128(BITS), _mm_cvtsi32_si128(32 - BITS));
    for (low, high) in low.chunks_exact_mut(8).zip(high.chunks_exact_mut(8)) {
        let (mut to, mut from) = (_mm256_loadu_si256(low.as_ptr().cast()), _mm256_loadu_si256(high.as_ptr().cast()));
        for by in by {
            let by = _mm256_set1_epi32(*by);
            let even = _mm256_srl_epi64(_mm256_add_epi64(_mm256_mul_epi32(from, by), half), down);
            let odd = _mm256_sll_epi64(_mm256_add_epi64(_mm256_mul_epi32(_mm256_srli_epi64::<32>(from), by), half), up);
            let next = _mm256_sub_epi32(to, _mm256_blend_epi32::<0xaa>(even, odd));
            (to, from) = (from, next);
        }
        if by.len() % 2 == 1 {
            (to, from) = (from, to);
        }
        _mm256_storeu_si256(low.as_mut_ptr().cast(), to);
        _mm256_storeu_si256(high.as_mut_ptr().cast(), from);
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
#[inline(always)]
unsafe fn join_vectors<const BITS: i32>(low: &mut [i32], high: &mut [i32], by: &[i32]) {
    use crate::flac::neon::*;
    for (low, high) in low.chunks_exact_mut(8).zip(high.chunks_exact_mut(8)) {
        let (mut to, mut from) = ([vld1q_s32(low.as_ptr()), vld1q_s32(low[4..].as_ptr())], [vld1q_s32(high.as_ptr()), vld1q_s32(high[4..].as_ptr())]);
        for by in by {
            let mut next = to;
            for q in 0..2 {
                let first = vrshrn_n_s64::<BITS>(vmull_n_s32(vget_low_s32(from[q]), *by));
                next[q] = vsubq_s32(to[q], vrshrn_high_n_s64::<BITS>(first, vmull_high_n_s32(from[q], *by)));
            }
            (to, from) = (from, next);
        }
        if by.len() % 2 == 1 {
            (to, from) = (from, to);
        }
        for q in 0..2 {
            vst1q_s32(low[4 * q..].as_mut_ptr(), to[q]);
            vst1q_s32(high[4 * q..].as_mut_ptr(), from[q]);
        }
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
unsafe fn join_vectors<const BITS: i32>(_: &mut [i32], _: &mut [i32], _: &[i32]) {
    unreachable!()
}

/// A segment of a band of a set: the bytes `from` to `to` of the frame, for the samples at `start`.
struct Part {
    set: usize,
    band: usize,
    start: usize,
    from: usize,
    to: usize,
}

/// A part that is being read. Its Rice codes are left to others, as those of two parts may be read
/// by turns.
struct Reading<'a> {
    data: &'a [u8],
    part: &'a Part,
    count: usize,
    b: Bits<'a>,
    coding: Coding,
    /// The channel whose turn it is.
    ch: usize,
    /// Which of its samples are still to be read.
    left: std::ops::Range<usize>,
}

impl<'a> Reading<'a> {
    /// Read the head of a part. A set's parts must be begun in their order, as they may go on with
    /// what the one before had.
    #[inline(always)]
    fn begin(set: &mut Set, data: &'a [u8], part: &'a Part, count: usize) -> Self {
        let mut b = Bits::until(data, 8 * part.from, part.to);
        let first = part.start == 0;
        let band = &set.bands[part.band];
        let c = &mut set.coding;
        if first || !b.flag() {
            c.same = b.flag();
            let kinds = if c.same { 1 } else { set.channels };
            for i in 0..kinds {
                c.rice[i] = b.flag();
                c.large[i] = if !c.same && c.rice[i] && b.flag() { b.get(set.parameter_bits) as u8 + 1 } else { 0 };
            }
            for i in 0..kinds {
                // Plain numbers of one bit would be of no use, so 1 is 2.
                let mut parameter = || {
                    let v = b.get(set.parameter_bits) as u8;
                    if !c.rice[i] && v > 0 { v + 1 } else { v }
                };
                (c.first[i], c.firsts[i]) = (0, 0);
                if first {
                    c.first[i] = parameter();
                    let order = if c.same { band.adaptive[..set.channels].iter().max().copied().unwrap_or(0) } else { band.adaptive[i] };
                    c.firsts[i] = order;
                }
                c.rest[i] = parameter();
            }
        }
        Reading { data, part, count, b, coding: *c, ch: 0, left: 0..0 }
    }

    /// The parameter of the channel's Rice codes.
    #[inline(always)]
    fn k(&self) -> u32 {
        self.coding.rest[if self.coding.same { 0 } else { self.ch }] as u32
    }

    /// The channel's samples that are still to be read.
    #[inline(always)]
    fn row<'s>(&self, set: &'s mut Set) -> &'s mut [i32] {
        let at = PAST + self.part.start;
        &mut set.bands[self.part.band].samples[self.ch][at + self.left.start..at + self.left.end]
    }

    /// Go on to the next channel with Rice codes. None when there is none, and then whether all was
    /// right.
    #[inline(always)]
    fn go_on(&mut self, set: &mut Set) -> Option<bool> {
        let c = &self.coding;
        let b = &mut self.b;
        let at = PAST + self.part.start;
        while self.ch < set.channels {
            let i = if c.same { 0 } else { self.ch };
            let to = &mut set.bands[self.part.band].samples[self.ch][at..at + self.count];
            let (firsts, rest) = to.split_at_mut((c.firsts[i] as usize).min(self.count));
            if !c.rice[i] {
                b.all_folded(c.first[i] as u32, firsts);
                b.all_folded(c.rest[i] as u32, rest);
                self.ch += 1;
                continue;
            }
            b.rice(c.first[i] as u32, firsts);
            if c.large[i] == 0 {
                self.left = firsts.len()..self.count;
                return None;
            }
            rest.fill(0);
            let location_bits = self.count.ilog2();
            for _ in 0..b.get(location_bits) {
                match rest.get_mut(b.get(location_bits) as usize) {
                    Some(v) => *v = 1,
                    None => return Some(false),
                }
            }
            for v in rest {
                if *v == 1 {
                    *v = b.folded(c.large[i] as u32);
                } else {
                    *v = b.rice_code(c.rest[i] as u32);
                }
            }
            self.ch += 1;
        }
        Some(self.finish(set))
    }

    /// The channel's Rice codes that are left.
    #[inline(always)]
    fn read_left(&mut self, set: &mut Set) {
        let k = self.k();
        let mut b = self.b.clone();
        b.rice(k, self.row(set));
        self.b = b;
        self.left = 0..0;
        self.ch += 1;
    }

    /// The part is over. What can't be right is silent.
    #[inline(always)]
    fn end(&self, set: &mut Set, right: bool) -> bool {
        if !right {
            set.silence(self.part.band, self.part.start..self.part.start + self.count);
        }
        right
    }

    /// What comes after the channels.
    #[inline(always)]
    fn finish(&mut self, set: &mut Set) -> bool {
        let b = &mut self.b;
        if self.part.start == 0 && self.part.band > 0 {
            let bits = b.get(5) + 1;
            for past in &mut set.past[..set.channels] {
                for v in &mut past[1..] {
                    *v = b.signed(bits);
                }
            }
        }
        let band = &mut set.bands[self.part.band];
        if band.low_bytes > 0 {
            // They end where the part ends.
            let Some(start) = (8 * self.part.to).checked_sub(8 * band.low_bytes).filter(|s| *s >= b.at()) else { return false };
            *b = Bits::until(self.data, start, self.part.to);
            for (low, bits) in band.low.iter_mut().zip(&band.low_bits).filter(|l| *l.1 > 0) {
                b.all(*bits as u32, &mut low[self.part.start..self.part.start + self.count]);
            }
        }
        !b.overran()
    }
}

/// How many samples of a segment are worth reading together with those of another, and how many are
/// better read by themselves at the end of a row.
#[cfg(target_arch = "x86_64")]
const LONG: usize = 128;
#[cfg(target_arch = "x86_64")]
const SHORT: usize = 32;

compiled! {
    /// Read a frame's parts, of `count` samples each. False when some can't be right: these are
    /// silent.
    read_parts = plain_read_parts(sets: &mut [Set], data: &[u8], parts: &[Part], count: usize) -> bool
}

#[inline(always)]
fn plain_read_parts<const FMA: bool>(sets: &mut [Set], data: &[u8], parts: &[Part], count: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    if FMA && count >= LONG {
        return read_by_turns(sets, data, parts, count);
    }
    let mut good = true;
    for part in parts {
        let set = &mut sets[part.set];
        let mut r = Reading::begin(set, data, part, count);
        good &= loop {
            match r.go_on(set) {
                None => r.read_left(set),
                Some(right) => break r.end(set, right),
            }
        };
    }
    good
}

/// The same with the Rice codes of two parts by turns, by assembly.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn read_by_turns(sets: &mut [Set], data: &[u8], parts: &[Part], count: usize) -> bool {
    let mut good = true;
    let mut parts = parts.iter();
    let mut two: [Option<Reading>; 2] = [None, None];
    loop {
        for r in &mut two {
            // Up to the next Rice codes, in this part or a later one.
            loop {
                if r.is_none() {
                    *r = parts.next().map(|p| Reading::begin(&mut sets[p.set], data, p, count));
                }
                let Some(reading) = r else { break };
                if !reading.left.is_empty() {
                    break;
                }
                let set = &mut sets[reading.part.set];
                match reading.go_on(set) {
                    // A row may be so short that nothing is left of it.
                    None if reading.left.is_empty() => reading.ch += 1,
                    None => break,
                    Some(right) => {
                        good &= reading.end(set, right);
                        *r = None;
                    }
                }
            }
        }
        let [a, b] = &mut two;
        let (a, b) = match (a, b) {
            (Some(a), Some(b)) => (a, b),
            (Some(r), None) | (None, Some(r)) => {
                r.read_left(&mut sets[r.part.set]);
                continue;
            }
            (None, None) => return good,
        };
        let (k_a, k_b) = (a.k(), b.k());
        let [row_a, row_b] = two_rows(sets, a, b);
        let done = Bits::rice_two((&mut a.b, k_a, row_a), (&mut b.b, k_b, row_b));
        a.left.start += done;
        b.left.start += done;
        // The shorter one's end, and the other's too when there isn't much left of it.
        let (left_a, left_b) = (a.left.len(), b.left.len());
        if left_a <= left_b.max(SHORT) || done == 0 {
            a.read_left(&mut sets[a.part.set]);
        }
        if left_b <= left_a.max(SHORT) || done == 0 {
            b.read_left(&mut sets[b.part.set]);
        }
    }
}

/// The rows that two parts are at.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn two_rows<'s>(sets: &'s mut [Set], a: &Reading, b: &Reading) -> [&'s mut [i32]; 2] {
    let at = |r: &Reading| PAST + r.part.start + r.left.start..PAST + r.part.start + r.left.end;
    let place = |r: &Reading| (r.part.set, r.part.band, r.ch);
    if place(a) == place(b) {
        let row = &mut sets[a.part.set].bands[a.part.band].samples[a.ch];
        return row.get_disjoint_mut([at(a), at(b)]).unwrap();
    }
    if a.part.set != b.part.set {
        let [x, y] = sets.get_disjoint_mut([a.part.set, b.part.set]).unwrap();
        return [a.row(x), b.row(y)];
    }
    let bands = &mut sets[a.part.set].bands;
    if a.part.band != b.part.band {
        let [x, y] = bands.get_disjoint_mut([a.part.band, b.part.band]).unwrap();
        return [&mut x.samples[a.ch][at(a)], &mut y.samples[b.ch][at(b)]];
    }
    let [x, y] = bands[a.part.band].samples.get_disjoint_mut([a.ch, b.ch]).unwrap();
    [&mut x[at(a)], &mut y[at(b)]]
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

    /// Undo the pairs, after the predictors.
    fn unpair(&mut self, channels: usize) {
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

/// The predictor that reflection coefficients make: what the samples before are multiplied by, the
/// last one's first.
fn sum_of(reflection: &[i32]) -> [i32; ORDER] {
    let mut by = [0i32; ORDER];
    for (j, &r) in reflection.iter().enumerate() {
        for k in 0..j.div_ceil(2) {
            let (a, b) = (by[k], by[j - 1 - k]);
            by[k] = a.wrapping_add(times(r, b, 16));
            by[j - 1 - k] = b.wrapping_add(times(r, a, 16));
        }
        by[j] = r;
    }
    by
}

/// Undo the predictors of a band of all sets.
fn restore_all(sets: &mut [Set], band: usize, samples: usize) {
    let mut rows = Vec::with_capacity(CHANNELS);
    for set in sets {
        let band = &mut set.bands[band];
        for (ch, row) in band.samples[..set.channels].iter_mut().enumerate() {
            let row = &mut row[PAST..PAST + samples];
            let order = band.adaptive[ch] as usize;
            if order > 0 {
                rows.push((row, sum_of(&band.reflection[ch][..order]), order));
                continue;
            }
            for _ in 0..band.fixed[ch] {
                let mut sum = 0i32;
                for v in &mut *row {
                    sum = sum.wrapping_add(*v);
                    *v = sum;
                }
            }
        }
    }
    // Alike ones together.
    rows.sort_by_key(|r| r.2);
    for rows in rows.chunks_mut(8) {
        restore(rows);
    }
}

/// Rows of the same length, each with its predictor and the order of that.
type Rows<'a> = [(&'a mut [i32], [i32; ORDER], usize)];

compiled! {
    /// Undo the predictors of up to eight rows, which are sorted by their order.
    restore = plain_restore(rows: &mut Rows)
}

#[inline(always)]
fn plain_restore<const FMA: bool>(rows: &mut Rows) {
    // Without AVX2 there is no good way to multiply in vectors on x86-64.
    if !FMA || !super::fast::vectors() || rows.len() == 1 {
        for (row, by, order) in rows {
            macro_rules! orders {
                ($($n:literal)*) => { match *order { $($n => restore_one::<$n>(row, by),)* _ => {} } };
            }
            orders!(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
        }
        return;
    }
    match rows.len() {
        ..=2 => restore_together::<1>(rows),
        ..=4 => restore_together::<2>(rows),
        ..=6 => restore_together::<3>(rows),
        _ => restore_together::<4>(rows),
    }
}

/// `N`: the order.
#[inline(always)]
fn restore_one<const N: usize>(row: &mut [i32], by: &[i32; ORDER]) {
    let mut last: [i64; N] = std::array::from_fn(|k| row.get(N - 1 - k).copied().unwrap_or(0) as i64);
    for v in row.iter_mut().skip(N) {
        let mut sum = 1i64 << 15;
        for k in (0..N).rev() {
            sum += last[k] * by[k] as i64;
        }
        for k in (1..N).rev() {
            last[k] = last[k - 1];
        }
        *v = v.wrapping_sub(clip23((sum >> 16) as i32 as i64));
        last[0] = *v as i64;
    }
}

/// How many samples of rows restored together are in order at a time.
const BLOCK: usize = 128;
/// Eight rows' samples, those of one time together: some before, then the block's.
type Block = [[i32; 8]; ORDER + BLOCK];

/// Up to twice `PAIRS` rows, each in its lane.
#[inline(always)]
fn restore_together<const PAIRS: usize>(rows: &mut Rows) {
    // All go on from the same place, that of the longest predictor.
    let most = rows.last().map_or(0, |r| r.2);
    let samples = rows[0].0.len();
    let mut by = [[0i32; 8]; ORDER];
    let mut x: Block = [[0; 8]; ORDER + BLOCK];
    for (lane, (row, from, order)) in rows.iter_mut().enumerate() {
        for i in *order..most.min(samples) {
            let sum = (0..*order).fold(1 << 15, |sum, k| sum + row[i - 1 - k] as i64 * from[k] as i64);
            row[i] = row[i].wrapping_sub(clip23((sum >> 16) as i32 as i64));
        }
        for k in 0..*order {
            by[k][lane] = from[k];
        }
        for k in 0..most.min(samples) {
            x[ORDER - most + k][lane] = row[k];
        }
    }
    // Of each two rows the longer one's.
    let orders: [usize; PAIRS] = std::array::from_fn(|p| rows[(2 * p + 1).min(rows.len() - 1)].2);
    let mut at = most;
    let none = [0; 8];
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
    let mut out: Block = [[0; 8]; ORDER + BLOCK];
    #[cfg(target_arch = "x86_64")]
    let mut sums = None;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
    let halves = [rows[rows.len().min(4) - 1].2, if rows.len() > 4 { most } else { 0 }];
    while at < samples {
        let n = BLOCK.min(samples - at);
        for i in (0..n).step_by(8) {
            if i + 8 <= n {
                let block = turn(std::array::from_fn(|l| rows.get(l).map_or(&none, |r| r.0[at + i..].first_chunk().unwrap())));
                x[ORDER + i..][..8].copy_from_slice(&block);
            } else {
                for (lane, row) in rows.iter().enumerate() {
                    (i..n).for_each(|i| x[ORDER + i][lane] = row.0[at + i]);
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        // SAFETY: only called where AVX2 is there, and AVX-512 when `level` says so.
        let good = (super::fast::level() > 1 || halves[0] + halves[1] <= 13) && unsafe {
            let sums = sums.get_or_insert_with(|| sums::begin(&x, &by, ORDER));
            let restore = if super::fast::level() > 1 { sums::avx512 } else { sums::avx2 };
            restore(&x, &mut out, &by, halves, sums, n)
        };
        #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
        // SAFETY: NEON is always there.
        let good = rows.len() > 6 && unsafe {
            out[..ORDER].copy_from_slice(&x[..ORDER]);
            unrolled::restore(&x, &mut out, &by, halves, n)
        };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
        let good = false;
        #[cfg(target_arch = "x86_64")]
        if !good {
            sums = None;
        }
        if !good {
            // SAFETY: only called where AVX2 is there, or NEON.
            unsafe { restore_block::<PAIRS>(&mut x, &by, &orders, n) };
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
        let done = if good { &out } else { &x };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
        let done = &x;
        for i in (0..n).step_by(8) {
            if i + 8 <= n {
                let block = turn(std::array::from_fn(|t| &done[ORDER + i + t]));
                for (row, from) in rows.iter_mut().zip(&block) {
                    row.0[at + i..][..8].copy_from_slice(from);
                }
            } else {
                for (lane, row) in rows.iter_mut().enumerate() {
                    (i..n).for_each(|i| row.0[at + i] = done[ORDER + i][lane]);
                }
            }
        }
        let last: [[i32; 8]; ORDER] = *done[n..].first_chunk().unwrap();
        x[..ORDER].copy_from_slice(&last);
        at += n;
    }
}

/// Calls `$one` for the order `$order`, or the next larger one of those given, as its second
/// constant.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
macro_rules! second {
    ($a:literal: $($b:literal)*; $order:expr, $one:ident $with:tt) => {
        match $order { $(..=$b => second!(@ $one $a $b $with),)* _ => unreachable!() }
    };
    (@ $one:ident $a:literal $b:literal ($($with:ident),*)) => { $one::<$a, $b>($($with),*) };
}


/// Calls `$one` for the orders of the first four rows and the others.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
macro_rules! orders {
    ($orders:expr, $one:ident $with:tt) => {
        match $orders[0] {
            ..=2 => second!(2: 0 2 4 6 8 10 12 15; $orders[1], $one $with),
            ..=4 => second!(4: 0 4 6 8 10 12 15; $orders[1], $one $with),
            ..=6 => second!(6: 0 6 8 10 12 15; $orders[1], $one $with),
            ..=8 => second!(8: 0 8 10 12 15; $orders[1], $one $with),
            ..=10 => second!(10: 0 10 12 15; $orders[1], $one $with),
            ..=12 => second!(12: 0 12 15; $orders[1], $one $with),
            _ => second!(15: 0 15; $orders[1], $one $with),
        }
    };
}

/// The same for ARM, where sums that move on would need more registers than there are: with loops
/// unrolled for the orders, and clipping only looked for.
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
mod unrolled {
    use super::{Block, ORDER};
    use crate::flac::neon::*;

    /// Restore `n` samples to `to`, which has those before: the first four rows with predictors of
    /// up to `A`, the others with up to `B`. False when something had to be clipped.
    unsafe fn one<const A: usize, const B: usize>(x: &Block, to: &mut Block, by: &[[i32; 8]; ORDER], n: usize) -> bool {
        let (from, to) = (x[ORDER..].as_ptr().cast::<i32>(), to[ORDER..].as_mut_ptr().cast::<i32>());
        let middle = vdupq_n_s32(1 << 23);
        let mut all = vdupq_n_s32(0);
        for i in 0..n {
            macro_rules! four {
                ($at:literal, $order:ident) => {
                    // The last one's come last, as they have only just been made.
                    let mut k = $order - 1;
                    let (v, f) = (vld1q_s32(to.add(8 * i + $at).sub(8 * (k + 1))), vld1q_s32(by[k].as_ptr().add($at)));
                    let (mut a, mut b) = (vmull_s32(vget_low_s32(v), vget_low_s32(f)), vmull_high_s32(v, f));
                    while k > 0 {
                        k -= 1;
                        let (v, f) = (vld1q_s32(to.add(8 * i + $at).sub(8 * (k + 1))), vld1q_s32(by[k].as_ptr().add($at)));
                        a = vmlal_s32(a, vget_low_s32(v), vget_low_s32(f));
                        b = vmlal_high_s32(b, v, f);
                    }
                    let sum = vrshrn_high_n_s64::<16>(vrshrn_n_s64::<16>(a), b);
                    all = vorrq_s32(all, vaddq_s32(sum, middle));
                    vst1q_s32(to.add(8 * i + $at), vsubq_s32(vld1q_s32(from.add(8 * i + $at)), sum));
                };
            }
            four!(0, A);
            if B > 0 {
                four!(4, B);
            }
        }
        vmaxvq_u32(vreinterpretq_u32_s32(all)) < 1 << 24
    }

    pub unsafe fn restore(x: &Block, to: &mut Block, by: &[[i32; 8]; ORDER], orders: [usize; 2], n: usize) -> bool {
        orders!(orders, one(x, to, by, n))
    }
}

/// The predictors of up to eight rows the other way round: each sample is multiplied by all factors
/// at once, for sums that move on by one place with every sample. So nothing before has to be
/// loaded again. What is predicted is hardly ever clipped, which would hold up the next sample: it
/// is only looked for, and such a block is made again by `restore_block`.
#[cfg(target_arch = "x86_64")]
mod sums {
    use super::{Block, BLOCK, ORDER};
    use std::arch::x86_64::*;

    /// For four rows each: what is still to be added for the samples to come, the next one's first.
    type Sums = [[__m256i; ORDER + 1]; 2];

    #[inline(always)]
    unsafe fn wide(v: &[i32; 8], q: usize) -> __m256i {
        _mm256_cvtepi32_epi64(_mm_loadu_si128(v.as_ptr().add(4 * q).cast()))
    }

    /// `x`: from the block's first sample back.
    #[target_feature(enable = "avx2")]
    pub unsafe fn begin(x: &Block, by: &[[i32; 8]; ORDER], end: usize) -> Sums {
        let mut sums = [[_mm256_set1_epi64x(1 << 15); ORDER + 1]; 2];
        for (q, sums) in sums.iter_mut().enumerate() {
            for (k, sum) in sums.iter_mut().enumerate() {
                for j in k..ORDER {
                    *sum = _mm256_add_epi64(*sum, _mm256_mul_epi32(wide(&x[end - 1 - (j - k)], q), wide(&by[j], q)));
                }
            }
        }
        sums
    }

    /// Restore `n` samples to `to`: the first four rows with predictors of up to `A`, the others
    /// with up to `B`. False when something had to be clipped.
    #[inline(always)]
    unsafe fn block<const A: usize, const B: usize>(x: &Block, to: &mut Block, by: &[[i32; 8]; ORDER], sums: &mut Sums, n: usize) -> bool {
        let mut factors = [[_mm256_setzero_si256(); ORDER]; 2];
        for (q, to) in factors.iter_mut().enumerate() {
            for (to, by) in to.iter_mut().zip(by) {
                *to = wide(by, q);
            }
        }
        let mut s = *sums;
        let middle = _mm256_set1_epi32(1 << 23);
        let mut all = _mm256_setzero_si256();
        for i in ORDER..ORDER + n.min(BLOCK) {
            macro_rules! four {
                ($q:literal, $order:ident) => {
                    let sum = _mm256_srli_epi64::<16>(s[$q][0]);
                    let v = _mm256_sub_epi32(wide(&x[i], $q), sum);
                    all = _mm256_or_si256(all, _mm256_add_epi32(sum, middle));
                    let mut k = 0;
                    while k < $order {
                        s[$q][k] = _mm256_add_epi64(s[$q][k + 1], _mm256_mul_epi32(v, factors[$q][k]));
                        k += 1;
                    }
                    let low = _mm256_castsi256_ps(v);
                    let low = _mm_shuffle_ps::<0x88>(_mm256_castps256_ps128(low), _mm256_extractf128_ps::<1>(low));
                    _mm_storeu_ps(to[i].as_mut_ptr().add(4 * $q).cast(), low);
                };
            }
            four!(0, A);
            if B > 0 {
                four!(1, B);
            }
        }
        *sums = s;
        // The upper halves don't count.
        _mm256_testz_si256(all, _mm256_set1_epi64x(0xff00_0000)) != 0
    }

    macro_rules! versions {
        ($name:ident, $have:literal) => {
            #[target_feature(enable = $have)]
            pub unsafe fn $name(x: &Block, to: &mut Block, by: &[[i32; 8]; ORDER], orders: [usize; 2], sums: &mut Sums, n: usize) -> bool {
                #[target_feature(enable = $have)]
                unsafe fn one<const A: usize, const B: usize>(x: &Block, to: &mut Block, by: &[[i32; 8]; ORDER], sums: &mut Sums, n: usize) -> bool {
                    block::<A, B>(x, to, by, sums, n)
                }
                orders!(orders, one(x, to, by, sums, n))
            }
        };
    }
    versions!(avx2, "avx2");
    versions!(avx512, "avx2,avx512f,avx512vl");
}

/// Restore `n` samples of a block, by predictors of up to `orders` for each two rows, at least 1.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn restore_block<const PAIRS: usize>(x: &mut Block, by: &[[i32; 8]; ORDER], orders: &[usize; PAIRS], n: usize) {
    use std::arch::x86_64::*;
    // In 64 bits each, whose upper halves don't matter for the multiplication.
    let wide = |v: &[i32; 8], q: usize| _mm256_cvtepu32_epi64(_mm_loadu_si128(v[4 * q..4 * q + 4].as_ptr().cast()));
    let vectors = PAIRS.div_ceil(2);
    let mut factors = [[_mm256_setzero_si256(); 2]; ORDER];
    for (to, by) in factors.iter_mut().zip(by) {
        *to = [wide(by, 0), wide(by, 1)];
    }
    let (half, least, most) = (_mm256_set1_epi64x(1 << 15), _mm256_set1_epi32(-(1 << 23)), _mm256_set1_epi32((1 << 23) - 1));
    let mut last = [wide(&x[ORDER - 1], 0), wide(&x[ORDER - 1], 1)];
    for i in ORDER..ORDER + n {
        let mut sums = [half; 2];
        for q in 0..vectors {
            for k in 1..orders[(2 * q + 1).min(PAIRS - 1)] {
                // SAFETY: orders are less than `ORDER`.
                let (x, by) = (x.get_unchecked(i - 1 - k), factors.get_unchecked(k));
                sums[q] = _mm256_add_epi64(sums[q], _mm256_mul_epi32(wide(x, q), by[q]));
            }
        }
        let now = x.get_unchecked_mut(i);
        for q in 0..vectors {
            let sum = _mm256_srli_epi64::<16>(_mm256_add_epi64(sums[q], _mm256_mul_epi32(last[q], factors[0][q])));
            let sum = _mm256_max_epi32(_mm256_min_epi32(sum, most), least);
            last[q] = _mm256_sub_epi32(wide(now, q), sum);
            let low = _mm256_permutevar8x32_epi32(last[q], _mm256_setr_epi32(0, 2, 4, 6, 0, 2, 4, 6));
            _mm_storeu_si128(now[4 * q..4 * q + 4].as_mut_ptr().cast(), _mm256_castsi256_si128(low));
        }
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
#[inline(always)]
unsafe fn restore_block<const PAIRS: usize>(x: &mut Block, by: &[[i32; 8]; ORDER], orders: &[usize; PAIRS], n: usize) {
    use crate::flac::neon::*;
    let pair = |v: &[i32; 8], p: usize| vld1_s32(v[2 * p..2 * p + 2].as_ptr());
    let (least, most) = (vdup_n_s32(-(1 << 23)), vdup_n_s32((1 << 23) - 1));
    let mut last: [int32x2_t; PAIRS] = std::array::from_fn(|p| pair(&x[ORDER - 1], p));
    let first: [int32x2_t; PAIRS] = std::array::from_fn(|p| pair(&by[0], p));
    for i in ORDER..ORDER + n {
        let mut sums = [vdupq_n_s64(0); PAIRS];
        for p in 0..PAIRS {
            for k in 1..orders[p] {
                // SAFETY: orders are less than `ORDER`.
                let (x, by) = (x.get_unchecked(i - 1 - k), by.get_unchecked(k));
                sums[p] = vmlal_s32(sums[p], pair(x, p), pair(by, p));
            }
        }
        let now = x.get_unchecked_mut(i);
        for p in 0..PAIRS {
            let sum = vrshrn_n_s64::<16>(vmlal_s32(sums[p], last[p], first[p]));
            last[p] = vsub_s32(pair(now, p), vmax_s32(vmin_s32(sum, most), least));
            vst1_s32(now[2 * p..2 * p + 2].as_mut_ptr(), last[p]);
        }
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
unsafe fn restore_block<const PAIRS: usize>(_: &mut Block, _: &[[i32; 8]; ORDER], _: &[usize; PAIRS], _: usize) {
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Predictors in vectors do as the plain loops, also where predictions are clipped.
    #[test]
    fn predictors_as_the_plain_ones() {
        let mut seed = 1u64;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as u32) % below
        };
        for round in 0..3000 {
            let samples = 1 + next(700) as usize;
            // From quiet to so loud that most is clipped.
            let bits = 1 + next(24);
            let (loud, strong) = (2 + next(1 << bits) as i32, 2 << next(17));
            let most = 1 + next(ORDER as u32 - 1);
            let mut rows: Vec<(Vec<i32>, [i32; ORDER], usize)> = (0..1 + next(8))
                .map(|_| {
                    let order = 1 + next(most) as usize;
                    let row = (0..samples).map(|_| next(2 * loud as u32) as i32 - loud).collect();
                    (row, sum_of(&(0..order).map(|_| next(2 * strong) as i32 - strong as i32).collect::<Vec<_>>()), order)
                })
                .collect();
            rows.sort_by_key(|r| r.2);
            let done = |plain: bool| {
                let mut rows = rows.clone();
                let mut all: Vec<_> = rows.iter_mut().map(|r| (&mut r.0[..], r.1, r.2)).collect();
                if plain { plain_restore::<false>(&mut all) } else { restore(&mut all) }
                rows
            };
            let want = done(true);
            for most in [1, u8::MAX] {
                super::super::fast::MOST.set(most);
                assert!(done(false) == want, "round {round}, {samples} samples, up to {most}");
            }
            super::super::fast::MOST.set(u8::MAX);
        }
    }
}
