//! The decoder against FFmpeg's: on streams made up at random, which use every feature of the
//! format, and on what FFmpeg's encoder makes. FFmpeg is only used here, as a check.

use super::*;
use ffmpeg_next as ff;

pub struct Rng(pub u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }
    /// From `a` up to and including `b`.
    pub fn from(&mut self, a: i64, b: i64) -> i64 {
        a + (self.next() % (b - a + 1) as u64) as i64
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.next() % n == 0
    }
}

#[derive(Default)]
struct Writer {
    data: Vec<u8>,
    len: usize,
}

impl Writer {
    fn put(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            if self.len % 8 == 0 {
                self.data.push(0);
            }
            *self.data.last_mut().unwrap() |= ((v >> i & 1) as u8) << (7 - self.len % 8);
            self.len += 1;
        }
    }
    fn align16(&mut self) {
        while self.len % 16 != 0 {
            self.put(1, 0);
        }
    }
}

/// What a substream's writer has to remember.
struct State {
    min: usize,
    max: usize,
    guards: u8,
    block: usize,
    /// How many bits each matrix takes from the stream.
    matrices: Vec<u32>,
    quantiser: [u32; ROW],
    kinds: [(usize, u32); ROW],
    protected: bool,
    loud: bool,
    /// The restart header's mark for the second kind of noise.
    second: bool,
    /// The access unit's time, for the restart header.
    time: u16,
    /// Atmos's substream: each matrix's fraction, channels and bits of its changes.
    wide: bool,
    long: bool,
    config: Vec<(u32, u32, u32)>,
}

/// How to make a stream up.
#[derive(Clone, Copy)]
pub struct Plan {
    pub rate_code: u8,
    pub assignment: u8,
    pub units: usize,
    /// Samples too many in the last unit.
    pub spare: usize,
    /// Residuals of up to 24 bits and more, which an output shift to the right makes up for.
    /// Without filters.
    pub loud: bool,
    pub kind: Kind,
}

/// What a stream is made of. TrueHD's channel assignments, for up to six and for up to eight,
/// begin with a front pair, but for a centre alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kind {
    pub truehd: bool,
    pub six: u16,
    pub eight: u16,
    /// The fifth pair of eight is at the sides, above.
    pub side: bool,
    /// How many substreams, 1 to 4.
    pub substreams: usize,
    /// The set of eight takes the first and third substream, and that of six the second alone.
    pub apart: bool,
    /// The third substream has every channel, and is the set of eight by itself.
    pub alone: bool,
    /// Every substream has the first kind of noise.
    pub first: bool,
    /// The fourth substream has so many channels with Atmos's objects.
    pub objects: usize,
}

pub const MLP: Kind = Kind { truehd: false, six: 0, eight: 0, side: false, substreams: 0, apart: false, alone: false, first: false, objects: 0 };

/// How many channels an assignment has.
fn count(assignment: u16) -> usize {
    SPEAKERS.iter().enumerate().filter(|(i, _)| assignment >> i & 1 != 0).map(|(_, s)| s.len()).sum()
}

impl Kind {
    fn random(rng: &mut Rng) -> Kind {
        let substreams = rng.from(1, 4) as usize;
        let side = rng.one_in(4);
        loop {
            let six = rng.next() as u16 & 0x1f | 1;
            let eight = rng.next() as u16 & rng.next() as u16 & if side { 0x1f } else { 0x1fff } | 1;
            if !(3..=6).contains(&count(six)) || !(count(six)..=8).contains(&count(eight)) {
                continue;
            }
            // A single substream has one or two channels.
            let six = if substreams == 1 { rng.from(1, 2) as u16 } else { six };
            // Up to two substreams the set of eight is that of six.
            let eight = if substreams < 3 { six } else { eight };
            return Kind { truehd: true, six, eight, side, substreams, apart: false, alone: false, first: false, objects: 0 };
        }
    }

    /// Forms that FFmpeg doesn't decode, for a third of the streams each.
    fn odd(mut self, rng: &mut Rng) -> Kind {
        self.first = rng.one_in(3);
        self.alone = self.substreams > 2 && rng.one_in(3);
        self
    }

    /// With objects in the fourth substream.
    pub fn atmos(rng: &mut Rng) -> Kind {
        loop {
            let kind = Kind::random(rng);
            if kind.substreams == 4 {
                let alone = rng.one_in(2);
                let objects = rng.from((count(kind.eight) as i64 + 1).max(7), 16) as usize;
                return Kind { alone, objects, ..kind };
            }
        }
    }

    /// Which of the others the fourth substream builds on, as the major sync has it: all, or the third.
    fn below(&self) -> u8 {
        if self.alone { 1 } else { 3 }
    }

    /// Each substream's channels.
    fn ranges(&self) -> Vec<(usize, usize)> {
        let (six, eight) = (count(self.six), count(self.eight));
        let mut ranges = match (self.apart, self.substreams) {
            _ if self.alone => vec![(0, 1), (0, six - 1), (0, eight - 1)],
            (true, _) => vec![(0, 1), (0, six - 1), (2, eight - 1)],
            (_, 1) => vec![(0, six - 1)],
            _ => vec![(0, 1), (2, six - 1), (six, eight - 1)],
        };
        ranges.push(if self.objects > 0 { (count(self.eight), self.objects - 1) } else { (0, 15) });
        ranges.truncate(self.substreams);
        ranges
    }

    fn write_sync(&self, rng: &mut Rng, rate_code: u8) -> Vec<u8> {
        let mut d = vec![0u8; SYNC_BYTES - 2];
        d[..4].copy_from_slice(&SYNC_TRUEHD);
        let info = (rate_code as u32) << 28 | (self.six as u32) << 15 | self.eight as u32 | if self.six == 2 { 0xf0_6000 } else { 0 };
        d[4..8].copy_from_slice(&info.to_be_bytes());
        d[8..10].copy_from_slice(&[0xb7, 0x52]);
        d[10] = if self.side { 8 } else { 0 };
        d[14] = 0x80;
        d[15] = 0xff;
        d[16] = (self.substreams as u8) << 4;
        d[17] = match (self.apart, self.substreams) {
            _ if self.alone => 0x48,
            (true, _) => 0x58,
            (_, 1) => 0x14,
            (_, 2) => 0x3c,
            _ => 0x7c,
        };
        if self.substreams == 4 {
            d[17] |= 0x80;
            d[25] |= 1;
            if self.objects > 0 {
                d[10] |= 0x10;
                d[16] |= self.below();
                let mut w = Writer::default();
                // Two words more than this one; levels, and the number of channels.
                w.put(4, 2);
                w.put(11, 0);
                w.put(5, self.objects as u32 - 1);
                // A bed of 5.1 and objects.
                w.put(5, 5);
                w.put(4, 1);
                w.put(10, 0xf);
                w.put(5, 0);
                while w.len < 48 {
                    w.put(1, 0);
                }
                // The first byte of these stands where the sync's checksum would be otherwise.
                d.extend(w.data);
            } else {
                let words = rng.from(0, 15) as u8;
                d.push(words << 4);
                d.extend((0..2 * words + 1).map(|_| rng.next() as u8));
            }
        }
        let crc = crc16(&d).to_be_bytes();
        d.extend(crc);
        d
    }
}

