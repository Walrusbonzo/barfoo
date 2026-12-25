// Ported from the DTS decoder of the Rust crates karbon-audio and karbon-audio-lgpl 0.3.6, which
// follows FFmpeg's (libavcodec/dca*.c).
//
// Copyright 2016 foo86 and FFmpeg's other authors
// Copyright 2026 LaRevueGeeK
//
// Licensed under the GNU Lesser General Public License, version 2.1 or later: see COPYING.DTS at
// the root of this repository for the full text.

//! DTS-HD Master Audio, the lossless format of Blu-ray's DTS.
//!
//! A packet has a frame of the core, which is lossy, and an extension substream with what is
//! missing to make it lossless; that can also stand alone. The core must be decoded in whole
//! numbers exactly as the encoder did, and the difference added.
//!
//! Streams without the lossless part are left to FFmpeg.

mod bits;
mod codes;
mod core;
mod exss;
mod fast;
mod synth;
mod tables;
#[cfg(test)]
pub mod tests;
mod vq;
#[cfg(target_arch = "x86_64")]
mod x86;
mod x96;
mod xll;

use self::core::{Core, Header};
use bits::word;
use xll::{CoreSamples, Got, Xll};

/// Speakers by their place in DTS's masks.
mod speaker {
    pub const C: usize = 0;
    pub const L: usize = 1;
    pub const R: usize = 2;
    pub const LS: usize = 3;
    pub const RS: usize = 4;
    pub const LFE: usize = 5;
    pub const CS: usize = 6;
    pub const LSS: usize = 9;
    pub const RSS: usize = 10;
    pub const COUNT: usize = 28;

    pub const STEREO: u32 = 1 << L | 1 << R;
    /// 5.0 with a second pair in front, wide apart.
    const WIDE: u32 = 0x1f | 1 << 17 | 1 << 18;

    /// FFmpeg's ids of the speakers, whose order is the output's.
    const IDS: [u8; COUNT] = [2, 0, 1, 9, 10, 3, 8, 4, 5, 9, 10, 6, 7, 12, 13, 14, 3, 6, 7, 11, 12, 14, 16, 15, 17, 8, 4, 5];

