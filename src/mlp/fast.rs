// The arithmetic is that of the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd), as
// in mod.rs; this way of doing it is barfoo's own.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! What the fast ways of `x86` and `arm` share: a block's samples go into columns, one for each
//! channel, where the matrices and the output take several rows at a time.

use super::*;

#[cfg(target_arch = "aarch64")]
use super::arm as here;
#[cfg(target_arch = "arm")]
use super::arm32 as here;
#[cfg(target_arch = "x86_64")]
use super::x86 as here;

/// Most bytes of an access unit, and what a block can read past its end before that is noticed.
const UNIT_BYTES: usize = 8192;
const SLACK: usize = ((MAX_UNIT + 2) * (48 + CHANNELS * 40) / 8 + 64).next_multiple_of(64);
/// Rows of a column, with room to work past the end: up to seven rows to the next eight, and on
/// ARM eight more that are loaded ahead.
pub const COLUMN: usize = MAX_UNIT + 16;

/// Channels of a substream that the loops for residuals and predictions take at most.
pub const CHANNELS: usize = here::CHANNELS;
/// Bits past the matrices that fit in `Fast::bypassed`.
const BYPASSED: u32 = 32;

/// Samples that `block` may write past its own.
pub const SPARE: usize = 8 * MAX_CHANNELS;

#[repr(C, align(64))]
pub struct Fast {
    /// The unit's samples, a column for each channel and then the noise. These come first to begin
    /// at whole cache lines, all of them: a small ARM core is a good deal slower otherwise.
    pub columns: [[i32; COLUMN]; ROW],
    /// The block's bypassed bits, the last matrix's lowest.
    pub bypassed: [i32; COLUMN],
    /// A substream's bytes, with room after them.
    pub data: [u8; UNIT_BYTES + SLACK],
    pub work: here::Work,
    pub plans: [here::Plan; MAX_SUBSTREAMS + 1],
    pub past: [here::Past; MAX_SUBSTREAMS + 1],
    /// What `here::wide` says, and how many substreams' parts may come before it is asked again:
    /// threads move between ARM's large and small cores.
    pub wide: bool,
    pub asked: u32,
}

const _: () = assert!((COLUMN * 4).is_multiple_of(64));

impl Fast {
    pub fn new() -> Option<Box<Fast>> {
        // SAFETY: numbers and pointers that aren't followed before they are set: all may be zero.
        let mut fast = here::usable().then(|| unsafe { Box::<Fast>::new_zeroed().assume_init() })?;
        (fast.wide, fast.asked) = (here::wide(), 512);
        Some(fast)
    }

    /// Take a substream's bytes, for `block`.
    pub fn load(&mut self, data: &[u8]) {
        self.asked -= 1;
        if self.asked == 0 {
            (self.wide, self.asked) = (here::wide(), 512);
        }
        self.data[..data.len()].copy_from_slice(data);
    }

    /// Work out one of Atmos's matrices, for column `dest` from row `done` on.
    ///
    /// # Safety
    /// What `m` points to must be columns, with `rows` rows to come. Where it goes is set here.
    pub unsafe fn wide_matrix(&mut self, mut m: WideMatrix, dest: usize, done: usize, rows: usize) {
        assert!(done + rows <= MAX_UNIT && m.terms <= WIDE_TERMS);
        let to = &mut self.columns[dest][done..];
        // What lies past the block are samples of the next one.
        let past: [i32; 8] = *to[rows..].first_chunk().unwrap();
        m.to = to.as_mut_ptr();
        // SAFETY: there is a `Fast` only when `usable` says so, and columns have room past their end.
        here::wide_matrix(&m, rows);
        self.columns[dest][done + rows..][..8].copy_from_slice(&past);
    }

    /// Give a column's samples, from row `done` on, to `to`: `here::wide_output`.
    pub fn wide_output(&self, c: usize, to: &mut [i32], done: usize, shift: i32) -> u32 {
        // SAFETY: as above.
        unsafe { here::wide_output(&self.columns[c][done..], to, shift) }
    }
}

/// How many residuals can go from one refill to the next, by the most bits each may take. A
/// refill leaves 56 at least, which must last until the next one and hold the nine that are looked
/// at before it. 0 when that isn't so even for one: those are looked at after it.
#[cfg_attr(target_arch = "arm", allow(dead_code))]
pub fn group(most: &[usize], bypass: usize) -> usize {
    // What there are versions of the loops for, by the number of channels.
    const GROUPS: [&[usize]; 8] = [&[1], &[2, 1], &[3, 1], &[2, 1], &[2, 1], &[3, 2, 1], &[2, 1], &[2, 1]];
    let fits = |group: usize| {
        most.chunks(group).enumerate().all(|(i, some)| {
            let (first, last) = (i == 0, (i + 1) * group >= most.len());
            some.iter().sum::<usize>() + if first { bypass } else { 0 } + if last { bypass } else { 0 } + 9 <= 56
        })
    };
    GROUPS[most.len() - 1].iter().copied().find(|g| fits(*g)).unwrap_or(0)
}

