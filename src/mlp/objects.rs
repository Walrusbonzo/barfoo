// Ported from the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd): the 16-channel
// presentation's substream (restart mark 0x31EC), its description in the major sync, and the extra
// data and Evolution frames that carry the objects' metadata.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! TrueHD's fourth substream: Dolby Atmos. It has up to 16 channels, first those of a bed, which
//! belong to speakers, and then objects, each a sound of its own. Where the objects are is told by
//! metadata after the substreams of an access unit (see `oamd`).
//!
//! The substream differs from the others in its matrices, which can change evenly over an access
//! unit, and in taking residuals of more bits. It goes through `fast` like the substreams
//! it builds on; the loops here are for other processors, and for the blocks that `fast` can't take.

use super::*;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
use super::fast::{Fast, COLUMN, WIDE_TERMS};
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
type Fast = std::convert::Infallible;

/// The channels of a bed, a bit for each of the speakers numbered in `oamd`.
pub type Bed = u32;

/// What a major sync says of the fourth substream: which substreams make the set of channels, and
/// the bed. None when there is no such set, or one with sound fields in it, of which nothing is known.
pub fn described(d: &[u8]) -> Option<(u8, Bed)> {
    if d[17] >> 7 == 0 {
        return None;
    }
    let mask = 8 | (7 ^ 7 >> (d[16] & 3));
    if d[25] & 1 == 0 {
        return Some((mask, 0));
    }
    let mut bits = Bits::new(&d[26..d.len() - 2]);
    // Its length, dialogue level, mixing level and number of channels.
    bits.skip(4 + 5 + 6 + 5);
    const LFE: Bed = 1 << 3;
    let mut bed = 0;
    if bits.flag() {
        // Objects only, and perhaps an LFE.
        bed = if bits.flag() { LFE } else { 0 };
    } else {
        let content = bits.get(4);
        if content & 1 != 0 {
            bits.skip(2);
            bed = if bits.flag() {
                LFE
            } else {
                bits.skip(1);
                oamd::standard_bed(bits.get(10))
            };
        }
        if content & 2 != 0 {
            return None;
        }
    }
    Some((mask, if bits.overran() { 0 } else { bed }))
}

/// The objects' metadata in the extra data after an access unit's last substream: each payload with
/// the number of samples into the unit that it counts from.
pub fn payloads(d: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let mut found = Vec::new();
    let Some(&[a, b]) = d.first_chunk::<2>() else { return found };
    let nibbles = a ^ b;
    if (nibbles ^ nibbles >> 4) & 15 != 15 {
        // All zeros is padding.
        return found;
    }
    let len = 2 * ((a as usize & 15) << 8 | b as usize);
    let Some(d) = d.get(2..2 + len).filter(|d| d.len() >= 3) else { return found };
    let (body, parity) = d.split_at(len - 1);
    // The four bits before the frame's length count as if they stood in the other half of their byte.
    let first = body[0] >> 4;
    if body.iter().fold(0xa9 ^ first << 4 ^ first, |p, b| p ^ b) != parity[0] {
        return found;
    }
    let len = (body[0] as usize & 15) << 8 | body[1] as usize;
    let Some(frame) = body.get(2..2 + len) else { return found };
    let mut bits = Bits::new(frame);
    if bits.get(2) == 3 {
        variable(&mut bits, 2, 16);
    }
    if bits.get(3) == 7 {
        variable(&mut bits, 3, 10);
    }
    while !bits.overran() {
        let id = bits.get(5);
        if id == 0 {
            break;
        }
        let offset = if bits.flag() { Some(variable(&mut bits, 11, 2)) } else { None };
        if bits.flag() {
            variable(&mut bits, 11, 2);
        }
        if bits.flag() {
            variable(&mut bits, 2, 16);
        }
        if bits.flag() {
            bits.skip(8);
        }
        if !bits.flag() {
            // What to do with the payload when the stream is made into another kind.
            let aligned = offset.is_none() && bits.flag();
            bits.skip(if aligned { 2 } else { 0 } + if aligned || offset.is_some() { 7 } else { 0 });
        }
        let size = variable(&mut bits, 8, 4) as usize;
        if size * 8 > bits.left() {
            break;
        }
        if id == 11 {
            let mut payload = Vec::with_capacity(size + 3);
            while payload.len() < size {
                // Past the end it reads zeros.
                payload.extend(bits.get(32).to_be_bytes());
            }
            bits.go_to(bits.at() - 8 * (payload.len() - size));
            payload.truncate(size);
            found.push((offset.unwrap_or(0) as usize, payload));
        } else {
            bits.skip(8 * size);
        }
    }
    found
}