/// A stream made up at random, as access units. Its restart headers' checks aren't right.
pub fn random_stream(rng: &mut Rng, plan: Plan) -> Vec<Vec<u8>> {
    let channels = if plan.kind.truehd { 0 } else { crate::dvda::channel_order(plan.assignment).len() };
    let samples = 40usize << (plan.rate_code & 7);
    let two = !plan.kind.truehd && channels > 2 && !rng.one_in(3);
    let checked = !rng.one_in(3);
    let ranges = if plan.kind.truehd {
        plan.kind.ranges()
    } else if two { vec![(0, 1), (2, channels - 1)] } else { vec![(0, channels - 1)] };
    let mut states: Vec<State> = ranges
        .iter()
        .enumerate()
        .map(|(n, r)| State { wide: n == 3, long: plan.rate_code & 7 > 0, config: vec![], second: plan.kind.truehd && n > 0 && !plan.kind.first, time: 0, min: r.0, max: r.1, guards: 255, block: 8, matrices: vec![], quantiser: [0; ROW], kinds: [(0, 24); ROW], protected: false, loud: plan.loud && (n == 3 || plan.kind.objects == 0) })
        .collect();
    let mut until_sync = 0;
    let mut units = Vec::new();
    for n in 0..plan.units {
        let sync = until_sync == 0;
        if sync {
            until_sync = rng.from(1, 20);
        }
        until_sync -= 1;
        let mut segments = Vec::new();
        for (i, s) in states.iter_mut().enumerate() {
            if i == 3 && plan.kind.objects == 0 {
                // Objects, which only the decoders that know of them look at.
                segments.push((0..2 * rng.from(1, 100)).map(|_| rng.next() as u8).collect());
                continue;
            }
            let mut w = Writer::default();
            s.time = if plan.kind.truehd { (n * samples) as u16 } else { 0 };
            // Filters can change once per unit. Matrices, shifts and quantisers do so in its first
            // block only: FFmpeg applies a unit's last ones to all of it, barfoo goes by blocks.
            let mut filters = [true; ROW];
            let mut done = 0;
            let mut blocks = 0;
            while done < samples {
                let restart = sync && done == 0;
                let left = samples - done;
                let mut size = if blocks == 4 { left } else { rng.from(8, left as i64) as usize };
                if left - size < 8 {
                    size = left;
                }
                let header = restart || size != s.block || rng.one_in(2);
                w.put(1, header as u32);
                if header {
                    w.put(1, restart as u32);
                    if restart {
                        write_restart(&mut w, rng, s);
                    }
                    write_header(&mut w, rng, s, restart, done == 0, size, &mut filters);
                    // The guards may have been against it.
                    size = s.block;
                }
                write_samples(&mut w, rng, s);
                done += size;
                blocks += 1;
                w.put(1, (done == samples) as u32);
            }
            w.align16();
            if n + 1 == plan.units {
                w.put(18, 0x348d3);
                match plan.spare {
                    0 => w.put(14, 0x1234),
                    some => w.put(14, 0x2000 | some as u32),
                }
            }
            if checked {
                let (parity, crc) = sums(&w.data);
                w.data.extend([parity ^ 0xa9, crc]);
            }
            segments.push(w.data);
        }
        let format = sync.then(|| match plan.kind.truehd {
            true => plan.kind.write_sync(rng, plan.rate_code),
            false => write_sync(plan, channels, segments.len()),
        });
        let mut directory = Vec::new();
        let mut end = 0;
        for s in &segments {
            end += s.len() / 2;
            let more = plan.kind.truehd && rng.one_in(4);
            directory.extend(((more as u16) << 15 | (!sync as u16) << 14 | (checked as u16) << 13 | end as u16).to_be_bytes());
            if more {
                directory.extend((rng.next() as u16).to_be_bytes());
            }
        }
        if plan.kind.objects > 0 {
            if rng.one_in(3) {
                let extra = evolution(rng, plan.kind.objects);
                end += extra.len() / 2;
                segments.push(extra);
            }
        } else if plan.kind.truehd && rng.one_in(3) {
            // Something after the substreams, which has a length of its own.
            let len = rng.from(1, 20) as u16;
            let parity = [len, len >> 4, len >> 8].iter().fold(15, |p, n| p ^ n & 15);
            let mut extra = (parity << 12 | len).to_be_bytes().to_vec();
            extra.extend((0..2 * len).map(|_| rng.next() as u8));
            end += extra.len() / 2;
            segments.push(extra);
        }
        let len = 4 + format.as_ref().map_or(0, |f| f.len()) + directory.len() + 2 * end;
        let mut head = [(len / 512) as u8, (len / 2) as u8, 0, 0];
        head[2..].copy_from_slice(&((n * samples) as u16).to_be_bytes());
        let parity = head.iter().chain(&directory).fold(0, |p, b| p ^ b);
        head[0] |= ((parity ^ parity >> 4) & 15 ^ 15) << 4;
        units.push([&head[..], &format.unwrap_or_default(), &directory, &segments.concat()].concat());
    }
    units
}

fn write_sync(plan: Plan, channels: usize, substreams: usize) -> Vec<u8> {
    let mut d = vec![0u8; SYNC_BYTES];
    d[..4].copy_from_slice(&SYNC);
    d[4] = if channels > 2 { 0x22 } else { 0x2f };
    d[5] = plan.rate_code << 4 | if channels > 2 { plan.rate_code } else { 15 };
    d[7] = plan.assignment;
    d[8..10].copy_from_slice(&[0xb7, 0x52]);
    d[14] = 0x80;
    d[15] = 0xff;
    d[16] = (substreams as u8) << 4;
    d[17] = if substreams == 2 { 0x0d } else { 0x05 };
    let crc = crc16(&d[..SYNC_BYTES - 2]).to_be_bytes();
    d[SYNC_BYTES - 2..].copy_from_slice(&crc);
    d
}

fn write_restart(w: &mut Writer, rng: &mut Rng, s: &mut State) {
    let start = w.len;
    w.put(14, if s.wide { 0x31ec } else { 0x31ea + s.second as u32 });
    w.put(16, s.time as u32);
    for v in [s.min, s.max, s.max] {
        w.put(4, v as u32);
    }
    w.put(4, rng.from(0, 6) as u32);
    w.put(23, rng.from(0, 0x7f_ffff) as u32);
    w.put(4, 4);
    w.put(5, if s.wide { 31 } else { 24 });
    w.put(10, 24 << 5 | 24);
    // A protected block has a greatest size, which many channels could go beyond in long units.
    s.protected = rng.one_in(3) && !(s.wide && (s.loud || s.long));
    w.put(1, s.protected as u32);
    w.put(8, 0);
    w.put(16, 0);
    let mut places: Vec<u32> = (0..=s.max as u32).collect();
    for i in (1..places.len()).rev() {
        places.swap(i, rng.from(0, i as i64) as usize);
    }
    places.iter().for_each(|p| w.put(6, *p));
    let crc = crc8_bits(&Bits::new(&w.data), start, w.len);
    w.put(8, crc as u32);
    s.guards = 255;
    s.block = 8;
    s.matrices.clear();
    s.config.clear();
    s.quantiser = [0; ROW];
}

