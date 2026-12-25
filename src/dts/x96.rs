// Ported from the DTS decoder of the Rust crates karbon-audio and karbon-audio-lgpl 0.3.6, which
// follows FFmpeg's (libavcodec/dca*.c).
//
// Copyright 2016 foo86 and FFmpeg's other authors
// Copyright 2026 LaRevueGeeK
//
// Licensed under the GNU Lesser General Public License, version 2.1 or later: see COPYING.DTS at
// the root of this repository for the full text.

//! X96, the core's extension to 96 kHz: 64 bands, of which the lower half adds to the core's.
//! They are coded as the core's are, but for bands of noise.

use super::bits::{sound, word, Bits, Codes, CODES};
use super::core::{joint_scale, predict, quantised, scale, scale_index, step, take_joint, vector, Header, CHANNELS, CHOICE_BITS, PART, PAST, ROW};
use super::fast::compiled;
use super::tables::{LOSSLESS_STEP, LOSSY_STEP};
use super::vq::HIGH_BANDS;
use super::{damaged, norm, Result};

const SYNC: u32 = 0x1d95_f262;
const BANDS: usize = 64;

#[derive(Clone, Copy)]
struct Channel {
    bands: usize,
    joint: usize,
    scale: usize,
    allocation: usize,
    choice: [u8; 10],
    predictor: [Option<u16>; BANDS],
    /// 0: noise, 1: vectors, else the core's plus one.
    allocations: [u8; BANDS],
    scales: [i32; BANDS],
    joint_scales: [i32; BANDS],
}

const SILENT: Channel = Channel {
    bands: 0,
    joint: 0,
    scale: 0,
    allocation: 0,
    choice: [0; 10],
    predictor: [None; BANDS],
    allocations: [0; BANDS],
    scales: [0; BANDS],
    joint_scales: [0; BANDS],
};

pub struct X96 {
    /// The channels that have this extension in the frame.
    pub channels: usize,
    set: [Channel; CHANNELS],
    /// By channel and band, as the core's.
    bands: Vec<i32>,
    revision: u32,
    /// Finer allocations.
    fine: bool,
    first_band: usize,
    noise: u32,
}

fn row(channel: usize, band: usize) -> usize {
    (channel * BANDS + band) * ROW + PAST
}

impl X96 {
    pub fn new() -> Self {
        X96 { channels: 0, set: [SILENT; CHANNELS], bands: Vec::new(), revision: 0, fine: false, first_band: 0, noise: 1 }
    }

    pub fn reset(&mut self) {
        self.bands.fill(0);
        self.channels = 0;
    }

    /// A channel's rows, one for each band.
    pub fn rows(&self, channel: usize) -> Option<&[i32]> {
        (channel < self.channels).then(|| &self.bands[row(channel, 0) - PAST..row(channel + 1, 0) - PAST])
    }

    fn prepare(&mut self, revision: u32, goes_on: bool) -> Result<()> {
        if !(1..=8).contains(&revision) {
            return damaged("X96 revision");
        }
        self.revision = revision;
        self.channels = 0;
        self.bands.resize(CHANNELS * BANDS * ROW, 0);
        if !goes_on {
            self.bands.chunks_exact_mut(ROW).for_each(|r| r[..PAST].fill(0));
        }
        Ok(())
    }

    /// Look for the extension in a core frame, from its end on: its size must reach just there.
    pub fn read_inside(&mut self, frame: &[u8], first_word: usize, h: &Header, parts: &[usize], channels: usize) -> Result<()> {
        for at in (first_word..frame.len() / 4).rev().map(|w| 4 * w) {
            let size = (word(frame, at + 4) >> 20) as usize + 1;
            if word(frame, at) == SYNC && size >= 96 && size == frame.len() - at {
                let mut b = Bits::new(frame, 8 * at + 44);
                self.prepare(b.get(4), h.goes_on)?;
                self.read_channels(&mut b, h, parts, 0, channels, false)?;
                self.channels = channels;
                return Ok(());
            }
        }
        Ok(())
    }