/// A number of `n` bits that goes on for as long as a flag after them says, `most` times at most.
pub fn variable(bits: &mut Bits, n: u32, most: u32) -> u32 {
    let mut v = 0u32;
    for _ in 0..most {
        v = v.wrapping_add(bits.get(n));
        if !bits.flag() {
            break;
        }
        v = v.wrapping_add(1).wrapping_shl(n);
    }
    v
}

/// A matrix as `Matrix`, but in 1/262144, for any number of channels, and with what is added to
/// its numbers over an access unit.
#[derive(Clone, Copy, Default)]
struct Wide {
    dest: usize,
    fraction: u32,
    /// How far its numbers are shifted to the left beyond their fraction, plus one.
    shift: u32,
    /// How many bits of the stream it takes.
    bypass: u32,
    dither: u32,
    /// The channels it has numbers for.
    mask: u32,
    coeffs: [i32; ROW],
    delta_bits: u32,
    delta_precision: u32,
    deltas: [i32; ROW],
    /// The numbers that aren't 0, made from the others when those change.
    terms: Terms,
}

/// The fourth substream's state between blocks.
pub struct Objects {
    /// What it has in common with the other substreams: the channels' numbers, guards, the size of a
    /// block, noise and time. Its arrays for eight channels aren't used.
    base: Substream,
    places: [usize; ROW],
    channels: [Channel; ROW],
    quantiser: [u32; ROW],
    output_shift: [i32; ROW],
    matrices: [Wide; MAX_MATRICES],
    count: usize,
    /// How many bits go past all of them.
    bypass: u32,
    /// Something of the channels isn't as it was for the last block, and nothing came before it: for `fast`.
    changed: bool,
    fresh: bool,
    /// Each row's bits that go past the matrices, the last matrix's lowest.
    bypassed: Box<[u64; MAX_UNIT]>,
    /// Columns for a matrix's noise, and for bypassed bits that are too many for `fast`'s.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
    extra: Box<[[i32; COLUMN]; 2]>,
    /// The access unit's samples, 24 bits each, a column for each channel.
    pub samples: Box<[[i32; MAX_UNIT]; ROW]>,
    /// The metadata that came with the access unit.
    pub metadata: Vec<oamd::Metadata>,
}