/// A number whose size is up to `most`, in units of `1 << shift`, and the bits it takes.
fn small(rng: &mut Rng, most: i64, shift: u32) -> (i32, u32) {
    let v = rng.from(-(most >> shift), most >> shift) as i32;
    (v, 33 - if v < 0 { !v } else { v }.leading_zeros())
}

fn write_header(w: &mut Writer, rng: &mut Rng, s: &mut State, restart: bool, first: bool, size: usize, filters: &mut [bool; ROW]) {
    if s.guards & guard::GUARDS != 0 {
        let new = !s.loud && rng.one_in(6);
        w.put(1, new as u32);
        if new {
            // Never against what has to change at a restart, or the size of a block.
            s.guards = rng.next() as u8 | guard::BLOCK_SIZE | if restart { guard::QUANTISER } else { 0 };
            w.put(8, s.guards as u32);
        }
    }
    let changed = size != s.block;
    w.put(1, changed as u32);
    if changed {
        s.block = size;
        w.put(9, size as u32);
    }
    if s.guards & guard::MATRICES != 0 {
        let new = first && rng.one_in(2);
        w.put(1, new as u32);
        if new && s.wide {
            write_wide_matrices(w, rng, s);
        } else if new {
            s.matrices.clear();
            let count = rng.from(0, 6);
            w.put(4, count as u32);
            for _ in 0..count {
                w.put(4, rng.from(0, s.max as i64) as u32);
                let fraction = rng.from(0, 14) as u32;
                w.put(4, fraction);
                s.matrices.push(rng.one_in(2) as u32);
                w.put(1, s.matrices[s.matrices.len() - 1]);
                // The sum of their sizes stays at one or under.
                let mut left = 1i64 << fraction;
                for _ in 0..s.max + if s.second { 1 } else { 3 } {
                    let v = small(rng, left, 0).0;
                    left -= v.unsigned_abs() as i64;
                    w.put(1, (v != 0) as u32);
                    if v != 0 {
                        w.put(fraction + 2, v as u32);
                    }
                }
                if s.second {
                    w.put(4, if rng.one_in(2) { rng.from(1, 15) as u32 } else { 0 });
                }
            }
        }
    }
    if s.guards & guard::SHIFT != 0 {
        let new = first && (rng.one_in(3) || s.loud && restart);
        w.put(1, new as u32);
        for _ in 0..if new { s.max + 1 } else { 0 } {
            w.put(4, if s.loud { -rng.from(5, 8) } else { rng.from(0, 3) } as u32);
        }
    }
    let mut all = restart;
    if s.guards & guard::QUANTISER != 0 {
        let new = first && rng.one_in(3);
        w.put(1, new as u32);
        if new {
            all = true;
            for q in &mut s.quantiser[..=s.max] {
                *q = rng.from(0, 6) as u32;
                w.put(4, *q);
            }
        }
    }
    for c in s.min..=s.max {
        let new = all || rng.one_in(3);
        w.put(1, new as u32);
        if !new {
            continue;
        }
        // Both filters or none, as they share a shift. None right after a restart, where FFmpeg still
        // has the past from before it, and barfoo begins with zeros.
        let filter = !restart && !s.loud && filters[c] && s.guards & (guard::FILTER_A | guard::FILTER_B) == guard::FILTER_A | guard::FILTER_B && rng.one_in(2);
        let b = rng.from(0, 4) as usize;
        let a = rng.from(0, 8 - b as i64) as usize;
        let precision = rng.from(8, 15) as u32;
        for (guard, order, second) in [(guard::FILTER_A, a, false), (guard::FILTER_B, b, true)] {
            if s.guards & guard == 0 {
                continue;
            }
            w.put(1, filter as u32);
            if !filter {
                continue;
            }
            filters[c] = false;
            w.put(4, order as u32);
            if order == 0 {
                continue;
            }
            let shift = rng.from(0, 3) as u32;
            let most = (1i64 << precision) * 8 / 10 / (a + b) as i64;
            let coeffs: Vec<_> = (0..order).map(|_| small(rng, most, shift)).collect();
            let width = coeffs.iter().map(|c| c.1).max().unwrap();
            let width = rng.from(width as i64, 16 - shift as i64) as u32;
            w.put(4, precision);
            w.put(5, width);
            w.put(3, shift);
            coeffs.iter().for_each(|c| w.put(width, c.0 as u32));
            let past = second && rng.one_in(2);
            w.put(1, past as u32);
            if past {
                let (width, shift) = (rng.from(0, 12) as u32, rng.from(0, 5) as u32);
                w.put(4, width);
                w.put(4, shift);
                (0..order).for_each(|_| w.put(width, rng.next() as u32));
            }
        }
        let q = s.quantiser[c];
        if s.guards & guard::OFFSET != 0 {
            let new = rng.one_in(2);
            w.put(1, new as u32);
            if new {
                w.put(15, small(rng, 1 << 12 >> q, 0).0 as u32);
            }
        }
        let kind = rng.from(0, 3) as usize;
        let most = if s.loud { if s.wide { 28 } else { 24 } } else if kind == 0 { 14 } else { 11 };
        let lsbs = q + rng.from(0, most - q as i64) as u32;
        w.put(2, kind as u32);
        w.put(5, lsbs);
        s.kinds[c] = (kind, lsbs);
    }
}

/// Matrices as Atmos's substream has them.
fn write_wide_matrices(w: &mut Writer, rng: &mut Rng, s: &mut State) {
    let new = s.config.is_empty() || rng.one_in(2);
    w.put(1, new as u32);
    let mut shifts = vec![0; s.config.len()];
    if new {
        let config = s.config.is_empty() || rng.one_in(2);
        w.put(1, config as u32);
        if config {
            s.matrices.clear();
            s.config.clear();
            let count = rng.from(1, 16) as usize;
            w.put(4, count as u32 - 1);
            for _ in 0..count {
                let fraction = rng.from(0, 14) as u32;
                let shift = if rng.one_in(4) { rng.from(0, 2) } else { 1 } as u32;
                w.put(4, rng.from(0, s.max as i64) as u32);
                w.put(4, fraction);
                w.put(3, shift);
                let bypass = rng.from(0, 3) as u32;
                w.put(2, bypass);
                w.put(4, if rng.one_in(2) { rng.from(1, 15) as u32 } else { 0 });
                let mask = (rng.next() & rng.next()) as u32 & ((1 << (s.max + 1)) - 1);
                w.put(s.max as u32 + 1, mask);
                s.matrices.push(bypass);
                s.config.push((fraction, mask, 0));
                shifts.push(shift);
            }
        }
        for (n, (fraction, mask, _)) in s.config.iter().enumerate() {
            let mut left = 1i64 << fraction >> shifts.get(n).copied().unwrap_or(1).saturating_sub(1);
            for _ in 0..mask.count_ones() {
                let v = small(rng, left, 0).0;
                left -= v.unsigned_abs() as i64;
                w.put(fraction + 2, v as u32);
            }
        }
    }
    let moving = rng.one_in(2);
    w.put(1, moving as u32);
    if moving {
        let new = rng.one_in(2);
        w.put(1, new as u32);
        if new {
            // With the changes' sizes at first, too.
            let config = rng.one_in(2) || s.config.iter().all(|c| c.2 == 0);
            w.put(1, config as u32);
            if config {
                for c in &mut s.config {
                    c.2 = rng.from(0, 7) as u32;
                    w.put(4, c.2);
                    w.put(2, rng.from(0, 3) as u32);
                }
            }
            for (_, mask, bits) in s.config.iter().filter(|c| c.2 > 0) {
                (0..mask.count_ones()).for_each(|_| w.put(bits + 1, rng.next() as u32));
            }
        }
    }
}