/// Put `dithered` in a column. By itself, so that it doesn't weigh on the matrices' loop.
#[cfg(not(target_arch = "aarch64"))]
#[inline(never)]
pub fn fill(column: &mut [i32], dither: &Dither, step: usize, done: usize, unit: usize) {
    for (to, v) in column.iter_mut().zip(dithered(dither, step, done, unit)) {
        *to = v;
    }
}

/// Put `dithered` in a column. By itself, so that it doesn't weigh on the matrices' loop.
#[cfg(target_arch = "aarch64")]
pub use here::fill;

/// The matrices, one after the other, each on all rows from `done` on. `dither` has the second kind
/// of noise for a unit of `unit` rows.
///
/// # Safety
/// `here::usable()`, and the rows within a unit.
#[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
unsafe fn rematrix(s: &mut Substream, fast: &mut Fast, done: usize, rows: usize, unit: usize, dither: &mut Dither) {
    if s.second {
        s.draw(unit, dither);
    } else if s.noisy {
        let mut noise = [0; MAX_UNIT + 16];
        s.make_noise(rows, &mut noise);
        let [one, two] = &mut fast.columns[s.last + 1..s.last + 3] else { return };
        for ((one, two), v) in one[done..done + rows].iter_mut().zip(&mut two[done..done + rows]).zip(&noise) {
            *one = (*v as i32 >> 8) << s.noise_shift;
            *two = (*v as i8 as i32) << s.noise_shift;
        }
    } else {
        s.quiet += rows;
    }
    for (n, m) in s.matrices[..s.matrix_count].iter().enumerate() {
        if m.dithered {
            fill(&mut fast.columns[s.last + 1][done..done + rows], dither, s.matrix_count - n, done, unit);
        }
        let column = |c: usize| fast.columns[c][done..].as_ptr();
        let from: [*const i32; TERMS] = std::array::from_fn(|i| column(m.from[i] as usize));
        let bits = fast.bypassed.as_ptr();
        let to = &mut fast.columns[m.dest][done..];
        // What lies past the block may be samples of the next one already.
        let past: [i32; 8] = *to[rows..].first_chunk().unwrap();
        let mask = -1 << s.quantiser[m.dest];
        here::matrix(m, &from, to.as_mut_ptr(), rows, mask, bits);
        to[rows..rows + 8].copy_from_slice(&past);
    }
}

/// `Substream::deliver`, from columns, for `channels` channels. Says whether all is in range.
///
/// # Safety
/// As for `rematrix`, and room for `SPARE` samples past the block in `out`.
unsafe fn deliver(s: &mut Substream, fast: &Fast, done: usize, rows: usize, out: *mut i32, channels: usize, slots: &[usize; MAX_CHANNELS]) -> bool {
    // A channel that no substream has is silent.
    static SILENCE: [i32; COLUMN] = [0; COLUMN];
    let mut from = [(SILENCE.as_ptr(), 0); MAX_CHANNELS];
    for c in 0..=s.last {
        from[slots[s.places[c]]] = (fast.columns[c][done..].as_ptr(), s.output_shift[c]);
    }
    let mut folds = [0; MAX_CHANNELS];
    let good = match channels {
        1 => here::output::<1>(&from, rows, out, &mut folds),
        2 => here::output::<2>(&from, rows, out, &mut folds),
        3 => here::output::<3>(&from, rows, out, &mut folds),
        4 => here::output::<4>(&from, rows, out, &mut folds),
        5 => here::output::<5>(&from, rows, out, &mut folds),
        6 => here::output::<6>(&from, rows, out, &mut folds),
        7 => here::output::<7>(&from, rows, out, &mut folds),
        _ => here::output::<8>(&from, rows, out, &mut folds),
    };
    for c in 0..=s.last {
        s.check ^= (folds[slots[s.places[c]]] & 0xff_ffff) << c;
    }
    good
}

/// Read a block of `rows` rows, the ones from `done` on of its unit, into the columns. `which`
/// substream it is only matters for where its past is kept.
pub fn read(s: &mut Substream, which: usize, fast: &mut Fast, bits: &mut Bits, done: usize, rows: usize) -> Result<()> {
    assert!(here::usable() && rows >= 8 && done + rows <= MAX_UNIT && bits.at() / 8 <= UNIT_BYTES);
    if s.quantiser[s.min..=s.max].iter().zip(&s.channels[s.min..=s.max]).any(|(q, c)| *q > c.lsbs) {
        return Err(Error::Damaged("a residual's size"));
    }
    if s.min > s.max {
        // Nothing but bits that go past the matrices.
        for to in &mut fast.bypassed[..rows] {
            *to = bits.get(s.bypass) as i32;
        }
    } else {
        // SAFETY: `usable` was asked, a block reads less than `SLACK` past where it begins, and rows
        // and channels are within what the arrays hold.
        unsafe { here::read_and_predict(Part::of(s), which, fast, bits, done, rows) };
    }
    Ok(())
}