impl Objects {
    pub fn new() -> Self {
        Objects {
            base: Substream::default(),
            places: [0; ROW],
            channels: [Channel::default(); ROW],
            quantiser: [0; ROW],
            output_shift: [0; ROW],
            matrices: [Wide::default(); MAX_MATRICES],
            count: 0,
            bypass: 0,
            changed: true,
            fresh: true,
            bypassed: Box::new([0; MAX_UNIT]),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
            extra: Box::new([[0; COLUMN]; 2]),
            samples: Box::new([[0; MAX_UNIT]; ROW]),
            metadata: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.base.ready = false;
    }

    /// Decode the substream's part of an access unit of `unit` samples. `rows` have the channels of
    /// the substreams below, or `fast` has them in its columns when it is there. Also says whether the
    /// encoder's check failed.
    pub(super) fn segment(&mut self, data: &[u8], unit: usize, rows: &mut Rows, past: &mut Past, dither: &mut Dither, mut fast: Option<&mut Fast>) -> Result<(End, bool)> {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
        if let Some(fast) = &mut fast {
            fast.load(data);
        }
        let mut bits = Bits::new(data);
        let mut end = End::default();
        let (mut done, mut mismatch) = (0, false);
        self.base.next_unit(unit);
        loop {
            if bits.flag() {
                if bits.flag() {
                    let (ready, due) = (self.base.ready, self.base.time);
                    let restart = Restart::read(&mut bits, ROW, true)?;
                    let mut wrong = self.restart(&restart)?;
                    let time = self.base.time;
                    wrong &= time == due.wrapping_add(done as u16);
                    end.again |= ready && done == 0 && time == due.wrapping_sub(unit as u16);
                    self.base.time = time.wrapping_sub(done as u16);
                    mismatch |= wrong;
                }
                if !self.base.ready {
                    return Err(Error::Waiting);
                }
                self.header(&mut bits)?;
            }
            if !self.base.ready {
                return Err(Error::Waiting);
            }
            let to = done + self.base.block;
            if to > unit {
                return Err(Error::Damaged("a block runs past its access unit"));
            }
            if self.base.protected {
                bits.skip(16);
            }
            if bits.overran() {
                return Err(Error::Damaged("a substream ends too early"));
            }
            let block = &mut rows[done..to];
            match &mut fast {
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
                Some(fast) => self.read(fast, &mut bits, block, done, past)?,
                _ => {
                    self.residuals(&mut bits, block)?;
                    predict_all(&mut self.channels, &self.quantiser, self.base.min, self.base.max, block, past);
                }
            }
            if self.base.protected {
                bits.skip(8);
            }
            if bits.overran() {
                return Err(Error::Damaged("a substream ends too early"));
            }
            match &mut fast {
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
                Some(fast) => self.finish(fast, done, to - done, unit, dither),
                _ => {
                    self.rematrix(block, done, unit, dither);
                    self.deliver(block, done);
                }
            }
            done = to;
            if bits.flag() {
                break;
            }
        }
        if done != unit {
            return Err(Error::Damaged("an access unit lacks samples"));
        }
        end.spare = spare(&mut bits);
        Ok((end, mismatch))
    }

    fn restart(&mut self, r: &Restart) -> Result<bool> {
        if !r.wide {
            return Err(Error::Damaged("a restart header's mark"));
        }
        let folded = self.base.check ^ self.base.check >> 16;
        let wrong = self.base.ready && (folded ^ folded >> 8) & 0xff != r.check;
        self.base = Substream {
            ready: true,
            min: r.min,
            max: r.max,
            last: r.last,
            seed: r.seed,
            second: true,
            time: r.time,
            protected: r.protected,
            ..Default::default()
        };
        self.places = r.places;
        self.channels = [Channel::default(); ROW];
        (self.quantiser, self.output_shift) = ([0; ROW], [0; ROW]);
        (self.matrices, self.count, self.bypass) = ([Wide::default(); MAX_MATRICES], 0, 0);
        (self.changed, self.fresh) = (true, true);
        Ok(wrong)
    }

    fn header(&mut self, bits: &mut Bits) -> Result<()> {
        self.changed = true;
        let base = &mut self.base;
        if base.guards & guard::GUARDS != 0 && bits.flag() {
            base.guards = bits.get(8) as u8;
        }
        if base.guards & guard::BLOCK_SIZE != 0 && bits.flag() {
            base.block = bits.get(9) as usize;
            if !(8..=MAX_UNIT).contains(&base.block) {
                return Err(Error::Damaged("a block's size"));
            }
        }
        let guards = base.guards;
        if guards & guard::MATRICES != 0 && bits.flag() {
            self.matrices(bits)?;
        }
        if guards & guard::SHIFT != 0 && bits.flag() {
            for s in &mut self.output_shift[..=self.base.last] {
                *s = bits.signed(4);
            }
        }
        if guards & guard::QUANTISER != 0 && bits.flag() {
            for q in &mut self.quantiser[..=self.base.max] {
                *q = bits.get(4);
            }
        }
        for c in &mut self.channels[self.base.min..=self.base.max] {
            if bits.flag() {
                c.header(bits, guards, 31)?;
            }
        }
        Ok(())
    }

    fn matrices(&mut self, bits: &mut Bits) -> Result<()> {
        let last = self.base.last;
        if bits.flag() {
            if bits.flag() {
                self.count = bits.get(4) as usize + 1;
                for m in &mut self.matrices[..self.count] {
                    // The last changes' sizes stay.
                    *m = Wide { delta_bits: m.delta_bits, delta_precision: m.delta_precision, deltas: m.deltas, ..Default::default() };
                    (m.dest, m.fraction, m.shift) = (bits.get(4) as usize, bits.get(4), bits.get(3));
                    (m.bypass, m.dither) = (bits.get(2), bits.get(4));
                    m.mask = bits.get(last as u32 + 1);
                    if m.dest > last || m.fraction > 14 {
                        self.count = 0;
                        return Err(Error::Damaged("a matrix"));
                    }
                }
                self.base.noisy = self.matrices[..self.count].iter().any(|m| m.dither > 0);
            }
            for m in &mut self.matrices[..self.count] {
                for (c, to) in m.coeffs[..=last].iter_mut().enumerate() {
                    *to = if m.mask >> c & 1 != 0 { bits.signed(m.fraction + 2) << (17 + m.shift - m.fraction) } else { 0 };
                }
            }
        }
        if !bits.flag() {
            self.matrices[..self.count].iter_mut().for_each(|m| m.deltas = [0; ROW]);
        } else if bits.flag() {
            if bits.flag() {
                for m in &mut self.matrices[..self.count] {
                    (m.delta_bits, m.delta_precision) = (bits.get(4), bits.get(2));
                }
            }
            for m in &mut self.matrices[..self.count] {
                for (c, to) in m.deltas[..=last].iter_mut().enumerate() {
                    let given = m.delta_bits > 0 && m.mask >> c & 1 != 0;
                    *to = if given { bits.signed(m.delta_bits + 1) << (17 + m.shift - m.fraction - m.delta_precision) } else { 0 };
                }
            }
        }
        for m in &mut self.matrices[..self.count] {
            m.terms = Terms::of(&m.coeffs[..=last], &m.deltas);
        }
        self.bypass = self.matrices[..self.count].iter().map(|m| m.bypass).sum();
        Ok(())
    }

    /// Read a block's residuals into the rows, and the bits that go past the matrices.
    fn residuals(&mut self, bits: &mut Bits, rows: &mut [[i32; ROW]]) -> Result<()> {
        let (min, max) = (self.base.min, self.base.max);
        #[derive(Clone, Copy)]
        struct Reading {
            table: &'static bits::Table,
            low: u32,
            add: i32,
            quantiser: u32,
            refill: bool,
        }
        let mut readings = [Reading { table: bits::table(0), low: 0, add: 0, quantiser: 0, refill: false }; ROW];
        let bypass = self.bypass;
        // The most bits read since the refill that begins every row.
        let mut most = bypass;
        for c in min..=max {
            let (ch, quantiser) = (&self.channels[c], self.quantiser[c]);
            let low = ch.lsbs.checked_sub(quantiser).ok_or(Error::Damaged("a residual's size"))?;
            let middle = match (ch.huffman, low) {
                (0, 0) => 0,
                (0, _) => 1 << (low - 1),
                (kind, _) => ((4i64 << low) >> kind) as i32,
            };
            let bits = low + if ch.huffman > 0 { 9 } else { 0 };
            let refill = most + bits > 56;
            most = bits + if refill { 0 } else { most };
            readings[c] = Reading { table: bits::table(ch.huffman), low, add: ch.offset.wrapping_sub(middle), quantiser, refill };
        }
        let readings = &readings[min..max + 1];
        let mut run = bits.run();
        for (row, bypassed) in rows.iter_mut().zip(self.bypassed.iter_mut()) {
            run.refill();
            *bypassed = run.take_many(bypass);
            for (to, r) in row[min..max + 1].iter_mut().zip(readings) {
                if r.refill {
                    run.refill();
                }
                *to = run.residual(r.table, r.low).wrapping_add(r.add) << r.quantiser;
            }
        }
        bits.go_on_from(&run);
        Ok(())
    }

    fn rematrix(&mut self, rows: &mut [[i32; ROW]], done: usize, unit: usize, dither: &mut Dither) {
        self.base.draw(unit, dither);
        // Where each matrix's bits are.
        let mut bit = self.bypass;
        let mut noise = [0i64; MAX_UNIT];
        for (n, m) in self.matrices[..self.count].iter().enumerate() {
            bit -= m.bypass;
            let mask = -1i32 << self.quantiser[m.dest];
            let mut noisy = &[0i64; MAX_UNIT];
            if m.dither > 0 {
                for (to, v) in noise[..rows.len()].iter_mut().zip(dithered(dither, self.count - n, done, unit)) {
                    *to = (v as i64) << (11 + m.dither);
                }
                noisy = &noise;
            }
            let terms = &m.terms;
            let to = Target { dest: m.dest % ROW, mask, bit, bits: (1 << m.bypass) - 1, done, step: (65536 / unit as i64) << 2 };
            macro_rules! apply {
                ($($n:literal)*) => {
                    match (terms.count, terms.moving) {
                        $(($n, false) => terms.apply::<$n, false>(rows, noisy, &self.bypassed, to),
                        ($n, true) => terms.apply::<$n, true>(rows, noisy, &self.bypassed, to),)*
                        _ => {}
                    }
                };
            }
            apply!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16);
        }
        if done + rows.len() == unit {
            self.move_on();
        }
    }