/// The extra data after an access unit with metadata for so many channels, the first six a bed.
pub fn evolution(rng: &mut Rng, channels: usize) -> Vec<u8> {
    let mut frame = Writer::default();
    frame.put(5, 0);
    for other in [true, false] {
        if other && rng.one_in(2) {
            // Of another kind.
            frame.put(5, rng.from(1, 10) as u32);
            frame.put(5, 1);
            frame.put(9, 3 << 1);
            frame.put(24, rng.next() as u32);
        }
        if !other {
            frame.put(5, 11);
            let offset = rng.one_in(2);
            frame.put(1, offset as u32);
            if offset {
                frame.put(12, (rng.from(0, 39) as u32) << 1);
            }
            frame.put(4, if offset { 0 } else { 1 });
            if offset {
                frame.put(7, 0);
            }
            let payload = random_metadata(rng, channels);
            // Numbers of eight bits that go on.
            let len = payload.len() as u32;
            if len >= 256 {
                frame.put(8, (len >> 8) - 1);
                frame.put(1, 1);
            }
            frame.put(8, len & 255);
            frame.put(1, 0);
            payload.iter().for_each(|b| frame.put(8, *b as u32));
        }
    }
    // No more, and no protection.
    frame.put(9, 0);
    let mut d = vec![(frame.data.len() >> 8) as u8, frame.data.len() as u8];
    d.extend(frame.data);
    if d.len() % 2 == 0 {
        d.push(0);
    }
    d.push(d.iter().fold(0xa9, |p, b| p ^ b));
    let len = d.len() as u16 / 2;
    let parity = [len, len >> 4, len >> 8].iter().fold(15, |p, n| p ^ n & 15);
    [&(parity << 12 | len).to_be_bytes()[..], &d].concat()
}

/// Object audio metadata that uses all there is, for a bed of 5.1 and objects.
fn random_metadata(rng: &mut Rng, channels: usize) -> Vec<u8> {
    let mut w = Writer::default();
    let mut any = |w: &mut Writer, bits: u32| {
        let v = rng.next() as u32 & ((1u64 << bits) - 1) as u32;
        w.put(bits, v);
        v
    };
    w.put(2, 0);
    w.put(5, channels as u32 - 1);
    w.put(5, 5);
    // One bed, of the usual kind.
    w.put(4, 1);
    w.put(10, 0xf);
    w.put(5, channels as u32 - 7);
    w.put(1, 0);
    w.put(4, 4);
    let element = |w: &mut Writer, id: u32, e: Writer| {
        w.put(4, id);
        // Its flag, and up to whole bytes.
        let size = (e.len + 1).div_ceil(8);
        let mut v = vec![size - 1];
        while v[0] >= 16 {
            let rest = v[0];
            v[0] = (rest >> 4) - 1;
            v.insert(1, rest & 15);
        }
        for (i, n) in v.iter().enumerate() {
            w.put(4, *n as u32);
            w.put(1, (i + 1 < v.len()) as u32);
        }
        w.put(1, 0);
        for i in 0..size * 8 - 1 {
            w.put(1, if i < e.len { (e.data[i / 8] >> (7 - i % 8) & 1) as u32 } else { 0 });
        }
    };
    // An element that barfoo passes over.
    let mut e = Writer::default();
    any(&mut e, 21);
    element(&mut w, 9, e);
    let mut e = Writer::default();
    any(&mut e, 4);
    e.put(3, 0);
    element(&mut w, 2, e);
    let mut e = Writer::default();
    match any(&mut e, 1) {
        // The first bit of two for the offset.
        0 => {
            if any(&mut e, 1) == 1 {
                any(&mut e, 2);
            }
        }
        _ => {
            e.put(1, 0);
            any(&mut e, 5);
        }
    }
    let updates = any(&mut e, 3) + 1;
    for _ in 0..updates {
        any(&mut e, 6);
        if any(&mut e, 2) == 3 {
            match any(&mut e, 1) {
                1 => any(&mut e, 4),
                _ => any(&mut e, 11),
            };
        }
    }
    if any(&mut e, 1) == 0 {
        any(&mut e, 5);
    }
    let mut active = vec![];
    for n in 0..channels {
        for update in 0..updates {
            let silent = any(&mut e, 1) == 1;
            if n >= 6 {
                active.push(!silent);
            }
            let kind = if silent { 0 } else if update == 0 { 1 } else { any(&mut e, 2) };
            if kind & 1 != 0 {
                let which = if kind == 1 { 3 } else { any(&mut e, 2) };
                if which & 1 != 0 && any(&mut e, 2) == 2 {
                    any(&mut e, 6);
                }
                if which & 2 != 0 && any(&mut e, 1) == 0 {
                    any(&mut e, 5);
                }
            }
            let kind = if silent || n < 6 { 0 } else if update == 0 { 1 } else { any(&mut e, 2) };
            if kind & 1 != 0 {
                let which = if kind == 1 { 15 } else { any(&mut e, 4) };
                if which & 1 != 0 {
                    if update > 0 && any(&mut e, 1) == 1 {
                        any(&mut e, 9);
                    } else {
                        any(&mut e, 17);
                    }
                    if any(&mut e, 1) == 1 && any(&mut e, 1) == 0 {
                        any(&mut e, 4);
                    }
                }
                if which & 2 != 0 {
                    any(&mut e, 4);
                }
                if which & 4 != 0 {
                    match any(&mut e, 2) {
                        1 => any(&mut e, 5),
                        2 => any(&mut e, 15),
                        _ => 0,
                    };
                }
                if which & 8 != 0 && any(&mut e, 1) == 1 {
                    any(&mut e, 5);
                }
                any(&mut e, 1);
            }
            if any(&mut e, 1) == 1 {
                let more = any(&mut e, 4) + 1;
                (0..more).for_each(|_| _ = any(&mut e, 8));
            }
        }
    }
    element(&mut w, 1, e);
    let mut e = Writer::default();
    if any(&mut e, 1) == 1 {
        for _ in active.iter().filter(|a| **a) {
            if any(&mut e, 1) == 1 {
                match any(&mut e, 2) {
                    0 => any(&mut e, 2),
                    1 => 0,
                    _ => any(&mut e, 6),
                };
            }
        }
    }
    if any(&mut e, 1) == 1 {
        for _ in active.iter().filter(|a| **a) {
            if any(&mut e, 1) == 1 {
                let which = any(&mut e, 3);
                any(&mut e, 2 * which.count_ones());
            }
        }
    }
    element(&mut w, 5, e);
    w.data
}

