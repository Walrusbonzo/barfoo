// Ported from the DTS decoder of the Rust crates karbon-audio and karbon-audio-lgpl 0.3.6, which
// follows FFmpeg's (libavcodec/dca*.c).
//
// Copyright 2016 foo86 and FFmpeg's other authors
// Copyright 2026 LaRevueGeeK
//
// Licensed under the GNU Lesser General Public License, version 2.1 or later: see COPYING.DTS at
// the root of this repository for the full text.

//! The extension substream, which follows the core or stands alone: what parts it has and where.

use super::bits::{sound, Bits};
use super::{damaged, unsupported, Result};
use std::ops::Range;

pub const SYNC: u32 = 0x6458_2025;

const CORE: u32 = 0x010;
const XBR: u32 = 0x020;
const XXCH: u32 = 0x040;
const X96: u32 = 0x080;
const LBR: u32 = 0x100;
const XLL: u32 = 0x200;

/// Where the parts lie, in bytes from the substream's start.
#[derive(Clone, Debug, Default)]
pub struct Parts {
    pub xxch: Option<Range<usize>>,
    pub x96: Option<Range<usize>>,
    pub xll: Option<Xll>,
}

#[derive(Clone, Debug, Default)]
pub struct Xll {
    pub at: Range<usize>,
    /// Where a frame begins, when it isn't the start, and how many substreams must come before
    /// it can be decoded.
    pub sync: Option<(usize, u32)>,
    pub stream: u32,
    /// Each channel is a speaker's, and no mix like Lt/Rt.
    pub speakers: bool,
}

/// What a substream may leave out when it is as in the one before.
#[derive(Default)]
pub struct Exss {
    /// This one has it all.
    full: bool,
    mixing: bool,
    mix_channels: Vec<usize>,
    speakers: bool,
    has_stereo: bool,
    has_six: bool,
    channels: usize,
}

/// The channels of a mask, some of whose bits mean two.
fn channels(mask: u32) -> usize {
    (mask.count_ones() + (mask & 0xae66).count_ones()) as usize
}

impl Exss {
    /// Read the header at the start of `data`.
    pub fn read(&mut self, data: &[u8]) -> Result<Parts> {
        let mut b = Bits::new(data, 40);
        let index = b.get(2);
        let wide = 4 * b.get(1);
        let head = b.get(8 + wide) as usize + 1;
        let size_bits = 16 + wide;
        let size = b.get(size_bits) as usize + 1;
        if size > data.len() || head > size || !sound(data, 40, 8 * head) {
            return damaged("extension substream's header");
        }
        self.full = b.flag();
        if self.full {
            b.skip(5);
            if b.flag() {
                b.skip(36);
            }
            let (presentations, assets) = (b.get(3), b.get(3));
            if presentations > 0 || assets > 0 {
                return unsupported("several presentations");
            }
            let active = b.get(index + 1).count_ones();
            b.skip(8 * active as usize);
            self.mixing = b.flag();
            self.mix_channels.clear();
            if self.mixing {
                b.skip(2);
                let bits = 4 * (b.get(2) + 1);
                let sets = b.get(2) + 1;
                self.mix_channels.extend((0..sets).map(|_| channels(b.get(bits))));
            }
        }
        let asset = b.get(size_bits) as usize + 1;
        if head + asset > size {
            return damaged("extension substream's size");
        }
        let (sizes, mut xll) = self.read_descriptor(&mut b, size_bits)?;
        if b.overran() {
            return damaged("extension substream's description");
        }
        let mut place = head;
        let mut parts = Parts::default();
        for (what, size) in sizes {
            let at = place..place + size;
            place = at.end;
            if place > head + asset {
                return damaged("extension substream's parts");
            }
            match what {
                XXCH => parts.xxch = Some(at),
                X96 => parts.x96 = Some(at),
                XLL => {
                    xll.at = at;
                    parts.xll = Some(std::mem::take(&mut xll));
                }
                _ => {}
            }
        }
        Ok(parts)
    }

    /// The sizes of the parts, in their order.
    fn read_descriptor(&mut self, b: &mut Bits, size_bits: u32) -> Result<(Vec<(u32, usize)>, Xll)> {
        let start = b.at();
        let end = start + 8 * (b.get(9) as usize + 1);
        b.skip(3);
        if self.full {
            if b.flag() {
                b.skip(4);
            }
            if b.flag() {
                b.skip(24);
            }
            if b.flag() {
                let text = b.get(10) as usize + 1;
                b.skip(8 * text);
            }
            b.skip(9);
            self.channels = b.get(8) as usize + 1;
            self.speakers = b.flag();
            self.has_stereo = self.speakers && self.channels > 2 && b.flag();
            self.has_six = self.speakers && self.channels > 6 && b.flag();
            if self.speakers {
                let mut bits = 0;
                if b.flag() {
                    bits = 4 * (b.get(2) + 1);
                    b.skip(bits as usize);
                }
                let sets = b.get(3) as usize;
                if sets > 0 && bits == 0 {
                    return damaged("speakers' other places");
                }
                let mut counts = [0; 8];
                for c in &mut counts[..sets] {
                    *c = channels(b.get(bits));
                }
                for c in &counts[..sets] {
                    let channels = b.get(5) + 1;
                    for _ in 0..*c {
                        let codes = b.get(channels).count_ones();
                        b.skip(5 * codes as usize);
                    }
                }
            } else {
                b.skip(3);
            }
        }
        let dynamics = b.flag();
        if dynamics {
            b.skip(8);
        }
        if b.flag() {
            b.skip(5);
        }
        if dynamics && self.has_stereo {
            b.skip(8);
        }
        if self.mixing && b.flag() {
            b.skip(7);
            if b.get(2) == 3 {
                b.skip(8);
            } else {
                b.skip(3);
            }
            let each = b.flag();
            for c in &self.mix_channels {
                b.skip(if each { 6 * c } else { 6 });
            }
            let inputs = self.channels + if self.has_six { 6 } else { 0 } + if self.has_stereo { 2 } else { 0 };
            for c in &self.mix_channels {
                for _ in 0..inputs {
                    let codes = b.get(*c as u32).count_ones();
                    b.skip(6 * codes as usize);
                }
            }
        }
        let mask = match b.get(2) {
            0 => b.get(12),
            1 => XLL,
            2 => LBR,
            _ => 0,
        };
        let mut sizes = Vec::new();
        let mut xll = Xll { speakers: self.speakers, ..Xll::default() };
        for what in [CORE, XBR, XXCH, X96, LBR, XLL].into_iter().filter(|w| mask & w != 0) {
            let bits = match what {
                X96 => 12,
                XLL => size_bits,
                _ => 14,
            };
            sizes.push((what, b.get(bits) as usize + 1));
            match what {
                CORE | LBR if b.flag() => b.skip(2),
                XLL if b.flag() => {
                    b.skip(4);
                    let bits = b.get(5) + 1;
                    let delay = b.get(bits);
                    xll.sync = Some((b.get(size_bits) as usize, delay));
                }
                _ => {}
            }
        }
        // Two parts that have no meaning yet.
        b.skip(16 * (mask >> 10).count_ones() as usize);
        if mask & XLL != 0 {
            if mask & XBR != 0 {
                // The core below the lossless part would have to have it too. No such disc is known.
                return unsupported("XBR");
            }
            xll.stream = b.get(3);
        }
        if b.at() > end {
            return damaged("extension substream's description");
        }
        Ok((sizes, xll))
    }
}