    /// The channels of a mask: their ids and speakers. Of two with the same id the first counts.
    pub fn channels(mask: u32) -> Vec<(u8, usize)> {
        let wide = mask & !(1 << LFE) == WIDE;
        let mut all: Vec<(u8, usize)> = Vec::new();
        for s in (0..COUNT).filter(|s| mask >> s & 1 == 1) {
            let id = match s {
                LS if wide => 4,
                RS if wide => 5,
                _ => IDS[s],
            };
            if all.iter().all(|a| a.0 != id) {
                all.push((id, s));
            }
        }
        all.sort();
        all
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Damaged(&'static str),
    /// Nothing lossless has come yet, so the format isn't known.
    Waiting,
    /// The stream is sound but of a kind barfoo doesn't decode.
    Unsupported(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Damaged(what) => write!(f, "damaged DTS data: {what}"),
            Error::Waiting => f.write_str("no lossless DTS yet"),
            Error::Unsupported(what) => write!(f, "DTS with {what} isn't supported"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

fn damaged<T>(what: &'static str) -> Result<T> {
    Err(Error::Damaged(what))
}

fn unsupported<T>(what: &'static str) -> Result<T> {
    Err(Error::Unsupported(what))
}

#[inline(always)]
fn clip23(v: i64) -> i32 {
    v.clamp(-(1 << 23), (1 << 23) - 1) as i32
}

/// `v` over 2^`bits`, rounded.
#[inline(always)]
fn norm(v: i64, bits: u32) -> i32 {
    ((v + (1 << (bits - 1))) >> bits) as i32
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    /// 16 or 24.
    pub bits: u16,
    /// FFmpeg's ids of the channels, in the output's order, and DTS's speakers.
    channels: Vec<(u8, usize)>,
}

impl Format {
    pub fn channels(&self) -> usize {
        self.channels.len()
    }

    pub fn chmap(&self) -> Vec<i32> {
        self.channels.iter().map(|c| c.0 as i32).collect()
    }
}

/// What came of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// Samples per channel.
    pub samples: usize,
    /// All of it is as it was encoded, or at least nothing went wrong: the first packet after a
    /// start or a seek is lossy when some of several sets of channels are differences to the core's.
    pub sound: bool,
}

pub struct Decoder {
    core: Core,
    exss: exss::Exss,
    xll: Xll,
    /// The first lossless packet's, which everything is delivered in.
    format: Option<Format>,
    /// The packet before had something lossless, and a core made for it.
    had_xll: bool,
    had_core: bool,
    /// Samples per channel of the packet before.
    unit: usize,
}

impl Decoder {
    pub fn new() -> Self {
        Decoder { core: Core::new(), exss: Default::default(), xll: Default::default(), format: None, had_xll: false, had_core: false, unit: 0 }
    }

    pub fn format(&self) -> Option<&Format> {
        self.format.as_ref()
    }

    /// Samples per channel of the last packet that could be decoded.
    pub fn unit(&self) -> usize {
        self.unit
    }

    /// Forget the past, but not the format: the next packet comes from elsewhere.
    pub fn reset(&mut self) {
        self.core.reset();
        self.xll.reset();
        (self.had_xll, self.had_core) = (false, false);
    }

    /// Decode a packet and add its samples to `out`: interleaved, left-justified.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<i32>) -> Result<Decoded> {
        let (had_xll, had_core) = (std::mem::take(&mut self.had_xll), std::mem::take(&mut self.had_core));
        let header = if word(packet, 0) == core::SYNC { Some(Header::read(packet).inspect_err(|_| self.xll.reset())?) } else { None };
        let outside = match &header {
            Some(h) => packet.get(h.size.next_multiple_of(4)..).unwrap_or_default(),
            None => packet,
        };
        let parts = match word(outside, 0) {
            exss::SYNC => self.exss.read(outside),
            _ => damaged("no extension substream"),
        };
        let parts = match parts {
            Err(Error::Damaged(_)) if header.is_some() => Default::default(),
            parts => parts.inspect_err(|_| self.xll.reset())?,
        };
        let part = |at: &Option<std::ops::Range<usize>>| at.clone().and_then(|at| outside.get(at));
        if let Some(h) = &header {
            self.core.read(packet, h, part(&parts.xxch)).inspect_err(|_| self.xll.reset())?;
        }
        let got = match &parts.xll {
            Some(x) => self.xll.read(outside.get(x.at.clone()).unwrap_or_default(), x),
            // What was kept of a frame isn't followed by its rest.
            None => {
                self.xll.reset();
                Ok(Got::Nothing)
            }
        };
        let got = match got {
            Err(e @ Error::Unsupported(_)) => return Err(e),
            Err(e) if header.is_none() => return Err(e),
            Err(_) => Got::Nothing,
            Ok(Got::Nothing) if header.is_none() => return damaged("no lossless frame"),
            Ok(got) => got,
        };
        let Some(h) = &header else {
            self.xll.finish(None, false)?;
            self.had_xll = true;
            return self.deliver(out, got == Got::Frame);
        };
        // A lost sync leaves the channels as they were, with the core's sound.
        let lost = got == Got::Nothing;
        if !lost || (had_xll && parts.xll.is_some() && self.xll.known()) {
            let double = self.xll.band_rate() == 96_000 && h.rate == 48_000;
            self.core.synthesise(h, double, false)?;
            self.had_core = true;
            let samples = CoreSamples {
                planes: &self.core.planes,
                plane_of: &self.core.plane_of,
                rate: h.rate << double as u32,
                samples: h.samples() << double as u32,
            };
            // The core's filters start from nothing the first time, and other sets' channels
            // would let that be heard.
            let start = !had_core && self.xll.has_differences() && self.xll.has_sets();
            if self.xll.finish(Some(&samples), lost || start).is_ok() {
                self.had_xll = true;
                return self.deliver(out, got == Got::Frame);
            }
            return self.deliver_core(h, double, out);
        }
        let Some(f) = &self.format else { return Err(Error::Waiting) };
        let double = f.rate >= 2 * h.rate;
        self.core.read_x96(packet, h, part(&parts.x96));
        self.core.synthesise(h, double, self.core.has_x96())?;
        self.had_core = true;
        self.deliver_core(h, double, out)
    }

    /// Add what the lossless part made to `out`.
    fn deliver(&mut self, out: &mut Vec<i32>, sound: bool) -> Result<Decoded> {
        let now = Format { rate: self.xll.rate, bits: self.xll.bits(), channels: speaker::channels(self.xll.mask) };
        let format = self.format.get_or_insert_with(|| now.clone());
        if format.rate != now.rate || format.bits < now.bits || now.channels.iter().any(|c| !format.channels.contains(c)) {
            return unsupported("a change of its format");
        }
        let (start, channels) = (out.len(), format.channels());
        self.unit = self.xll.samples;
        out.resize(start + self.unit * channels, 0);
        let silence = vec![0; if now.channels == format.channels { 0 } else { self.unit }];
        let from: Vec<(&[i32], u32)> = format.channels.iter().map(|(_, speaker)| self.xll.samples_of(*speaker).unwrap_or((&silence, 0))).collect();
        fast::interleave(&from, self.xll.bits() as u32, &mut out[start..]);
        Ok(Decoded { samples: self.unit, sound })
    }

    /// Add the core's sound alone to `out`, for want of the lossless part. `double`: it was made at
    /// twice its rate.
    fn deliver_core(&mut self, h: &Header, double: bool, out: &mut Vec<i32>) -> Result<Decoded> {
        let Some(format) = &self.format else { return Err(Error::Waiting) };
        self.core.unmix(h);
        let rate = h.rate << double as u32;
        if format.rate % rate != 0 {
            return unsupported("a change of its format");
        }
        let times = (format.rate / rate) as usize;
        let samples = CoreSamples { planes: &self.core.planes, plane_of: &self.core.plane_of, rate, samples: h.samples() << double as u32 };
        let (start, channels) = (out.len(), format.channels());
        self.unit = samples.samples * times;
        out.resize(start + self.unit * channels, 0);
        for (i, (_, speaker)) in format.channels.iter().enumerate() {
            let Some(from) = samples.of(*speaker) else { continue };
            // Each sample comes several times where the core's rate is lower still.
            let from = from.iter().flat_map(|v| std::iter::repeat_n(v, times));
            for (to, v) in out[start + i..].iter_mut().step_by(channels).zip(from) {
                *to = clip23(*v as i64) >> (24 - format.bits) << (32 - format.bits);
            }
        }
        Ok(Decoded { samples: self.unit, sound: false })
    }
}