fn write_samples(w: &mut Writer, rng: &mut Rng, s: &State) {
    let head = w.len;
    if s.protected {
        w.put(16, 0);
    }
    for _ in 0..s.block {
        for bits in &s.matrices {
            w.put(*bits, rng.next() as u32);
        }
        for c in s.min..=s.max {
            let (kind, lsbs) = s.kinds[c];
            if kind > 0 {
                // Any nine bits begin with a code; the longest ends with a 1.
                let bits = rng.next() as usize & 511;
                let len = bits::table(kind)[bits] as u32 & 63;
                w.put(len, (bits >> (9 - len)) as u32 | (len == 9) as u32);
            }
            w.put(lsbs - s.quantiser[c], rng.next() as u32);
        }
    }
    if s.protected {
        // The longest that is allowed.
        let len = (w.len - head - 16).min(16000) as u16;
        for (i, bit) in (0..16).rev().enumerate() {
            let at = head + i;
            w.data[at / 8] |= ((len >> bit & 1) as u8) << (7 - at % 8);
        }
        w.put(8, 0);
    }
}

/// FFmpeg's samples for a row of access units, as barfoo gives them.
pub fn by_ffmpeg(units: &[Vec<u8>]) -> Vec<i32> {
    ff::init().unwrap();
    let truehd = units[0].get(4..8) == Some(&SYNC_TRUEHD);
    let codec = ff::decoder::find(if truehd { ff::codec::Id::TRUEHD } else { ff::codec::Id::MLP }).expect("FFmpeg's decoder");
    let mut dec = ff::codec::context::Context::new_with_codec(codec).decoder().audio().unwrap();
    let mut frame = ff::frame::Audio::empty();
    let mut out = Vec::new();
    for (n, u) in units.iter().enumerate() {
        dec.send_packet(&ff::Packet::copy(u)).unwrap_or_else(|e| panic!("FFmpeg at unit {n} of {}: {e}, {:x?}", units.len(), &units[0][..40]));
        while dec.receive_frame(&mut frame).is_ok() {
            let n = frame.samples() * frame.channels() as usize;
            match frame.format() {
                ff::format::Sample::I32(_) => out.extend(frame.data(0)[..4 * n].chunks_exact(4).map(|b| i32::from_ne_bytes(b.try_into().unwrap()))),
                _ => out.extend(frame.data(0)[..2 * n].chunks_exact(2).map(|b| (i16::from_ne_bytes(b.try_into().unwrap()) as i32) << 16)),
            }
        }
    }
    out
}

fn by_barfoo(units: &[Vec<u8>]) -> Vec<i32> {
    let mut d = Decoder::new();
    let mut out = Vec::new();
    for (n, u) in units.iter().enumerate() {
        d.decode(u, &mut out).unwrap_or_else(|e| panic!("unit {n}: {e}"));
    }
    out
}

#[test]
fn random_streams_as_ffmpeg() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for round in 0..630 {
        let plan = Plan {
            rate_code: [0, 1, 2, 8, 9, 10][round / 21 % 6],
            assignment: (round % 21) as u8,
            units: 40,
            // FFmpeg takes no others.
            spare: 0,
            loud: false, kind: MLP,
        };
        let units = random_stream(&mut rng, plan);
        let (ours, theirs) = (by_barfoo(&units), by_ffmpeg(&units));
        assert!(ours.iter().any(|v| *v != 0), "round {round}: silence");
        assert_eq!(ours.len(), theirs.len(), "round {round}: length");
        if let Some(at) = ours.iter().zip(&theirs).position(|(a, b)| a != b) {
            panic!("round {round}, assignment {}: sample {at} is {} and not {}", plan.assignment, ours[at], theirs[at]);
        }
    }
}

#[test]
fn random_truehd_as_ffmpeg() {
    let mut rng = Rng(0x9876_5432_1fed_cba1);
    let mut most = 0;
    for round in 0..800 {
        let kind = Kind::random(&mut rng);
        let rate_code = [0, 1, 2, 8, 9, 10][round % 6];
        let units = random_stream(&mut rng, Plan { rate_code, assignment: 0, units: 40, spare: 0, loud: false, kind });
        let (ours, theirs) = (by_barfoo(&units), by_ffmpeg(&units));
        let channels = ours.len() / 40 / (40 << (rate_code & 7));
        most = most.max(channels);
        assert!(ours.iter().any(|v| *v != 0), "round {round}: silence");
        assert_eq!((ours.len(), round), (theirs.len(), round), "{kind:?}");
        if let Some(at) = ours.iter().zip(&theirs).position(|(a, b)| a != b) {
            panic!("round {round}, {kind:?}: sample {at} of {channels} channels is {:x} and not {:x}", ours[at], theirs[at]);
        }
    }
    assert_eq!(most, 8);
}

/// The assembly gives what the plain loops do: samples, errors and the encoder's check, on sound
/// streams of every kind and on damaged ones.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
#[test]
fn assembly_as_the_plain_loops() {
    if fast::Fast::new().is_none() {
        return;
    }
    let mut rng = Rng(0xfa57_0001);
    let (mut errors, mut loud) = (0, 0);
    for round in 0..1200u32 {
        let assignment = (round % 21) as u8;
        let rate_code = [0, 8, 1, 9, 2, 10][rng.from(0, 5) as usize];
        // Every other pair of rounds is TrueHD.
        let kind = if round / 2 % 2 == 1 { Kind::random(&mut rng).odd(&mut rng) } else { MLP };
        let mut units = random_stream(&mut rng, Plan { rate_code, assignment, units: 12, spare: 0, loud: round % 3 == 0, kind });
        if round % 2 == 1 {
            // Without a checksum's say the damage gets as far as the samples.
            for unit in &mut units[1..] {
                let len = unit.len() as i64;
                if len > 40 && rng.one_in(3) {
                    unit[rng.from(8, len - 1) as usize] ^= 1 << rng.from(0, 7);
                }
            }
        }
        // As made for processors with AVX-512 or large ARM cores, for the others, and plain. The
        // last one moves between large and small ARM cores as it goes.
        let mut ways = [Decoder::new(), Decoder::new(), Decoder::new(), Decoder::new()];
        ways.iter_mut().for_each(|d| d.unchecked = round % 4 == 3);
        for (i, way) in ways.iter_mut().enumerate() {
            let fast = way.fast.as_mut().unwrap();
            fast.asked = u32::MAX;
            fast.wide = i != 1 && (fast.wide || cfg!(target_arch = "aarch64"));
        }
        ways[2].fast = None;
        let mut out = [vec![], vec![], vec![], vec![]];
        for (n, unit) in units.iter().enumerate() {
            if cfg!(target_arch = "aarch64") && rng.one_in(2) {
                let wide = &mut ways[3].fast.as_mut().unwrap().wide;
                *wide = !*wide;
            }
            let got: Vec<_> = ways.iter_mut().zip(&mut out).map(|(d, out)| (d.decode(unit, out), d.mismatched())).collect();
            assert!(got.iter().all(|g| *g == got[2]), "round {round}, unit {n}: {got:?}");
            errors += got[0].0.is_err() as u32;
            loud += (round % 6 == 0 && got[0].0.is_ok()) as u32;
        }
        assert!(out.iter().all(|o| *o == out[2]), "round {round}");
    }
    assert!(errors > 100 && loud > 2000, "{errors}, {loud}");
}