    /// Read the extension in bytes of its own.
    pub fn read_outside(&mut self, data: &[u8], h: &Header, parts: &[usize], channels: usize) -> Result<()> {
        let mut b = Bits::new(data, 0);
        if b.get(32) != SYNC {
            return damaged("X96 sync");
        }
        let head = 8 * (b.get(6) as usize + 1);
        let revision = b.get(4);
        let set_check = b.flag();
        let sets = b.get(2) as usize + 1;
        let (mut sizes, mut counts) = ([0; 4], [0; 4]);
        for s in &mut sizes[..sets] {
            *s = 8 * (b.get(12) as usize + 1);
        }
        for c in &mut counts[..sets] {
            *c = b.get(3) as usize + 1;
        }
        if b.at() > head || !sound(data, 32, head) {
            return damaged("X96 header");
        }
        self.prepare(revision, h.goes_on)?;
        let (mut at, mut first) = (head, 0);
        for (size, count) in sizes.into_iter().zip(counts).take(sets) {
            let end = first + count;
            if end <= channels {
                let mut b = Bits::new(data, at);
                let set_head = 8 * (b.clone().get(7) as usize + 1);
                if set_check && !sound(data, at, at + set_head) {
                    return damaged("X96 channels' check");
                }
                self.read_channels(&mut b, h, parts, first, end, true)?;
                self.channels = end;
                if b.at() > at + size {
                    return damaged("X96 channels");
                }
            }
            first = end;
            at += size;
        }
        Ok(())
    }

    fn read_channels(&mut self, b: &mut Bits, h: &Header, parts: &[usize], first: usize, end: usize, outside: bool) -> Result<()> {
        let codes = &*CODES;
        self.read_coding(b, h, first, end, outside)?;
        let mut at = 0;
        for &parts in parts {
            self.read_side(b, h, codes, first, end)?;
            read_samples(self, b, h, codes, first, end, parts, at)?;
            at += parts * PART;
        }
        if b.overran() {
            return damaged("X96 too short");
        }
        for ch in first..end {
            let c = &self.set[ch];
            let used = if c.joint > 0 { c.bands.max(self.set[c.joint - 1].bands) } else { c.bands };
            for band in 0..BANDS {
                let r = row(ch, band);
                if (self.first_band..used).contains(&band) {
                    self.bands.copy_within(r + h.blocks - PAST..r + h.blocks, r - PAST);
                } else {
                    self.bands[r - PAST..r + h.blocks].fill(0);
                }
            }
        }
        Ok(())
    }

    fn read_coding(&mut self, b: &mut Bits, h: &Header, first: usize, end: usize, outside: bool) -> Result<()> {
        let start = b.at();
        let head = outside.then(|| start + 8 * (b.get(7) as usize + 1));
        self.fine = b.flag();
        self.first_band = if self.revision < 8 { b.get(5) as usize } else { 32 };
        if self.first_band > 27 && self.revision < 8 {
            return damaged("X96 bands");
        }
        let set = &mut self.set[first..end];
        for c in &mut *set {
            c.bands = b.get(6) as usize + 1;
        }
        for c in &mut *set {
            c.joint = b.get(3) as usize;
            if c.joint > 0 && first > 0 {
                c.joint += first - 1;
            }
        }
        for c in &mut *set {
            c.scale = b.get(3) as usize;
        }
        if set.iter().any(|c| c.bands < 32 || c.joint > end || c.scale > 5) {
            return damaged("X96 coding header");
        }
        for c in &mut *set {
            c.allocation = b.get(3) as usize;
        }
        for (i, &bits) in CHOICE_BITS[..if self.fine { 10 } else { 6 }].iter().enumerate() {
            for c in &mut *set {
                c.choice[i] = b.get(bits) as u8;
            }
        }
        match head {
            Some(end) if b.at() > end => return damaged("X96 coding header"),
            Some(end) => b.skip(end - b.at()),
            None if h.crc => b.skip(16),
            None => {}
        }
        Ok(())
    }