    /// At an access unit's end, the matrices' numbers have changed for good.
    fn move_on(&mut self) {
        for m in self.matrices[..self.count].iter_mut().filter(|m| m.terms.moving) {
            for (c, d) in m.coeffs.iter_mut().zip(&m.deltas) {
                *c = c.wrapping_add(*d);
            }
            m.terms = Terms::of(&m.coeffs[..=self.base.last], &m.deltas);
        }
    }

    /// Read and predict a block into the columns.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
    fn read(&mut self, fast: &mut Fast, bits: &mut Bits, rows: &mut [[i32; ROW]], done: usize, past: &mut Past) -> Result<()> {
        let (min, end) = (self.base.min, self.base.max + 1);
        let part = fast::Part {
            channels: &mut self.channels[min..end],
            quantiser: &self.quantiser[min..end],
            min,
            bypass: self.bypass,
            changed: self.changed,
            fresh: self.fresh,
        };
        if fast::read_wide(part, fast, bits, done, rows.len())? {
            (self.changed, self.fresh) = (false, false);
            return Ok(());
        }
        // The plain loops need the past, and leave it where the others find it.
        let kept = end > min && end - min <= fast::CHANNELS;
        if kept && !self.fresh {
            let given: [_; ROW] = std::array::from_fn(|c| self.channels[c].given.then_some(self.channels[c].errors));
            fast::move_past(&mut self.channels[min..end], fast, false);
            for (ch, errors) in self.channels.iter_mut().zip(given) {
                ch.errors = errors.unwrap_or(ch.errors);
            }
        }
        self.residuals(bits, rows)?;
        predict_all(&mut self.channels, &self.quantiser, min, self.base.max, rows, past);
        for c in min..end {
            for (to, row) in fast.columns[c][done..].iter_mut().zip(&*rows) {
                *to = row[c];
            }
        }
        for (to, v) in fast.bypassed.iter_mut().zip(&self.bypassed[..rows.len()]) {
            *to = *v as i32;
        }
        if kept {
            self.channels.iter_mut().for_each(|c| c.given = false);
            fast::move_past(&mut self.channels[min..end], fast, true);
            self.fresh = false;
        }
        Ok(())
    }