/// A run of residuals of every size reads what the plain reader does, up to the last bit and past
/// it, and the checksum in steps of sixteen bytes is the one bit by bit.
#[test]
fn residuals_and_sums_as_bit_by_bit() {
    let mut rng = Rng(0x0dd_ba11);
    for round in 0..3000 {
        let data: Vec<u8> = (0..rng.from(0, 200)).map(|_| rng.next() as u8).collect();
        let mut plain = Bits::new(&data);
        plain.skip(rng.from(0, 70) as usize);
        let mut bits = Bits::new(&data);
        bits.skip(plain.at());
        let mut run = bits.run();
        let kinds: Vec<(usize, u32)> = (0..6).map(|_| (rng.from(0, 3) as usize, rng.from(0, 24) as u32)).collect();
        while !plain.overran() {
            run.refill();
            let n = rng.from(0, 15) as u32;
            assert_eq!(run.take(n), plain.get(n), "round {round}");
            for (kind, low) in &kinds {
                run.refill();
                let entry = bits::table(*kind)[plain.peek(9) as usize];
                plain.skip((entry & 63) as usize);
                let expected = ((entry as i32 >> 8) << low) + plain.get(*low) as i32;
                assert_eq!(run.residual(bits::table(*kind), *low), expected, "round {round}");
            }
            bits.go_on_from(&run);
            assert_eq!(bits.at(), plain.at(), "round {round}");
        }
        let crc = data.iter().fold(0xa2u8, |crc, b| (0..8).fold(crc, |c, _| c << 1 ^ if c & 0x80 != 0 { 0x63 } else { 0 }) ^ b);
        assert_eq!(sums(&data), (data.iter().fold(0, |p, b| p ^ b), crc), "round {round}");
    }
}

/// Samples that only fill the last unit are left off.
#[test]
fn the_end_is_exact() {
    for spare in [0, 1, 39, 40] {
        let plan = Plan { rate_code: 0, assignment: 20, units: 30, spare, loud: false, kind: MLP };
        let whole = by_barfoo(&random_stream(&mut Rng(99), Plan { spare: 0, ..plan }));
        let cut = by_barfoo(&random_stream(&mut Rng(99), plan));
        assert_eq!(cut.len(), (30 * 40 - spare) * 6);
        assert!(cut == whole[..cut.len()]);
    }
}

/// Whatever the damage, the decoder comes back at the next restart point with the right samples,
/// and gives nothing for a unit it can't trust.
#[test]
fn damage_is_noticed_and_passed() {
    let mut rng = Rng(0xfeed_beef_1234_5677);
    for round in 0..600 {
        let kind = if round % 2 == 1 { Kind::random(&mut rng) } else { MLP };
        let plan = Plan { rate_code: 1, assignment: (round / 2 % 21) as u8, units: 60, spare: 0, loud: false, kind };
        let good = random_stream(&mut rng, plan);
        let mut whole = Decoder::new();
        let expected: Vec<Vec<i32>> = good
            .iter()
            .map(|u| {
                let mut out = Vec::new();
                whole.decode(u, &mut out).unwrap();
                out
            })
            .collect();
        let mut units = good.clone();
        let hit = rng.from(5, 20) as usize;
        for _ in 0..rng.from(1, 8) {
            let at = rng.from(0, units[hit].len() as i64 - 1) as usize;
            units[hit][at] ^= rng.from(1, 255) as u8;
        }
        if rng.one_in(4) {
            let len = rng.from(0, units[hit].len() as i64) as usize;
            units[hit].truncate(len);
        }
        let mut d = Decoder::new();
        let resync = (hit + 1..60).find(|n| good[*n][4..7] == SYNC[..3]).unwrap();
        for (n, u) in units.iter().enumerate() {
            let mut out = Vec::new();
            let got = d.decode(u, &mut out);
            assert_eq!(got.is_err(), out.is_empty(), "round {round}, unit {n}");
            if n < hit || n >= resync {
                assert_eq!(got, Ok(80), "round {round}, unit {n}, damaged at {hit}");
                assert!(out == expected[n], "round {round}, unit {n}, damaged at {hit}");
            }
        }
    }
}

/// Damage that no checksum has caught: nothing makes the decoder panic.
#[test]
fn noise_is_no_stream() {
    let mut rng = Rng(77);
    let good = random_stream(&mut rng, Plan { rate_code: 0, assignment: 20, units: 30, spare: 0, loud: false, kind: MLP });
    for round in 0..4000 {
        let truehd = round % 2 == 1;
        let mut d = Decoder::new();
        let mut out = Vec::new();
        // Without checksums, so that the damage gets as far as it can.
        for u in &good {
            let last = if truehd { 7 } else { 5 };
            let mut s = Substream { ready: true, last, max: last, second: truehd, ..Default::default() };
            let mut noise = u.clone();
            for _ in 0..20 {
                let at = rng.from(0, noise.len() as i64 - 1) as usize;
                noise[at] = rng.next() as u8;
            }
            // MLP's six channels through the assembly, then TrueHD's eight.
            let channels = last + 1;
            d.format = Some(Format { truehd, rate: 48000, bits: 24, order: [0, 1, 2, 3, 4, 5, 6, 7], channels, substreams: 2, mask: 3, objects: None, metadata: false });
            d.substreams = std::array::from_fn(|_| s.clone());
            let format = d.format.unwrap();
            let _ = d.segment(0, &noise[noise.len() / 2..], false, &format, None);
            out.resize(40 * channels + SPARE, 0);
            let _ = d.segment(1, &noise[4..], false, &format, Some(&mut out));
            let _ = s.header(&mut Bits::new(&noise));
        }
    }
}