    fn read_side(&mut self, b: &mut Bits, h: &Header, codes: &Codes, first: usize, end: usize) -> Result<()> {
        let from = self.first_band;
        for c in &mut self.set[first..end] {
            for p in &mut c.predictor[from..c.bands] {
                *p = b.flag().then_some(0);
            }
        }
        for c in &mut self.set[first..end] {
            for p in c.predictor[from..c.bands].iter_mut().flatten() {
                *p = b.get(12) as u16;
            }
        }
        // Allocations are differences, in the codes for samples of 17 levels or 33.
        let (kind, bits, most) = if self.fine { (7, 4, 15) } else { (5, 3, 7) };
        for c in &mut self.set[first..end] {
            let mut v = 0;
            for a in &mut c.allocations[from..c.bands] {
                v = match codes.samples[kind].get(c.allocation) {
                    Some(code) => v + b.code(code),
                    None => b.get(bits) as i32,
                };
                if !(0..=most).contains(&v) {
                    return damaged("X96 allocation");
                }
                *a = v as u8;
            }
        }
        for c in &mut self.set[first..end] {
            let mut index = 0;
            for s in &mut c.scales[from..c.bands] {
                index = scale_index(b, &codes.scale, c.scale, index);
                *s = scale(c.scale, index)?;
            }
        }
        let mut kinds = [0; CHANNELS];
        for ch in (first..end).filter(|c| self.set[*c].joint > 0) {
            kinds[ch] = b.get(3) as usize;
            if kinds[ch] == 7 {
                return damaged("X96 joint scale factors");
            }
        }
        for ch in first..end {
            let c = &self.set[ch];
            if c.joint > 0 {
                for band in c.bands..self.set[c.joint - 1].bands {
                    self.set[ch].joint_scales[band] = joint_scale(b, &codes.scale, kinds[ch])?;
                }
            }
        }
        if h.crc {
            b.skip(16);
        }
        Ok(())
    }
}

compiled! {
    /// Read the samples of a subframe of `parts` parts, which begins `at` that place of the frame.
    read_samples = plain_read_samples(x96: &mut X96, b: &mut Bits, h: &Header, codes: &Codes, first: usize, end: usize, parts: usize, at: usize) -> Result<()>
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn plain_read_samples<const FMA: bool>(x96: &mut X96, b: &mut Bits, h: &Header, codes: &Codes, first: usize, end: usize, parts: usize, at: usize) -> Result<()> {
    let (from, samples) = (x96.first_band, parts * PART);
    for ch in first..end {
        let c = &x96.set[ch];
        for band in from..c.bands {
            let scale = c.scales[band] as i64;
            let to = &mut x96.bands[row(ch, band) + at..][..samples];
            match c.allocations[band] {
                0 if scale <= 1 => to.fill(0),
                0 => {
                    for v in to {
                        x96.noise = x96.noise.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                        let noise = (x96.noise & 0x7fff_ffff) as i64 - 0x4000_0000;
                        *v = norm(noise * scale, 31);
                    }
                }
                1 => {
                    for to in to.chunks_mut(16) {
                        vector(&HIGH_BANDS[b.get(10) as usize], c.scales[band], to);
                    }
                }
                _ => {}
            }
        }
    }
    for part in 0..parts {
        for ch in first..end {
            let c = &x96.set[ch];
            for band in from..c.bands {
                let allocation = c.allocations[band] as usize;
                if allocation > 1 {
                    let to = x96.bands[row(ch, band) + at + part * PART..].first_chunk_mut().unwrap();
                    quantised(b, codes, &c.choice, allocation - 1, to)?;
                }
            }
        }
        if (part + 1 == parts || h.part_syncs) && b.get(16) != 0xffff {
            return damaged("X96 subframe's sync");
        }
    }
    let steps = if h.fine { &LOSSLESS_STEP } else { &LOSSY_STEP };
    for ch in first..end {
        let c = &x96.set[ch];
        for band in from..c.bands {
            let allocation = c.allocations[band] as usize;
            if allocation > 1 {
                step(steps[allocation - 1], c.scales[band]).row::<FMA>(&mut x96.bands[row(ch, band) + at..][..samples]);
            }
        }
    }
    for ch in first..end {
        for band in from..x96.set[ch].bands {
            if let Some(p) = x96.set[ch].predictor[band] {
                predict(&mut x96.bands[row(ch, band) + at - PAST..][..PAST + samples], p);
            }
        }
    }
    for ch in first..end {
        let c = &x96.set[ch];
        if c.joint > 0 {
            for band in c.bands..x96.set[c.joint - 1].bands {
                take_joint::<FMA>(&mut x96.bands, row(c.joint - 1, band) + at, row(ch, band) + at, samples, c.joint_scales[band]);
            }
        }
    }
    Ok(())
}