    /// `rematrix` and `deliver`, from the columns.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
    fn finish(&mut self, fast: &mut Fast, done: usize, rows: usize, unit: usize, dither: &mut Dither) {
        self.base.draw(unit, dither);
        let mut bit = self.bypass;
        let [noise, high] = &mut *self.extra;
        for (n, m) in self.matrices[..self.count].iter().enumerate() {
            bit -= m.bypass;
            let terms = &m.terms;
            if m.dither > 0 {
                fast::fill(&mut noise[..rows], dither, self.count - n, done, unit);
            }
            let column = |c: u8| fast.columns[c as usize % ROW][done..].as_ptr();
            let mut wide = fast::WideMatrix {
                from: std::array::from_fn(|i| if i < terms.count { column(terms.from[i]) } else { noise.as_ptr() }),
                coeffs: [0; WIDE_TERMS],
                deltas: [0; WIDE_TERMS],
                terms: terms.count,
                moving: terms.moving,
                to: std::ptr::null_mut(),
                mask: -1 << self.quantiser[m.dest],
                bypassed: fast.bypassed.as_ptr(),
                bit,
                bits: (1 << m.bypass) - 1,
                part: 0,
                step: (65536 / unit as i64) << 2,
            };
            wide.part = done as i64 * wide.step;
            wide.coeffs[..ROW].copy_from_slice(&terms.coeffs);
            wide.deltas[..ROW].copy_from_slice(&terms.deltas);
            if m.dither > 0 {
                wide.coeffs[terms.count] = 1 << (11 + m.dither);
                wide.terms += 1;
            }
            if bit + m.bypass > 32 {
                // More than the column of bypassed bits holds. Hardly ever.
                high.iter_mut().zip(&self.bypassed[..rows]).for_each(|(to, v)| *to = (*v >> bit) as i32);
                (wide.bypassed, wide.bit) = (high.as_ptr(), 0);
            }
            // SAFETY: its pointers are to columns of `fast` from `done` on, and to whole ones here.
            unsafe { fast.wide_matrix(wide, m.dest, done, rows) };
        }
        if done + rows == unit {
            self.move_on();
        }
        for c in 0..=self.base.last {
            let to = &mut self.samples[self.places[c]][done..done + rows];
            let fold = fast.wide_output(c, to, done, self.output_shift[c]);
            self.base.check ^= (fold & 0xff_ffff) << (c & 7);
        }
    }