/// The channels a substream has of its own, and what else `here::read_and_predict` wants to know.
pub struct Part<'a> {
    pub channels: &'a mut [Channel],
    pub quantiser: &'a [u32],
    /// The first one's column.
    pub min: usize,
    /// Bypassed bits at the start of a row, 32 at most.
    pub bypass: u32,
    /// Some of this isn't as it was for the last block.
    pub changed: bool,
    /// Nothing came before.
    pub fresh: bool,
}

impl Part<'_> {
    #[inline(always)]
    fn of(s: &mut Substream) -> Part<'_> {
        Part {
            channels: &mut s.channels[s.min..=s.max],
            quantiser: &s.quantiser[s.min..=s.max],
            min: s.min,
            bypass: s.bypass,
            changed: std::mem::take(&mut s.changed),
            fresh: std::mem::take(&mut s.fresh),
        }
    }
}

/// `read` for the substream of Atmos. False when the loops can't take it: then nothing was read.
pub fn read_wide(part: Part, fast: &mut Fast, bits: &mut Bits, done: usize, rows: usize) -> Result<bool> {
    let n = part.channels.len();
    if n == 0 || n > CHANNELS || part.bypass > BYPASSED {
        return Ok(false);
    }
    if part.quantiser.iter().zip(&*part.channels).any(|(q, c)| *q > c.lsbs) {
        return Err(Error::Damaged("a residual's size"));
    }
    // A row's first residual is read without a refill after the bypassed bits.
    let first = part.channels[0].lsbs - part.quantiser[0] + 9;
    if part.bypass + first > 56 {
        return Ok(false);
    }
    assert!(here::usable() && rows >= 8 && done + rows <= MAX_UNIT && bits.at() / 8 <= UNIT_BYTES && part.min + n <= ROW);
    // SAFETY: as in `read`.
    unsafe { here::read_and_predict(part, MAX_SUBSTREAMS, fast, bits, done, rows) };
    Ok(true)
}

/// Bring the past of Atmos's channels from where the loops keep it, or `back` there.
pub fn move_past(channels: &mut [Channel], fast: &mut Fast, back: bool) {
    here::move_past(channels, &mut fast.past[MAX_SUBSTREAMS], back);
}

/// Terms of one of Atmos's matrices at most: all channels and the noise.
pub const WIDE_TERMS: usize = ROW + 1;

/// One of Atmos's matrices.
pub struct WideMatrix {
    pub from: [*const i32; WIDE_TERMS],
    pub coeffs: [i32; WIDE_TERMS],
    /// How much they change over the access unit.
    pub deltas: [i32; WIDE_TERMS],
    pub terms: usize,
    pub moving: bool,
    pub to: *mut i32,
    pub mask: i32,
    /// Its bypassed bits: where, how far up and how many.
    pub bypassed: *const i32,
    pub bit: u32,
    pub bits: i32,
    /// The part of the change that is due at the first row, and what every row adds.
    pub part: i64,
    pub step: i64,
}

/// Apply the matrices to a block that was read and give it to `out`, which has room for the unit
/// and `SPARE` samples more.
#[allow(clippy::too_many_arguments)]
pub fn finish(
    s: &mut Substream,
    fast: &mut Fast,
    done: usize,
    rows: usize,
    out: &mut [i32],
    channels: usize,
    slots: &[usize; MAX_CHANNELS],
    dither: &mut Dither,
) -> Result<()> {
    let unit = (out.len() - SPARE) / channels;
    assert!(out.len() >= (done + rows) * channels + SPARE && s.last < channels && channels <= MAX_CHANNELS && here::usable() && rows >= 8);
    // SAFETY: as above; `deliver` writes whole vectors, eight rows at a time, which `SPARE` is for.
    let good = unsafe {
        rematrix(s, fast, done, rows, unit, dither);
        deliver(s, fast, done, rows, out[done * channels..].as_mut_ptr(), channels, slots)
    };
    if !good {
        return Err(Error::Damaged("samples out of range"));
    }
    Ok(())
}

/// x to the power `n` modulo the polynomial of MLP's checksum.
pub const fn power(n: u32) -> i64 {
    let (mut v, mut i) = (1u32, 0);
    while i < n {
        v <<= 1;
        if v & 0x100 != 0 {
            v ^= 0x163;
        }
        i += 1;
    }
    v as i64
}