/// What FFmpeg's encoder makes gives back the samples it was given, and meets its own checks.
/// Skipped where FFmpeg has no such encoder.
#[test]
fn ffmpegs_files_come_back() {
    ff::init().unwrap();
    for (truehd, (rate, layout, wide)) in [false, true].into_iter().flat_map(|t| [
        (44100, ff::ChannelLayout::STEREO, false),
        (48000, ff::ChannelLayout::MONO, true),
        (96000, ff::ChannelLayout::_5POINT1_BACK, true),
        (88200, ff::ChannelLayout::_5POINT0_BACK, false),
        (192000, ff::ChannelLayout::STEREO, true),
    ].map(|f| (t, f))) {
        // The two have other names for the same surrounds.
        let layout = match layout {
            l if truehd && l == ff::ChannelLayout::_5POINT1_BACK => ff::ChannelLayout::_5POINT1,
            l if truehd && l == ff::ChannelLayout::_5POINT0_BACK => ff::ChannelLayout::_5POINT0,
            l => l,
        };
        let Some((units, samples)) = encoded(truehd, rate, layout, wide, 30000) else { return };
        let mut d = Decoder::new();
        let mut out = Vec::new();
        for (n, u) in units.iter().enumerate() {
            d.decode(u, &mut out).unwrap_or_else(|e| panic!("unit {n}: {e}"));
            assert!(!d.mismatched(), "unit {n}'s check");
        }
        assert_eq!(d.format().unwrap().rate, rate as u32);
        assert!(out.len() >= samples.len());
        assert!(out[..samples.len()] == samples[..], "{rate} Hz");
        assert!(out == by_ffmpeg(&units), "{rate} Hz");
    }
}

/// Made-up music through FFmpeg's encoder: the access units, and the samples left-justified.
pub fn encoded(truehd: bool, rate: i32, layout: ff::ChannelLayout, wide: bool, length: usize) -> Option<(Vec<Vec<u8>>, Vec<i32>)> {
    use ff::format::sample::{Sample, Type};
    let codec = ff::encoder::find(if truehd { ff::codec::Id::TRUEHD } else { ff::codec::Id::MLP })?;
    let format = if wide { Sample::I32(Type::Planar) } else { Sample::I16(Type::Planar) };
    let mut enc = ff::codec::context::Context::new_with_codec(codec).encoder().audio().ok()?;
    enc.set_rate(rate);
    enc.set_channel_layout(layout);
    enc.set_format(format);
    enc.compliance(ff::codec::Compliance::Experimental);
    let mut enc = enc.open_as(codec).ok()?;
    let channels = layout.channels() as usize;
    let mut rng = Rng(rate as u64 * 77 + 1);
    let (mut units, mut samples) = (Vec::new(), Vec::new());
    let size = enc.frame_size() as usize;
    let mut take = |enc: &mut ff::encoder::Audio| {
        let mut pkt = ff::Packet::empty();
        while enc.receive_packet(&mut pkt).is_ok() {
            units.push(pkt.data().unwrap().to_vec());
        }
    };
    for n in 0..length / size {
        let mut f = ff::frame::Audio::new(format, size, layout);
        f.set_rate(rate as u32);
        f.set_pts(Some((n * size) as i64));
        let mut block = vec![0i32; size * channels];
        for i in 0..size {
            let t = (n * size + i) as f64;
            for c in 0..channels {
                let v = (t * 0.031 * (c + 1) as f64).sin() * 0.3 + (t * 0.0071).cos() * 0.2;
                let v = (v * 8_388_608.0) as i32 + rng.from(-2000, 2000) as i32;
                block[i * channels + c] = if wide { v << 8 } else { v >> 8 << 16 };
            }
        }
        for c in 0..channels {
            for i in 0..size {
                let v = block[i * channels + c];
                match wide {
                    true => f.data_mut(c)[4 * i..4 * i + 4].copy_from_slice(&v.to_ne_bytes()),
                    false => f.data_mut(c)[2 * i..2 * i + 2].copy_from_slice(&((v >> 16) as i16).to_ne_bytes()),
                }
            }
        }
        samples.extend(block);
        enc.send_frame(&f).ok()?;
        take(&mut enc);
    }
    enc.send_eof().ok()?;
    take(&mut enc);
    Some((units, samples))
}

/// Where two streams are joined, a unit may come that has the time of the one before it: it is
/// decoded for what follows, and not heard.
#[test]
fn a_second_unit_of_the_same_time_is_dropped() {
    let mut rng = Rng(0xd0b1e);
    for _ in 0..50 {
        let kind = Kind::random(&mut rng);
        let units = random_stream(&mut rng, Plan { rate_code: 0, assignment: 0, units: 60, spare: 0, loud: false, kind });
        let expected = by_barfoo(&units);
        let at = (25..60).find(|n| units[*n][4..7] == SYNC[..3]).unwrap();
        let mut twice = units.clone();
        twice.insert(at, units[at].clone());
        assert!(by_barfoo(&twice) == expected);
    }
}

/// A set of eight channels made by the first and third substream, without the second, which is a
/// set of six by itself.
#[test]
fn substreams_of_another_set_are_passed_over() {
    let mut rng = Rng(0xa9a27);
    for substreams in [3, 4, 3, 4, 3, 4] {
        let kind = Kind { truehd: true, six: 0xf, eight: 0x4f, substreams, apart: true, ..MLP };
        let units = random_stream(&mut rng, Plan { rate_code: 0, assignment: 0, units: 40, spare: 0, loud: false, kind });
        let expected = by_barfoo(&units);
        assert_eq!(expected.len(), 40 * 40 * 8);
        let mut d = Decoder::new();
        let mut out = Vec::new();
        for u in &units {
            // The checksum of the second is wrong: nobody looks at it.
            let mut u = u.clone();
            let head = if u[4..7] == SYNC[..3] { 4 + SYNC_BYTES + if u[29] & 1 != 0 { 2 * (u[30] as usize >> 4) + 2 } else { 0 } } else { 4 };
            let (mut ends, mut dir) = (vec![], head);
            for _ in 0..substreams {
                ends.push(2 * (u16::from_be_bytes([u[dir], u[dir + 1]]) as usize & 0xfff));
                dir += if u[dir] & 0x80 != 0 { 4 } else { 2 };
            }
            u[dir + ends[0]..dir + ends[1]].fill(0x55);
            d.decode(&u, &mut out).unwrap();
        }
        assert!(out == expected);
    }
}