    fn deliver(&mut self, rows: &[[i32; ROW]], done: usize) {
        for c in 0..=self.base.last {
            let (left, right) = (self.output_shift[c].max(0), (-self.output_shift[c]).max(0));
            let to = &mut self.samples[self.places[c]][done..][..rows.len()];
            for (row, to) in rows.iter().zip(&mut *to) {
                *to = row[c];
            }
            let (mut fold, mut size) = (0, 0);
            for v in &mut *to {
                *v = *v << left >> right;
                fold ^= *v;
                size |= *v ^ *v >> 31;
            }
            self.base.check ^= (fold as u32 & 0xff_ffff) << (c & 7);
            // Hardly ever.
            if size >= 1 << 23 {
                to.iter_mut().for_each(|v| *v = (*v).clamp(-1 << 23, (1 << 23) - 1));
            }
        }
    }
}

/// A matrix's terms without those that are 0.
#[derive(Clone, Copy, Default)]
struct Terms {
    count: usize,
    /// They change over the access unit.
    moving: bool,
    from: [u8; ROW],
    coeffs: [i32; ROW],
    deltas: [i32; ROW],
}

/// Where a matrix's sums go, and what becomes of them on the way.
struct Target {
    dest: usize,
    mask: i32,
    /// Its bypassed bits.
    bit: u32,
    bits: u64,
    /// The rows of the access unit before these, and the part of a change that a row makes.
    done: usize,
    step: i64,
}

impl Terms {
    fn of(coeffs: &[i32], deltas: &[i32; ROW]) -> Self {
        let mut t = Terms::default();
        for (c, (k, d)) in coeffs.iter().zip(deltas).enumerate().filter(|(_, (k, d))| **k != 0 || **d != 0) {
            (t.from[t.count], t.coeffs[t.count], t.deltas[t.count]) = (c as u8, *k, *d);
            t.moving |= *d != 0;
            t.count += 1;
        }
        t
    }

    /// Work out a channel of every row; `N` is the number of terms, `MOVING` whether they change.
    fn apply<const N: usize, const MOVING: bool>(&self, rows: &mut [[i32; ROW]], noise: &[i64; MAX_UNIT], bypassed: &[u64; MAX_UNIT], to: Target) {
        let from: [usize; N] = std::array::from_fn(|i| self.from[i] as usize % ROW);
        let coeffs: [i64; N] = std::array::from_fn(|i| self.coeffs[i] as i64);
        let deltas: [i64; N] = std::array::from_fn(|i| self.deltas[i] as i64);
        let mut part = to.done as i64 * to.step;
        for ((row, noise), bypassed) in rows.iter_mut().zip(noise).zip(bypassed) {
            let (mut sum, mut change) = (*noise, 0i64);
            for i in 0..N {
                sum += row[from[i] % ROW] as i64 * coeffs[i];
            }
            if MOVING {
                for i in 0..N {
                    change += row[from[i] % ROW] as i64 * deltas[i];
                }
                sum = sum.wrapping_add((change >> 18).wrapping_mul(part));
                part += to.step;
            }
            row[to.dest] = ((sum >> 18) as i32 & to.mask).wrapping_add((bypassed >> to.bit & to.bits) as i32);
        }
    }
}