/// Streams with objects, against a checksum of samples and metadata that the crate they were ported
/// from gave too, compared one by one outside the repository.
#[test]
fn objects_as_truehd_has_them() {
    let mut rng = Rng(0xa7305);
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut add = |v: u64| hash = (hash ^ v).wrapping_mul(0x100_0000_01b3).rotate_left(23);
    for round in 0..300 {
        let kind = Kind::atmos(&mut rng);
        let rate_code = [0, 1, 8, 9, 0, 1][round % 6];
        let spare = if round % 5 == 0 { 7 } else { 0 };
        let units = random_stream(&mut rng, Plan { rate_code, assignment: 0, units: 30, spare, loud: round % 4 == 3, kind });
        let mut d = Decoder::with_objects();
        for (n, u) in units.iter().enumerate() {
            let mut out = vec![];
            let got = d.decode(u, &mut out).unwrap_or_else(|e| panic!("round {round}, unit {n}: {e}"));
            let format = d.format().unwrap();
            assert!(out.is_empty() && format.channels() == kind.objects && format.objects == Some(0x3f));
            assert_eq!(got, format.unit() - if n == 29 { spare } else { 0 });
            let o = d.objects().unwrap();
            o.samples[..kind.objects].iter().flat_map(|c| &c[..format.unit()]).for_each(|v| add(*v as u64));
            for m in &o.metadata {
                assert_eq!((&m.bed[..], m.updates.is_empty()), (&[0, 1, 2, 3, 4, 5][..], false));
                add(m.warp as u64);
                for u in &m.updates {
                    add((u.at << 16 | u.ramp) as u64);
                    for o in &u.objects {
                        [o.gain, o.divergence].iter().chain(&o.place).chain(&o.size).for_each(|v| add((v * 1e4).round() as i64 as u64));
                        add(o.zones as u64 | (o.above as u64) << 8 | (o.snap as u64) << 9 | (o.outside as u64) << 10);
                    }
                }
            }
        }
        // A decoder that isn't asked for them gives the ordinary channels, as if there were none.
        let mut d = Decoder::new();
        units.iter().for_each(|u| _ = d.decode(u, &mut vec![]).unwrap());
        assert_eq!((d.format().unwrap().channels(), d.format().unwrap().objects), (count(kind.eight), None));
    }
    assert_eq!(hash, 0x5e_31cf_72ba_e48c, "{hash:#x}");
}

/// Damage that the checksums let through never stops the decoder or the renderer.
#[test]
fn damaged_objects_are_survived() {
    let mut rng = Rng(0xbad);
    let mut errors = 0;
    for round in 0..400 {
        let kind = Kind::atmos(&mut rng);
        let mut units = random_stream(&mut rng, Plan { rate_code: 0, assignment: 0, units: 12, spare: 0, loud: round % 3 == 0, kind });
        for u in &mut units[1..] {
            let len = u.len() as i64;
            for _ in 0..rng.from(1, 3) {
                u[rng.from(8, len - 1) as usize] ^= 1 << rng.from(0, 7);
            }
        }
        let mut d = Decoder::with_objects();
        d.unchecked = true;
        let mut renderer = crate::atmos::Renderer::new(crate::atmos::LAYOUTS[round % 8].0, 48000).unwrap();
        for u in &units {
            let mut out = vec![];
            match d.decode(u, &mut out) {
                Ok(n) if n > 0 => {
                    let (f, o) = (d.format().unwrap(), d.objects().unwrap());
                    renderer.render(&o.samples[..f.channels()], f.objects.unwrap_or(0), &o.metadata, f.unit(), n, &mut out);
                }
                Ok(_) => {}
                Err(_) => errors += 1,
            }
        }
    }
    assert!(errors > 50, "{errors}");
    // Metadata by itself, bits turned at random.
    for _ in 0..20_000 {
        let mut d = evolution(&mut rng, 14);
        for _ in 0..rng.from(0, 6) {
            let at = rng.from(0, d.len() as i64 - 1) as usize;
            d[at] ^= 1 << rng.from(0, 7);
        }
        objects::payloads(&d).iter().for_each(|(at, p)| _ = oamd::read(p, *at));
        oamd::read(&d[rng.from(0, 20) as usize..], 0);
    }
}

/// Objects come out the same by all ways, damaged streams that pass the checks included.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
#[test]
fn objects_by_all_ways() {
    if fast::Fast::new().is_none() {
        return;
    }
    let mut rng = Rng(0xa7_a7a7);
    let (mut errors, mut good) = (0, 0);
    for round in 0..700u32 {
        let kind = Kind::atmos(&mut rng);
        let rate_code = [0, 1, 8, 9][round as usize % 4];
        let mut units = random_stream(&mut rng, Plan { rate_code, assignment: 0, units: 12, spare: 0, loud: round % 3 == 0, kind });
        if round % 2 == 1 {
            for unit in &mut units[1..] {
                let len = unit.len() as i64;
                if rng.one_in(3) {
                    unit[rng.from(8, len - 1) as usize] ^= 1 << rng.from(0, 7);
                }
            }
        }
        // As in `assembly_as_the_plain_loops`.
        let mut ways: [Decoder; 4] = std::array::from_fn(|_| Decoder::with_objects());
        for (i, way) in ways.iter_mut().enumerate() {
            way.unchecked = round % 4 == 3;
            let fast = way.fast.as_mut().unwrap();
            fast.asked = u32::MAX;
            fast.wide = i != 1 && (fast.wide || cfg!(target_arch = "aarch64"));
        }
        ways[2].fast = None;
        for (n, unit) in units.iter().enumerate() {
            if cfg!(target_arch = "aarch64") && rng.one_in(2) {
                let wide = &mut ways[3].fast.as_mut().unwrap().wide;
                *wide = !*wide;
            }
            let mut out: [Vec<i32>; 4] = Default::default();
            let got: Vec<_> = ways.iter_mut().zip(&mut out).map(|(d, out)| (d.decode(unit, out), d.mismatched())).collect();
            assert!(got.iter().all(|g| *g == got[2]), "round {round}, unit {n}: {got:?}");
            assert!(out.iter().all(|o| *o == out[2]), "round {round}, unit {n}");
            if got[0].0.is_err() {
                errors += 1;
                continue;
            }
            good += 1;
            let format = ways[0].format().unwrap();
            let [a, others @ ..] = ways.each_ref().map(|d| d.objects().unwrap());
            for (i, b) in others.iter().enumerate() {
                assert!(a.metadata == b.metadata, "round {round}, unit {n}, way {i}");
                for (c, (a, b)) in a.samples.iter().zip(&b.samples).take(format.channels()).enumerate() {
                    assert!(a[..format.unit()] == b[..format.unit()], "round {round}, unit {n}, way {i}, channel {c}");
                }
            }
        }
    }
    assert!(errors > 100 && good > 6000, "{errors}, {good}");
}

/// A unit whose directory points past its end, with the parity still right.
#[test]
fn a_wrong_directory_is_damage() {
    let mut rng = Rng(0xbad5);
    let mut tried = 0;
    for _ in 0..40 {
        let kind = Kind::atmos(&mut rng);
        let units = random_stream(&mut rng, Plan { rate_code: 0, assignment: 0, units: 12, spare: 0, loud: false, kind });
        for n in 1..12 {
            if units[n][4..7] == SYNC[..3] {
                continue;
            }
            let mut at = 4;
            for _ in 0..3 {
                at += if units[n][at] & 0x80 != 0 { 4 } else { 2 };
            }
            let mut u = units[n].clone();
            u[at] ^= 0x08;
            u[at + 1] ^= 0x80;
            let mut d = Decoder::with_objects();
            units[..n].iter().for_each(|u| _ = d.decode(u, &mut vec![]).unwrap());
            assert!(d.decode(&u, &mut vec![]).is_err());
            tried += 1;
        }
    }
    assert!(tried > 100);
}
