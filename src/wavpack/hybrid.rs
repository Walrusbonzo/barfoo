//! Hybrid mode from WavPack 5.9.0: entropy_utils.c, read_words.c, write_words.c, unpack.c and pack.c.
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
//!
//! The .wv file holds the samples as closely as its bitrate allows. The .wvc file beside it, where
//! there is one, holds what is missing from them, and both together are lossless.
use super::{
    encode::{field, general, header, limit, split, Format, Stream, SAFE},
    predict::{apply, Pass, TRAINING},
    shaping::Profile,
    short,
    words::{exp, exp_part, log, sample, select, step, Entropy, Put, Words, Writer},
    FALSE_STEREO, FIRST, HYBRID, INT32, JOINT, MONO,
};
use anyhow::{ensure, Result};

type Frame = [i32; 2];

/// The flags that only hybrid blocks have.
pub(super) const SHAPED: u32 = 0x40;
pub(super) const BY_LEVEL: u32 = 0x200;
pub(super) const BALANCED: u32 = 0x400;
pub(super) const NEW_SHAPING: u32 = 0x2000_0000;

/// A channel's part of `Rate`. The channels' levels must not be neighbours in memory: the compiler
/// would load both at once just after each was stored, which processors are slow at.
#[derive(Clone, Copy, Default)]
struct Level {
    /// The residuals' average size, as a logarithm times 256.
    slow: u32,
    limit: u32,
}

/// How far off a sample may be, which goes by how loud the residuals are.
#[derive(Clone, Default)]
pub(super) struct Rate {
    /// The bitrate in the upper 16 bits, and what is added to it with each frame.
    pub at: [u32; 2],
    delta: [u32; 2],
    channels: [Level; 2],
    pub by_level: bool,
    pub balanced: bool,
}
impl Rate {
    pub fn read(n: usize, flags: u32, mut field: &[u8]) -> Result<Self> {
        let mut r = Self { by_level: flags & BY_LEVEL != 0, balanced: flags & BALANCED != 0, ..Self::default() };
        if r.by_level {
            for c in &mut r.channels[..n] {
                c.slow = exp(short(&mut field)? as i32) as u32;
            }
        }
        for at in &mut r.at[..n] {
            *at = (short(&mut field)? as u32) << 16;
        }
        if !field.is_empty() {
            for delta in &mut r.delta[..n] {
                *delta = sample(&mut field)? as u32;
            }
        }
        ensure!(field.is_empty(), "invalid WavPack hybrid profile");
        Ok(r)
    }
    /// Counts a sample of size `x`.
    #[inline(always)]
    pub fn heard(&mut self, c: usize, x: u32) {
        let slow = self.channels[c].slow;
        self.channels[c].slow = slow.wrapping_sub(slow.wrapping_add(128) >> 8).wrapping_add(log(x));
    }
    /// Counts one that is 0 in a run of those.
    #[inline(always)]
    pub fn quiet(&mut self, c: usize) {
        let slow = self.channels[c].slow;
        self.channels[c].slow = slow.wrapping_sub(slow.wrapping_add(128) >> 8);
    }
    /// Whether this is what encoders make of it: limits by the level, and a bitrate that stays.
    fn usual(&self, n: usize) -> bool {
        self.by_level && self.balanced == (n == 2) && self.delta == [0; 2]
    }
    /// For assembly, which only does the usual kind: the bitrates, the second channel's first, and the
    /// levels.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
    pub fn usual_parts(&self) -> ([i32; 2], [u32; 2]) {
        ([self.at[1], self.at[0]].map(|at| (at >> 16) as i32), self.channels.map(|c| c.slow))
    }
    /// The levels again, and the second channel's limit in case its sample is still to come.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
    pub fn set_usual(&mut self, slow: [u32; 2], limit: u32) {
        for (c, slow) in self.channels.iter_mut().zip(slow) {
            c.slow = slow;
        }
        self.channels[1].limit = limit;
    }
    /// The next frame's limits. With `USUAL` it is known to be so.
    #[inline(always)]
    pub fn frame<const N: usize, const USUAL: bool>(&mut self) {
        if !USUAL {
            for c in 0..N {
                self.at[c] = self.at[c].wrapping_add(self.delta[c]);
            }
        }
        let bits = |c: usize| (self.at[c] >> 16) as i32;
        let (mut one, mut two) = (bits(0), bits(1));
        if !USUAL && !self.by_level {
            self.channels[0].limit = exp(one) as u32;
            self.channels[1].limit = exp(two) as u32;
            return;
        }
        let level = |c: usize| (self.channels[c].slow.wrapping_add(128) >> 8) as i32;
        let (first, second) = (level(0), level(1));
        if N == 2 && (USUAL || self.balanced) {
            // The louder channel gets more of the bits, but not more than there are.
            let more = (second - first + two + 1) >> 1;
            let all = one;
            one = all - more.clamp(-all, all);
            two = 2 * all - one;
        }
        self.channels[0].limit = Self::size(first - one + 0x100);
        if N == 2 {
            self.channels[1].limit = Self::size(second - two + 0x100);
        }
    }
    /// `exp`, but 0 for whatever is less.
    #[inline(always)]
    fn size(log: i32) -> u32 {
        let n = log as u32;
        select(log > 0, (exp_part(n) << (n >> 8 & 63) >> 9) as u32, 0)
    }
    #[inline(always)]
    pub fn limit(&self, c: usize) -> u32 {
        self.channels[c].limit
    }
}

/// The filter that moves the noise up or down in frequency: each sample gets the error of the one
/// before, times a weight.
#[derive(Clone, Default)]
pub(super) struct Shape {
    pub error: [i32; 2],
    /// The weight in the upper 16 bits, and what is added to it with each frame.
    pub at: [i32; 2],
    pub delta: [i32; 2],
}
impl Shape {
    pub fn read(n: usize, mut field: &[u8], error: [i32; 2]) -> Result<Self> {
        let mut s = Self { error, ..Self::default() };
        if field.len() == 2 {
            s.at = [field[0], field[1]].map(|w| super::predict::weight(w) << 16);
            return Ok(s);
        }
        for c in 0..n {
            s.error[c] = sample(&mut field)?;
            s.at[c] = sample(&mut field)?;
        }
        if !field.is_empty() {
            for delta in &mut s.delta[..n] {
                *delta = sample(&mut field)?;
            }
        }
        ensure!(field.is_empty(), "invalid WavPack noise shaping");
        Ok(s)
    }
    /// The next frame's weight for a channel.
    #[inline(always)]
    pub fn weight(&mut self, c: usize) -> i32 {
        self.at[c] = self.at[c].wrapping_add(self.delta[c]);
        self.at[c] >> 16
    }
    /// Takes the noise's filter off `exact` samples, whose lossy ones are in `frames`.
    fn undo<const N: usize, const NEW: bool>(&mut self, frames: &[Frame], exact: &mut [Frame]) {
        #[cfg(target_arch = "x86_64")]
        if N == 2 && NEW && super::x86::avx2() {
            // SAFETY: the processor has AVX2.
            return unsafe { super::x86::unshape(self, frames, exact) };
        }
        let mut s = self.clone();
        for (v, x) in frames.iter().zip(exact) {
            // Written out for each channel, as in `Reader::next`.
            macro_rules! channel {
                ($c:literal) => {
                    let weight = s.weight($c);
                    let (moved, whole) = Self::moved(weight, s.error[$c], NEW);
                    s.error[$c] = (if whole { moved } else { 0 }).wrapping_sub(x[$c].wrapping_sub(v[$c]));
                    x[$c] = x[$c].wrapping_sub(moved);
                };
            }
            channel!(0);
            if N == 2 {
                channel!(1);
            }
        }
        *self = s;
    }
    /// Adds that to a sample of channel `c`. Its error is then complete with what a decoder will have
    /// added to it. `weight`: where it isn't a straight line.
    #[inline(always)]
    pub fn add(&mut self, c: usize, weight: Option<i32>, v: i32) -> i32 {
        let weight = weight.unwrap_or_else(|| self.weight(c));
        let (moved, whole) = Self::moved(weight, self.error[c], true);
        let x = v.wrapping_add(moved);
        self.error[c] = (select(whole, v as u32, x as u32) as i32).wrapping_neg();
        x
    }
    /// What the last error adds to a sample, and whether it is itself a part of this one's error.
    #[inline(always)]
    pub fn moved(weight: i32, error: i32, new: bool) -> (i32, bool) {
        let x = apply(weight, error).wrapping_neg();
        let whole = new & (weight < 0);
        // Then always a little less, so that it dies away.
        (x - if whole & (x == error) { x.signum() } else { 0 }, whole)
    }
}

/// The correction file's part of a block.
pub(super) struct Rest<'a> {
    /// None when nothing had to be corrected.
    pub words: Option<Words<'a>>,
    pub shape: Shape,
}

impl Words<'_> {
    /// The next frames' residuals of a hybrid block, and with `rest` what is to be added to each.
    pub fn read_hybrid<const N: usize>(&mut self, rate: &mut Rate, rest: Option<&mut Words>, frames: &mut [Frame], missing: &mut [Frame]) -> Result<()> {
        #[cfg(target_arch = "x86_64")]
        if super::x86::avx2() {
            #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
            unsafe fn compiled<const N: usize, const REST: bool>(w: &mut Words, rate: &mut Rate, rest: &mut Words, frames: &mut [Frame], missing: &mut [Frame]) -> Result<()> {
                w.read_hybrid_kind::<N, REST, true>(rate, rest, frames, missing)
            }
            // SAFETY: the processor has what it is compiled for.
            return unsafe {
                match rest {
                    Some(rest) => compiled::<N, true>(self, rate, rest, frames, missing),
                    None => compiled::<N, false>(self, rate, &mut Self::none(), frames, missing),
                }
            };
        }
        #[cfg(target_arch = "aarch64")]
        let fast = super::arm::neon();
        #[cfg(target_arch = "arm")]
        let fast = super::arm32::usable();
        #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
        if fast {
            return match rest {
                Some(rest) => self.read_hybrid_kind::<N, true, true>(rate, rest, frames, missing),
                None => self.read_hybrid_kind::<N, false, true>(rate, &mut Self::none(), frames, missing),
            };
        }
        match rest {
            Some(rest) => self.read_hybrid_kind::<N, true, false>(rate, rest, frames, missing),
            None => self.read_hybrid_kind::<N, false, false>(rate, &mut Self::none(), frames, missing),
        }
    }
    #[inline(always)]
    fn read_hybrid_kind<const N: usize, const REST: bool, const FAST: bool>(&mut self, rate: &mut Rate, rest: &mut Words, frames: &mut [Frame], missing: &mut [Frame]) -> Result<()> {
        if rate.usual(N) {
            self.read_hybrid_any::<N, REST, true, FAST>(rate, rest, frames, missing)
        } else {
            self.read_hybrid_any::<N, REST, false, false>(rate, rest, frames, missing)
        }
    }
    #[inline(always)]
    fn read_hybrid_any<const N: usize, const REST: bool, const USUAL: bool, const FAST: bool>(&mut self, rate: &mut Rate, rest: &mut Words, frames: &mut [Frame], missing: &mut [Frame]) -> Result<()> {
        // Everything in local variables, which the compiler can keep in registers.
        let (idle, up) = match self.held {
            None => (0, 0),
            Some(b) => (1 - b, b),
        };
        let mut r = Reader { w: Words { bytes: self.bytes, ..*self }, more: Words { bytes: rest.bytes, ..*rest }, rate: rate.clone(), idle, up };
        let (mut frames, mut missing) = (frames, missing);
        // How many samples of the next frame are there already.
        let mut have = 0;
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
        while USUAL && FAST && !frames.is_empty() {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: `FAST` is only for processors that have what it needs.
            let (done, samples) = unsafe { super::x86::hybrid_frames::<N, REST>(&mut r, frames, missing) };
            #[cfg(target_arch = "aarch64")]
            let (done, samples) = super::arm::hybrid_frames::<N, REST>(&mut r, frames, missing);
            #[cfg(target_arch = "arm")]
            let (done, samples) = super::arm32::words::hybrid_frames::<N, REST>(&mut r, frames, missing);
            (frames, missing) = (&mut frames[done..], &mut missing[done..]);
            // Whatever stopped it, and a few frames more so as not to come back for each.
            let few = frames.len().min(8);
            let (now, later) = frames.split_at_mut(few);
            let (now_missing, later_missing) = missing.split_at_mut(few);
            have = samples;
            for (frame, missing) in now.iter_mut().zip(now_missing) {
                if std::mem::take(&mut have) == 0 {
                    (frame[0], missing[0]) = r.next::<0, N, REST, USUAL>()?;
                }
                if N == 2 {
                    (frame[1], missing[1]) = r.next::<1, N, REST, USUAL>()?;
                }
            }
            (frames, missing) = (later, later_missing);
        }
        let _ = have;
        for (frame, missing) in frames.iter_mut().zip(missing) {
            (frame[0], missing[0]) = r.next::<0, N, REST, USUAL>()?;
            if N == 2 {
                (frame[1], missing[1]) = r.next::<1, N, REST, USUAL>()?;
            }
        }
        r.w.held = (r.idle | r.up != 0).then_some(r.up);
        *self = r.w;
        *rate = r.rate;
        if REST {
            *rest = r.more;
            rest.check()?;
        }
        self.check()
    }
    /// An empty bitstream.
    fn none() -> Self {
        Words { bytes: &[0; super::words::SLACK], at: 0, cache: 0, left: 0, medians: Default::default(), held: None, zeros: 0 }
    }
    /// A value from 0 to `max`, of which the lower ones may take a bit less.
    #[inline(always)]
    fn value(&mut self, max: u32) -> u32 {
        let short = 31 - (max | 1).leading_zeros();
        let x = self.cache as u32 & ((1 << short) - 1);
        let extra = (2u32 << short).wrapping_sub(max + 1);
        let long = (x >= extra) as u32;
        let next = (self.cache >> short) as u32 & 1;
        self.consume(short + long);
        select(long != 0, (2 * x + next).wrapping_sub(extra), x)
    }
}

/// Where the reading of a hybrid block is.
pub(super) struct Reader<'a, 'b> {
    pub w: Words<'a>,
    /// The correction file's.
    pub more: Words<'b>,
    pub rate: Rate,
    /// As in `Words::read_any`: the next sample is of class 0, or its class is one higher.
    pub idle: u32,
    pub up: u32,
}
impl Reader<'_, '_> {
    /// The next sample, of channel `C`, and what is missing from it. The channels each have code of
    /// their own: with a number that isn't constant nothing here would stay in registers.
    #[inline(always)]
    fn next<const C: usize, const N: usize, const REST: bool, const USUAL: bool>(&mut self) -> Result<(i32, i32)> {
        const MOST: u32 = 0x7fff_ffff;
        let Self { w, more, rate, idle, up } = self;
        if w.medians[0][0] < 2 && w.medians[1][0] < 2 && *idle | *up == 0 && w.silent()? {
            rate.quiet(C);
            return Ok((0, 0));
        }
        w.refill();
        let ones = (!w.cache).trailing_zeros();
        let read = idle.wrapping_sub(1);
        let mut count = ((ones >> 1) + *up) & read;
        if ones >= 16 && *idle == 0 {
            ensure!(ones == 16, "invalid WavPack unary code");
            w.consume(17);
            let ones = w.run()?.wrapping_add(16);
            w.refill();
            count = (ones >> 1).wrapping_add(*up);
            *up = ones & 1;
            *idle = 1 - *up;
        } else {
            w.consume((ones + 1) & read);
            *up = ones & read & 1;
            *idle = !ones & read & 1;
        }
        if C == 0 {
            rate.frame::<N, USUAL>();
        }
        let (low, max) = step(&mut w.medians[C], count);
        let mut low = low & MOST;
        // What it can still be more than `low`.
        let mut room = (low.wrapping_add(max) & MOST).max(low) - low;
        let limit = rate.limit(C);
        let x = if limit == 0 {
            low + w.value(room)
        } else {
            // Each bit says which half it is in, until that is close enough. How often can be
            // guessed, unlike the bits.
            let mut bits = w.cache;
            let mut used = 0;
            while room > limit {
                let bit = bits as u32 & 1;
                low += bit.wrapping_neg() & ((room + 1) >> 1);
                room = (room + bit - 1) >> 1;
                bits >>= 1;
                used += 1;
            }
            w.consume(used);
            low + ((room + 1) >> 1)
        };
        let sign = (w.cache as i32 & 1).wrapping_neg();
        w.consume(1);
        let mut off = 0;
        if REST && limit != 0 {
            more.refill();
            off = (low + more.value(room)).wrapping_sub(x) as i32;
        }
        if USUAL || rate.by_level {
            rate.heard(C, x);
        }
        Ok((x as i32 ^ sign, (off ^ sign) - sign))
    }
}

/// A hybrid block's samples, before any shift, and their checksum.
pub(super) fn unpack<const N: usize>(
    words: &mut Words,
    rate: &mut Rate,
    mut rest: Option<Rest>,
    passes: &mut [Pass],
    flags: u32,
    frames: usize,
    out: &mut [i32],
    stride: usize,
) -> Result<u32> {
    let joint = |v: &mut [i32; 2]| {
        if flags & JOINT != 0 && N == 2 {
            v[1] = v[1].wrapping_sub(v[0] >> 1);
            v[0] = v[0].wrapping_add(v[1]);
        }
    };
    // One channel then predicts the other from its exact samples, which the .wv doesn't have.
    let apart = flags & super::CROSS != 0 && passes.iter().any(|p| p.term() < 0);
    let mut crc = u32::MAX;
    // A whole number of times eight frames, so that the delay ring starts each batch in order.
    const BATCH: usize = 2048;
    let mut buffer = [[0; 2]; BATCH];
    let mut missing = [[0; 2]; BATCH];
    for start in (0..frames).step_by(BATCH) {
        let len = BATCH.min(frames - start);
        let (batch, exact) = (&mut buffer[..len], &mut missing[..len]);
        if let Some(Rest { words: None, .. }) = rest {
            // Nothing is missing, and nothing says so below.
            exact.fill([0; 2]);
        }
        words.read_hybrid::<N>(rate, rest.as_mut().and_then(|r| r.words.as_mut()), batch, exact)?;
        let add = |batch: &[[i32; 2]], exact: &mut [[i32; 2]]| {
            for (x, v) in exact.iter_mut().zip(batch) {
                *x = [x[0].wrapping_add(v[0]), x[1].wrapping_add(v[1])];
            }
        };
        if rest.is_some() && apart {
            add(batch, exact);
            for p in passes.iter_mut() {
                p.both::<N>(batch, exact);
            }
        } else {
            Pass::chain::<false>(passes, batch, N, None);
            if rest.is_some() {
                add(batch, exact);
            }
        }
        batch.iter_mut().for_each(joint);
        if let Some(rest) = &mut rest {
            exact.iter_mut().for_each(joint);
            if flags & SHAPED != 0 {
                if flags & NEW_SHAPING != 0 {
                    rest.shape.undo::<N, true>(batch, exact);
                } else {
                    rest.shape.undo::<N, false>(batch, exact);
                }
            }
        }
        let done: &[[i32; 2]] = if rest.is_some() { exact } else { batch };
        crc = super::sum_frames::<N>(crc, done);
        for (out, x) in out[start * stride..].chunks_mut(stride).zip(done) {
            out[..N].copy_from_slice(&x[..N]);
        }
    }
    Ok(crc)
}

/// Turns a lossy block's samples of `n` channels into left-justified ones. They can be a little
/// larger than the format allows, and are clipped.
pub(super) fn finish(samples: &mut [i32], n: usize, stride: usize, storage: u32, mut shift: u32, info: [u32; 4]) {
    let [sent, zeros, ones, dups] = info;
    let low = 32 - 8 * storage;
    let mut fill = [zeros, ones, dups];
    if sent != 0 {
        // The bits below 24 aren't there.
        shift += info.iter().sum::<u32>();
        fill = [0; 3];
    } else if storage == 4 {
        // Clipped before the low bits are made up, where that is possible.
        if let Some(some) = fill.iter_mut().find(|f| **f != 0) {
            let moved = (*some).min(8u32.saturating_sub(shift));
            *some -= moved;
            shift += moved;
        }
    }
    shift &= 31;
    let most = i32::MAX >> low >> shift;
    if fill == [0; 3] && n == stride {
        for v in samples {
            *v = (*v).max(!most).min(most) << (low + shift);
        }
        return;
    }
    for frame in samples.chunks_mut(stride) {
        for v in &mut frame[..n] {
            let mut x = *v;
            if fill[0] != 0 {
                x <<= fill[0];
            } else if fill[1] != 0 {
                x = !(!x << fill[1]);
            } else if fill[2] != 0 {
                let bit = x & 1;
                x = (x.wrapping_add(bit) << fill[2]).wrapping_sub(bit);
            }
            *v = x.clamp(!most, most) << (low + shift);
        }
    }
}

// ---- Encoding ----

impl Rate {
    /// For encoding a block of `n` channels at `bits` 256ths of a bit a sample. `twice`: both
    /// channels are the same, and the one has the bits of two.
    fn new(n: usize, bits: u32, joint: bool, twice: bool) -> Self {
        let bits = if twice { bits as i32 * 2 - 512 } else { bits as i32 };
        let at = [(bits - 568).max(0) as u32, if n == 2 && joint { 256 } else { 0 }];
        Self { at: at.map(|x| x << 16), by_level: true, balanced: n == 2, ..Self::default() }
    }
    /// The level that the residuals of a block begin at, seen from its end.
    fn scan(&mut self, residuals: &[Frame], n: usize) {
        self.channels = Default::default();
        for _ in 0..2048usize.div_ceil(residuals.len()) {
            if n == 1 { scan_levels_1(self, residuals) } else { scan_levels_2(self, residuals) }
        }
    }
    /// As the file has it, which is rounded here too.
    fn metadata(&mut self, n: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for Level { slow, .. } in &mut self.channels[..n] {
            let code = log(*slow);
            *slow = exp(code as i32) as u32;
            data.extend_from_slice(&(code as u16).to_le_bytes());
        }
        for at in &self.at[..n] {
            data.extend_from_slice(&((at >> 16) as u16).to_le_bytes());
        }
        data
    }
}
compiled! {
    fn scan_levels_1(rate: &mut Rate, residuals: &[Frame]) as scan_levels::<1>
}
compiled! {
    fn scan_levels_2(rate: &mut Rate, residuals: &[Frame]) as scan_levels::<2>
}
#[inline(always)]
fn scan_levels<const N: usize>(rate: &mut Rate, residuals: &[Frame]) {
    let mut r = rate.clone();
    for frame in residuals.iter().rev() {
        r.heard(0, frame[0].unsigned_abs());
        if N == 2 {
            r.heard(1, frame[1].unsigned_abs());
        }
    }
    *rate = r;
}
impl Shape {
    fn metadata(&mut self, n: usize) -> Vec<u8> {
        let mut data = Vec::new();
        let mut write = |x: &mut i32| {
            let code = super::predict::signed(*x);
            *x = exp(code);
            data.extend_from_slice(&(code as i16).to_le_bytes());
        };
        for c in 0..n {
            write(&mut self.error[c]);
            write(&mut self.at[c]);
        }
        if self.delta != [0; 2] {
            self.delta[..n].iter_mut().for_each(write);
        }
        data
    }
}

/// A sample as closely as its limit allows, and the code for that.
struct Near {
    count: u32,
    /// What it comes out as, without its sign, and what it can be.
    x: u32,
    low: u32,
    high: u32,
    code: u32,
    len: u32,
}
/// A value from 0 to `max` as `Words::value` reads it, and its length.
#[inline(always)]
fn value(code: u32, max: u32) -> (u32, u32) {
    let short = 31 - (max | 1).leading_zeros();
    let extra = (2u32 << short).wrapping_sub(max + 1);
    let far = code.wrapping_add(extra);
    let long = code >= extra;
    (select(long, far >> 1 | (far & 1) << short, code), short + long as u32)
}

#[derive(Clone, Default)]
pub(super) struct Coder {
    pub medians: [[u32; 3]; 2],
    pub rate: Rate,
}
impl Coder {
    #[inline(always)]
    fn near<const N: usize>(&mut self, c: usize, v: i32) -> Near {
        let v = (v ^ (v >> 31)) as u32;
        if c == 0 {
            self.rate.frame::<N, true>();
        }
        let count = super::words::class(&self.medians[c], v);
        let (mut low, max) = step(&mut self.medians[c], count);
        let mut high = low + max;
        let limit = self.rate.limit(c);
        let near = if limit == 0 {
            let (code, len) = value(v - low, max);
            Near { count, x: v, low, high, code, len }
        } else {
            let (mut code, mut len) = (0, 0);
            let mut x = (high + low + 1) >> 1;
            while high - low > limit {
                if v < x {
                    high = x - 1;
                } else {
                    low = x;
                    code |= 1 << len;
                }
                len += 1;
                x = (high + low + 1) >> 1;
            }
            Near { count, x, low, high, code, len }
        };
        self.rate.heard(c, near.x);
        near
    }
}

/// Vectors for `Bank`: some pairs of samples, both channels of one predictor after another.
///
/// # Safety
/// For all of them: the processor must have what they are made with.
pub(super) trait Lanes: Copy {
    const PAIRS: usize;
    /// `PAIRS` pairs.
    unsafe fn load(p: *const i32) -> Self;
    unsafe fn store(self, p: *mut i32);
    /// The same pair everywhere.
    unsafe fn pairs(a: i32, b: i32) -> Self;
    unsafe fn first(self) -> (i32, i32);
    unsafe fn add(self, o: Self) -> Self;
    unsafe fn sub(self, o: Self) -> Self;
    unsafe fn and(self, o: Self) -> Self;
    unsafe fn or(self, o: Self) -> Self;
    /// Half of it where the mask is set.
    unsafe fn halve(self, mask: Self) -> Self;
    /// The two channels exchanged where the mask was set that `swapper` was given.
    unsafe fn swap(self, swapper: Self) -> Self;
    unsafe fn swapper(self) -> Self {
        self
    }
    /// `predict::apply` with a weight under 2^20.
    unsafe fn apply(self, weight: Self) -> Self;
    /// `self` with the sign of `a * b`, or 0 where either is 0.
    unsafe fn signed(self, a: Self, b: Self) -> Self;
    unsafe fn clamp(self, most: Self) -> Self;
    /// Each pair and all after it added up, `after` being that for the vector after this one.
    unsafe fn sums(self, after: Self) -> Self;
    /// All pairs added up, as the first one.
    unsafe fn total(self) -> Self;
}

/// One pair, for any processor.
#[derive(Clone, Copy)]
struct Pair([i32; 2]);
impl Pair {
    #[inline(always)]
    fn with(self, o: Self, f: impl Fn(i32, i32) -> i32) -> Self {
        Self([f(self.0[0], o.0[0]), f(self.0[1], o.0[1])])
    }
}
impl Lanes for Pair {
    const PAIRS: usize = 1;
    #[inline(always)]
    unsafe fn load(p: *const i32) -> Self {
        Self(p.cast::<[i32; 2]>().read())
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut i32) {
        p.cast::<[i32; 2]>().write(self.0)
    }
    #[inline(always)]
    unsafe fn pairs(a: i32, b: i32) -> Self {
        Self([a, b])
    }
    #[inline(always)]
    unsafe fn first(self) -> (i32, i32) {
        (self.0[0], self.0[1])
    }
    #[inline(always)]
    unsafe fn add(self, o: Self) -> Self {
        self.with(o, i32::wrapping_add)
    }
    #[inline(always)]
    unsafe fn sub(self, o: Self) -> Self {
        self.with(o, i32::wrapping_sub)
    }
    #[inline(always)]
    unsafe fn and(self, o: Self) -> Self {
        self.with(o, |a, b| a & b)
    }
    #[inline(always)]
    unsafe fn or(self, o: Self) -> Self {
        self.with(o, |a, b| a | b)
    }
    #[inline(always)]
    unsafe fn halve(self, mask: Self) -> Self {
        self.with(mask, |a, m| a >> (m & 1))
    }
    #[inline(always)]
    unsafe fn swap(self, mask: Self) -> Self {
        // A predictor does it for both channels or for none.
        let [a, b] = self.0;
        let x = (a ^ b) & mask.0[0];
        Self([a ^ x, b ^ x])
    }
    #[inline(always)]
    unsafe fn apply(self, weight: Self) -> Self {
        self.with(weight, |x, w| apply(w, x))
    }
    #[inline(always)]
    unsafe fn signed(self, a: Self, b: Self) -> Self {
        let one = |c: usize| {
            let sign = (a.0[c] ^ b.0[c]) >> 31;
            if (a.0[c] != 0) & (b.0[c] != 0) { (self.0[c] ^ sign) - sign } else { 0 }
        };
        Self([one(0), one(1)])
    }
    #[inline(always)]
    unsafe fn clamp(self, most: Self) -> Self {
        self.with(most, |w, m| w.min(m).max(-m))
    }
    #[inline(always)]
    unsafe fn sums(self, after: Self) -> Self {
        self.add(after)
    }
    #[inline(always)]
    unsafe fn total(self) -> Self {
        self
    }
}

/// The predictors of a block being encoded, side by side in `G` vectors. They only look at earlier
/// frames, so what all of them expect of a frame is known at once, and one after another is only
/// what they learn from it. With one channel the other lane of each pair stays 0.
pub(super) struct Bank<V, const G: usize> {
    pub delta: [V; G],
    /// The most a weight can be, up or down.
    pub most: [V; G],
    /// Which predictors begin with the last frame, and which of them take it from the other channel:
    /// see `Lanes::swapper`.
    pub near: [V; G],
    pub other: [V; G],
    /// Which add what it has risen by since the one before, and which only half of that.
    pub slope: [V; G],
    pub half: [V; G],
    /// Those that take a frame longer ago instead, and how long.
    pub delays: [([V; G], usize); 7],
    pub count: usize,
    /// The last eight frames, as each predictor was given them.
    pub rows: [[V; G]; 8],
}
/// What of it one frame needs from the one before: apart, so that it stays in registers.
pub(super) struct Moving<V, const G: usize> {
    pub weights: [V; G],
    pub last: [V; G],
    pub older: [V; G],
}
/// What the predictors make of a frame.
pub(super) struct Expected<V, const G: usize> {
    seen: [V; G],
    /// What each takes off, and that with all that is taken off after it.
    taken: [V; G],
    sums: [V; G],
}
/// The most predictors, and pairs in a vector.
const MOST_PASSES: usize = 16;
type Row = [i32; 2 * MOST_PASSES];

impl<V: Lanes, const G: usize> Bank<V, G> {
    /// For up to `G * V::PAIRS` predictors.
    #[inline(always)]
    pub(super) unsafe fn new(passes: &[Pass], n: usize) -> (Self, Moving<V, G>) {
        assert!(passes.len() <= G * V::PAIRS && G * V::PAIRS <= MOST_PASSES);
        let none: Row = [0; 2 * MOST_PASSES];
        let (mut weights, mut delta, mut most) = (none, none, [i32::MAX; 2 * MOST_PASSES]);
        let (mut near, mut other, mut slope, mut half) = (none, none, none, none);
        let mut delays = [(none, 0); 7];
        let mut count = 0;
        let mut rows = [none; 8];
        for (k, p) in passes.iter().enumerate() {
            for (c, lane) in (2 * k..2 * k + n).enumerate() {
                let term = p.term();
                (weights[lane], delta[lane]) = (p.weights()[c], p.delta());
                match term {
                    2..=8 => {
                        let which = delays[..count].iter().position(|d| d.1 == term as usize).unwrap_or(count);
                        count = count.max(which + 1);
                        (delays[which].0[lane], delays[which].1) = (-1, term as usize);
                    }
                    // Twice the last frame less the one before, and half of three times it less that: the
                    // same for samples of up to 29 bits, and here they have 24 at most.
                    17 => (near[lane], slope[lane]) = (-1, -1),
                    18 => (near[lane], slope[lane], half[lane]) = (-1, -1, -1),
                    1 => near[lane] = -1,
                    // -3: the only one of its kind that hybrid files are made with.
                    _ => (near[lane], other[lane], most[lane]) = (-1, -1, 1024),
                }
                for back in 1..=super::wave::reach(term) {
                    rows[8 - back][lane] = p.sample(c, 0, back);
                }
            }
        }
        let row = |r: &Row| -> [V; G] { std::array::from_fn(|g| V::load(r.as_ptr().add(2 * V::PAIRS * g))) };
        let bank = Self {
            delta: row(&delta), most: row(&most), near: row(&near), other: row(&other).map(|m| m.swapper()), slope: row(&slope), half: row(&half),
            delays: delays.map(|(d, back)| (row(&d), back)), count, rows: rows.map(|r| row(&r)),
        };
        (bank, Moving { weights: row(&weights), last: row(&rows[7]), older: row(&rows[6]) })
    }
    /// The predictors as they are after `frames`.
    #[inline(always)]
    pub(super) unsafe fn store(&self, moving: &Moving<V, G>, passes: &mut [Pass], n: usize, frames: usize) {
        let row = |v: &[V; G]| {
            let mut r: Row = [0; 2 * MOST_PASSES];
            v.iter().enumerate().for_each(|(g, v)| v.store(r.as_mut_ptr().add(2 * V::PAIRS * g)));
            r
        };
        let (weights, rows) = (row(&moving.weights), self.rows.each_ref().map(row));
        for (k, p) in passes.iter_mut().enumerate() {
            for (c, lane) in (2 * k..2 * k + n).enumerate() {
                p.set_weight(c, weights[lane]);
                for back in 1..=super::wave::reach(p.term()) {
                    p.set_sample(c, frames, back, rows[(frames + 8 - back) & 7][lane]);
                }
            }
        }
    }
    /// What the predictors expect of frame `i`, and that of them all together, as the first pair.
    #[inline(always)]
    pub(super) unsafe fn expect(&self, m: &Moving<V, G>, i: usize) -> (Expected<V, G>, V) {
        let none = V::pairs(0, 0);
        let mut e = Expected { seen: [none; G], taken: [none; G], sums: [none; G] };
        // First what has long been known: the frame before is what this one may have to wait for.
        for (which, back) in &self.delays[..self.count] {
            let row = &self.rows[(i + 8 - back) & 7];
            for g in 0..G {
                e.seen[g] = e.seen[g].or(row[g].and(which[g]));
            }
        }
        let mut whole = none;
        for g in 0..G {
            let rise = m.last[g].sub(m.older[g]).and(self.slope[g]).halve(self.half[g]);
            e.seen[g] = m.last[g].swap(self.other[g]).and(self.near[g]).add(rise).or(e.seen[g]);
            e.taken[g] = e.seen[g].apply(m.weights[g]);
            whole = if g == 0 { e.taken[g] } else { whole.add(e.taken[g]) };
        }
        let mut after = none;
        for g in (0..G).rev() {
            after = e.taken[g].sums(after);
            e.sums[g] = after;
        }
        (e, whole.total())
    }
    /// Once it is known what a decoder will have for frame `i`: `left` is that after all of the
    /// predictors, in every pair.
    #[inline(always)]
    pub(super) unsafe fn learn(&mut self, m: &mut Moving<V, G>, i: usize, left: V, e: &Expected<V, G>) {
        let row = &mut self.rows[i & 7];
        for g in 0..G {
            let given = left.add(e.sums[g]);
            let x = given.sub(e.taken[g]);
            m.weights[g] = m.weights[g].add(self.delta[g].signed(x, e.seen[g])).clamp(self.most[g]);
            m.older[g] = m.last[g];
            m.last[g] = given;
            row[g] = given;
        }
    }
}

/// What encoding a block gives.
pub(super) struct Encoded {
    pub words: Vec<u8>,
    /// The checksum, as a decoder will have it.
    pub crc: u32,
    /// All the residuals' bits together.
    pub most: u32,
}
/// What `encode` works from.
pub(super) struct Task<'a> {
    pub passes: &'a mut [Pass],
    pub coder: &'a mut Coder,
    pub shape: &'a mut Shape,
    pub weights: Option<&'a [i16]>,
    pub data: &'a [Frame],
    pub joint: bool,
    pub exact: Option<&'a mut Writer>,
}

/// `$run`, for the numbers of predictors that WavPack's modes have.
macro_rules! each_number {
    ($run:ident, $n:ident, $v:ty, $task:ident) => {{
        const fn vectors(passes: usize) -> usize {
            passes.div_ceil(<$v>::PAIRS)
        }
        match $task.passes.len() {
            ..=2 => $run::<$v, $n, { vectors(2) }>($task),
            3..=5 => $run::<$v, $n, { vectors(5) }>($task),
            6..=10 => $run::<$v, $n, { vectors(10) }>($task),
            _ => $run::<$v, $n, { vectors(16) }>($task),
        }
    }};
}
fn encode<const N: usize>(task: Task) -> Encoded {
    #[cfg(target_arch = "x86_64")]
    if super::x86::avx2() {
        use super::x86::Avx2;
        #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
        unsafe fn compiled<V: Lanes, const N: usize, const G: usize>(task: Task) -> Encoded {
            match (N, task.exact.is_some()) {
                (2, false) => super::x86::encode_two::<G, false>(task),
                (2, true) => super::x86::encode_two::<G, true>(task),
                _ => encode_any::<V, N, G>(task),
            }
        }
        // SAFETY: the processor has what it is compiled for.
        return unsafe { each_number!(compiled, N, Avx2, task) };
    }
    #[cfg(target_arch = "aarch64")]
    if super::arm::neon() {
        use super::arm::Neon;
        unsafe fn compiled<V: Lanes, const N: usize, const G: usize>(task: Task) -> Encoded {
            match (N, task.exact.is_some()) {
                (2, false) => super::arm::encode_two::<G, false>(task),
                (2, true) => super::arm::encode_two::<G, true>(task),
                _ => encode_any::<V, N, G>(task),
            }
        }
        // SAFETY: every 64-bit ARM processor has NEON.
        return unsafe { each_number!(compiled, N, Neon, task) };
    }
    // SAFETY: `Pair` needs nothing of the processor.
    unsafe { each_number!(encode_any, N, Pair, task) }
}
#[inline(always)]
unsafe fn encode_any<V: Lanes, const N: usize, const G: usize>(task: Task) -> Encoded {
    let mut sender = Sender::new(task.coder.clone(), task.exact);
    let mut done = Done::default();
    encode_part::<V, N, G>(task.passes, &mut sender, task.shape, task.weights, task.data, task.joint, &mut done);
    sender.end();
    *task.coder = sender.coder;
    Encoded { words: sender.out.finish(), crc: done.crc, most: done.most }
}
/// What `Encoded` has, on the way.
pub(super) struct Done {
    pub crc: u32,
    pub most: u32,
}
impl Default for Done {
    fn default() -> Self {
        Self { crc: u32::MAX, most: 0 }
    }
}
/// Encodes some of a block's frames, after which everything is as it was before the next one.
#[inline(always)]
pub(super) unsafe fn encode_part<V: Lanes, const N: usize, const G: usize>(
    passes: &mut [Pass],
    sender: &mut Sender,
    shape: &mut Shape,
    weights: Option<&[i16]>,
    data: &[Frame],
    joint: bool,
    done: &mut Done,
) {
    let (mut bank, mut moving) = Bank::<V, G>::new(passes, N);
    let mut s = shape.clone();
    let (mut crc, mut most) = (done.crc, done.most);
    let mut i = 0;
    for part in data.chunks(PART) {
        for frame in part {
            let [mut one, mut two] = *frame;
            // What the filter for the noise adds.
            let weight = weights.map(|w| w[i] as i32);
            one = s.add(0, weight, one);
            if N == 2 {
                two = s.add(1, weight, two);
            }
            if joint {
                one = one.wrapping_sub(two);
                two = two.wrapping_add(one >> 1);
            }
            let (expected, whole) = bank.expect(&moving, i);
            let whole = whole.first();
            one = one.wrapping_sub(whole.0);
            two = two.wrapping_sub(whole.1);
            most |= (one ^ (one >> 31)) as u32 | (two ^ (two >> 31)) as u32;
            one = sender.send::<0, N>(one);
            if N == 2 {
                two = sender.send::<1, N>(two);
            }
            // The predictors only know what a decoder will.
            bank.learn(&mut moving, i, V::pairs(one, two), &expected);
            one = one.wrapping_add(whole.0);
            two = two.wrapping_add(whole.1);
            if joint {
                two = two.wrapping_sub(one >> 1);
                one = one.wrapping_add(two);
            }
            s.error[0] = s.error[0].wrapping_add(one);
            crc = crc.wrapping_mul(3).wrapping_add(one as u32);
            if N == 2 {
                s.error[1] = s.error[1].wrapping_add(two);
                crc = crc.wrapping_mul(3).wrapping_add(two as u32);
            }
            i += 1;
        }
        sender.save();
    }
    bank.store(&moving, passes, N, data.len());
    passes.iter_mut().for_each(|p| p.rotate(data.len()));
    *shape = s;
    *done = Done { crc, most };
}

/// Frames that are written before their bytes are taken away, and the bytes they can take: 7 a
/// sample, and 8 are written at a time.
pub(super) const PART: usize = 128;
const ROOM: usize = PART * 2 * 7 + 8;

/// Where the writing of a hybrid block is.
pub(super) struct Sender<'a> {
    pub coder: Coder,
    pub out: Writer,
    pub put: Put,
    pub zeros: u32,
    pub bytes: [u8; ROOM],
    pub rest: Codes,
    exact: Option<&'a mut Writer>,
}
/// Codes for the correction file on their way there: fewer than eight bits, and the bytes before
/// them.
pub(super) struct Codes {
    pub bits: u64,
    pub used: u32,
    pub at: usize,
    /// For up to 32 bits a sample, and 8 bytes are written at a time.
    pub bytes: [u8; PART * 2 * 4 + 16],
}
impl Codes {
    #[inline(always)]
    fn put(&mut self, code: u32, len: u32) {
        self.bits |= (code as u64) << self.used;
        self.used += len;
        self.bytes[self.at..self.at + 8].copy_from_slice(&self.bits.to_le_bytes());
        self.at += (self.used >> 3) as usize;
        self.bits >>= self.used & 56;
        self.used &= 7;
    }
    fn save(&mut self, out: &mut Writer) {
        for part in self.bytes[..self.at].chunks(4) {
            out.put(part.iter().rev().fold(0, |v, b| v << 8 | *b as u32), 8 * part.len() as u32);
        }
        self.at = 0;
    }
}
impl<'a> Sender<'a> {
    pub fn new(coder: Coder, exact: Option<&'a mut Writer>) -> Self {
        let rest = Codes { bits: 0, used: 0, at: 0, bytes: [0; PART * 2 * 4 + 16] };
        Self { coder, out: Writer::default(), put: Put::default(), zeros: 0, bytes: [0; ROOM], rest, exact }
    }
    /// Takes the bytes away, after every `PART` frames.
    pub fn save(&mut self) {
        self.put.save(&mut self.out, &self.bytes);
        if let Some(exact) = &mut self.exact {
            self.rest.save(exact);
        }
    }
    /// After the last frame.
    pub fn end(&mut self) {
        self.put.end(&mut self.out, &self.bytes);
        if self.zeros != 0 {
            self.out.run(self.zeros);
        }
        if let Some(exact) = &mut self.exact {
            exact.put(self.rest.bits as u32, self.rest.used);
        }
    }
    /// Writes a sample of channel `C`, and what is missing from it to the correction file. Gives
    /// what a decoder will have.
    #[inline(always)]
    pub(super) fn send<const C: usize, const N: usize>(&mut self, x: i32) -> i32 {
        let Self { coder, out, put, zeros, bytes, rest, exact } = self;
        if coder.medians[0][0] < 2 && coder.medians[1][0] < 2 && put.unary == 0 {
            if x == 0 {
                if *zeros == 0 {
                    coder.medians = [[0; 3]; 2];
                }
                *zeros += 1;
                coder.rate.quiet(C);
                return 0;
            }
            *put = put.end(out, bytes);
            out.run(*zeros);
            *put = put.go_on(out);
            *zeros = 0;
        }
        let near = coder.near::<N>(C, x);
        put.push(near.count, near.code | (x as u32 >> 31) << near.len, near.len + 1, out, bytes);
        if exact.is_some() && coder.rate.limit(C) != 0 {
            let (code, len) = value((x ^ (x >> 31)) as u32 - near.low, near.high - near.low);
            rest.put(code, len);
        }
        near.x as i32 ^ (x >> 31)
    }
}

/// The samples with about the noise they will have: for the search for predictors, which do worse
/// with it.
fn noisy(data: &[Frame], n: usize, bits: u32, twice: bool, shape: &Shape, weights: Option<&[i16]>) -> Vec<Frame> {
    // The residuals of WavPack's usual predictors. Each is trained on the start of what the one
    // before leaves.
    let mut start = data[..data.len().min(TRAINING)].to_vec();
    let mut next = start.clone();
    let mut passes: Vec<Pass> = Vec::new();
    for term in [18, 18, 2, 17, 3] {
        let p = Pass::train(&start, n, &[term], 2, true, false).remove(0);
        p.clone().forward(&start, &mut next, n);
        std::mem::swap(&mut start, &mut next);
        passes.push(p);
    }
    let mut residuals = data.to_vec();
    let mut none = crate::flac::Md5::new();
    Pass::forward_all(&mut passes, &mut residuals, n, &mut none.defer(&[]));
    let mut entropy = Entropy::default();
    entropy.scan(&residuals, n);
    let mut coder = Coder { medians: entropy.medians(), rate: Rate::new(n, bits, true, twice) };
    coder.rate.scan(&residuals, n);
    let shape = Shape { error: [0; 2], ..shape.clone() };
    let mut out = data.to_vec();
    if n == 1 { add_noise_1(&mut out, &residuals, coder, shape, weights) } else { add_noise_2(&mut out, &residuals, coder, shape, weights) }
    out
}
compiled! {
    fn add_noise_1(out: &mut [Frame], residuals: &[Frame], coder: Coder, shape: Shape, weights: Option<&[i16]>) as add_noise::<1>
}
compiled! {
    fn add_noise_2(out: &mut [Frame], residuals: &[Frame], coder: Coder, shape: Shape, weights: Option<&[i16]>) as add_noise::<2>
}
/// Adds to each sample what coding its residual would change.
#[inline(always)]
fn add_noise<const N: usize>(out: &mut [Frame], residuals: &[Frame], mut coder: Coder, mut shape: Shape, weights: Option<&[i16]>) {
    for (i, (out, frame)) in out.iter_mut().zip(residuals).enumerate() {
        let weight = weights.map(|w| w[i] as i32);
        // Written out for each channel, as in `Reader::next`.
        macro_rules! channel {
            ($c:literal) => {
                let weight = weight.unwrap_or_else(|| shape.weight($c));
                let (moved, whole) = Shape::moved(weight, shape.error[$c], true);
                let r = frame[$c];
                let noise = (coder.near::<N>($c, r).x as i32 ^ (r >> 31)).wrapping_sub(r);
                shape.error[$c] = noise.wrapping_add(if whole { moved } else { 0 });
                out[$c] = out[$c].wrapping_add(noise).wrapping_add(moved);
            };
        }
        channel!(0);
        if N == 2 {
            channel!(1);
        }
    }
}

/// What is asked of a hybrid file.
pub(super) struct Wanted {
    /// 256ths of a bit a sample.
    bits: u32,
    /// Whether there is a correction file.
    pub exact: bool,
    /// Whether the noise is shaped by the music, or all of it moved up.
    dynamic: bool,
}
impl Wanted {
    pub fn new(kbps: u32, rate: u32, channels: usize, exact: bool) -> Self {
        let bits = (kbps as f64 * 256_000.0 / rate as f64 / channels as f64 + 0.5).floor().min(16384.0) as u32;
        Self { bits, exact, dynamic: rate < 88200 || bits < 1152 }
    }
    /// How the file says it was encoded: with a bitrate in kbps, and the shaping left to WavPack.
    pub fn config(&self) -> [u8; 2] {
        [0x60, (self.dynamic as u8) << 1 | (self.exact as u8) << 3]
    }
}

/// What a stream's next block goes on from.
#[derive(Default)]
pub(super) struct State {
    levels: [Level; 2],
    shape: Shape,
    profile: Profile,
}

impl Stream {
    /// Encodes a block of `data`, or the first part of it: what is left there afterwards.
    /// `average` is how long blocks have been. The second block is the correction file's.
    #[inline(never)]
    pub(super) fn pack_hybrid(&mut self, data: &mut Vec<Frame>, mut flags: u32, enc: &Format, wanted: &Wanted, index: u64, average: u32) -> (Vec<u8>, Option<Vec<u8>>) {
        let mut n = self.channels;
        flags |= HYBRID | BY_LEVEL | SHAPED | NEW_SHAPING;
        if !wanted.dynamic {
            self.hybrid.shape.at = [1024 << 16; 2];
        }
        // The first stream says how long the blocks are.
        let first = flags & FIRST != 0 && enc.bits < 32;
        if wanted.dynamic && first {
            let State { profile, shape, .. } = &mut self.hybrid;
            profile.measure(data, n, enc.rate, wanted.bits);
            if wanted.exact {
                let frames = profile.line(data.len(), wanted.bits, average, true, shape);
                data.truncate(frames);
            }
        }
        let twice = n == 2 && data.iter().all(|v| v[0] == v[1]) && data.iter().any(|v| v[0] != 0);
        if twice {
            flags |= FALSE_STEREO;
            n = 1;
            data.iter_mut().for_each(|v| v[1] = 0);
        } else {
            flags |= if n == 1 { MONO } else { BALANCED };
        }
        let (mag, info, ext) = split(data, n, enc.bits);
        flags |= mag << 18;
        if info != [0; 4] {
            flags |= INT32;
        }
        let crc = if n == 2 { super::sum_frames::<2>(u32::MAX, data) } else { super::sum_frames::<1>(u32::MAX, data) };
        let shift = info[1..].iter().sum::<u8>() as u32;
        if self.shift != shift || enc.bits == 32 {
            self.hybrid.shape.error = [0; 2];
        }
        let reset = self.passes.is_empty() || self.shift != shift || self.mono != (n == 1) || enc.bits == 32;
        self.shift = shift;
        self.mono = n == 1;
        if wanted.dynamic && !first {
            let State { profile, shape, .. } = &mut self.hybrid;
            profile.measure(data, n, enc.rate, wanted.bits);
            if wanted.exact {
                profile.line(data.len(), wanted.bits, average, false, shape);
            }
        }
        let mut state = std::mem::take(&mut self.hybrid);
        let State { levels, shape, profile } = &mut state;
        let weights = (wanted.dynamic && !wanted.exact).then(|| profile.weights(data.len()));
        let mut rate = Rate::new(n, wanted.bits, true, twice);
        rate.channels = *levels;
        if reset || enc.quality >= 4 {
            // Nothing is left of the hashing to do on the way here.
            let mut none = crate::flac::Md5::new();
            let mut none = none.defer(&[]);
            let noisy = (enc.quality >= 4 && data.iter().any(|v| *v != [0; 2])).then(|| noisy(data, n, wanted.bits, twice, shape, weights));
            let (passes, residuals, joint) = self.search.choose(noisy.as_ref().unwrap_or(data), n, enc.quality, mag, true, true, &mut none);
            self.entropy.scan(&residuals, n);
            rate.scan(&residuals, n);
            (self.passes, self.joint) = (passes, joint);
        }
        if self.joint {
            flags |= JOINT;
        } else {
            rate.at = Rate::new(n, wanted.bits, false, twice).at;
        }
        let mut b = self.begin(index, data.len(), flags, enc);
        let start = b.len();
        let terms = self.passes.len();
        let before = (self.passes.clone(), self.entropy.medians(), rate.clone(), shape.clone());
        let mut fewer = false;
        let (words, exact, mut rest) = loop {
            for (i, m) in Pass::metadata(&mut self.passes, n).iter().enumerate() {
                field(&mut b, 2 + i as u8, m);
            }
            self.passes.iter_mut().for_each(Pass::round);
            field(&mut b, 5, &self.entropy.metadata(n));
            field(&mut b, 6, &rate.metadata(n));
            let mut exact = Writer::default();
            let mut rest = wanted.exact.then(|| header(index, data.len(), flags, crc));
            if let Some(rest) = &mut rest {
                field(rest, 7, &shape.metadata(n));
            }
            let mut coder = Coder { medians: self.entropy.medians(), rate: rate.clone() };
            let run = if n == 1 { encode::<1> } else { encode::<2> };
            let Encoded { words, crc: lossy, most } =
                run(Task { passes: &mut self.passes, coder: &mut coder, shape, weights, data, joint: self.joint, exact: wanted.exact.then_some(&mut exact) });
            if enc.quality < 4 && !fewer && terms > SAFE && most >= limit(mag) {
                // Again with fewer predictors, as some residuals are too large.
                fewer = true;
                let (passes, medians, r, s) = before.clone();
                (self.passes, rate, *shape) = (passes, r, s);
                self.passes.truncate(SAFE);
                self.entropy.set_medians(medians);
                b.truncate(start);
                continue;
            }
            self.entropy.set_medians(coder.medians);
            *levels = coder.rate.channels;
            b[28..32].copy_from_slice(&lossy.to_le_bytes());
            break (words, exact.finish(), rest);
        };
        self.passes.extend(before.0[self.passes.len()..].iter().map(Pass::cleared));
        profile.done(data.len());
        self.hybrid = state;
        if flags & INT32 != 0 {
            field(&mut b, 9, &info);
        }
        general(&mut b, flags, index, enc);
        field(&mut b, 10, &words);
        if let Some(rest) = &mut rest {
            if !exact.is_empty() {
                field(rest, 11, &exact);
            }
            if !ext.is_empty() {
                field(rest, 12, &ext);
            }
        }
        (b, rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vectors encode as the plain pairs do: for each number of predictors, with all that hybrid
    /// files are made with, from silence to the loudest, and with every way to shape the noise.
    #[test]
    fn vectors_encode_as_pairs_do() {
        let mut x = 3u32;
        let mut next = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 1) as i32
        };
        for round in 0..300 {
            let n = 1 + round % 2;
            let count = round / 2 % 17;
            let terms = [-3, 1, 2, 3, 4, 5, 6, 7, 8, 17, 18];
            let terms = if n == 1 { &terms[1..] } else { &terms[..] };
            let size = 1 + round as u32 % 24;
            let mut noise = |i: usize| if i % 300 > 250 { 0 } else { (next() >> (31 - size)) - (1 << size >> 1) };
            let data: Vec<Frame> = (0..700 + round).map(|i| [noise(i), if n == 2 { noise(i) } else { 0 }]).collect();
            // Trained, so that they have something to look back at.
            let passes: Vec<Pass> = (0..count).map(|_| Pass::train(&data, n, &[terms[next() as usize % terms.len()]], 1 + next() % 7, true, false).remove(0)).collect();
            let weights: Vec<i16> = data.iter().map(|_| (next() % 1900 - 900) as i16).collect();
            let mut coder = Coder { medians: [[0; 3]; 2], rate: Rate::new(n, 300 + next() as u32 % 2000, true, false) };
            coder.rate.scan(&data, n);
            let shape = Shape { error: [0; 2], at: [(next() % 1900 - 900) << 16; 2], delta: [next() % 20000 - 10000; 2] };
            let run = |plain: bool| {
                let (mut passes, mut coder, mut shape, mut exact) = (passes.clone(), coder.clone(), shape.clone(), Writer::default());
                let task = Task {
                    passes: &mut passes, coder: &mut coder, shape: &mut shape, weights: (round % 3 == 0).then_some(&weights[..]),
                    data: &data, joint: n == 2 && round % 5 != 0, exact: (round % 4 < 2).then_some(&mut exact),
                };
                let done = match (plain, n) {
                    // SAFETY: `Pair` needs nothing of the processor.
                    (true, 1) => unsafe { encode_any::<Pair, 1, 16>(task) },
                    (true, _) => unsafe { encode_any::<Pair, 2, 16>(task) },
                    (_, 1) => encode::<1>(task),
                    _ => encode::<2>(task),
                };
                let kept: Vec<_> = passes.iter().map(|p| {
                    (p.weights(), (0..n).flat_map(|c| (1..=crate::wavpack::wave::reach(p.term())).map(move |back| (c, back))).map(|(c, back)| p.sample(c, 0, back)).collect::<Vec<_>>())
                }).collect();
                (done.words, done.crc, done.most, exact.finish(), kept, coder.medians, shape.error, shape.at)
            };
            assert!(run(true) == run(false), "round {round}: {n} channels, {count} predictors");
        }
    }

    /// With so many bits that nothing is lost they do as the lossless encoder.
    #[test]
    fn nothing_lost_is_as_lossless() {
        let mut x = 21u32;
        let mut next = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 1) as i32
        };
        for round in 0..300 {
            let n = 1 + round % 2;
            let count = 1 + round / 2 % 16;
            let terms = [-3, 1, 2, 3, 4, 5, 6, 7, 8, 17, 18];
            let size = 1 + round as u32 % 16;
            let mut noise = || (next() >> (31 - size)) - (1 << size >> 1);
            let data: Vec<Frame> = (0..900 + round).map(|_| [noise(), if n == 2 { noise() } else { 0 }]).collect();
            // Each of them comes first at some time, with something to look back at.
            let mut passes: Vec<Pass> = (0..count)
                .map(|k| {
                    let term = if k == 0 { terms[round / 2 % 11] } else { terms[next() as usize % 11] };
                    Pass::train(&data, n, &[if n == 1 { term.max(1) } else { term }], 1 + next() % 7, true, false).remove(0)
                })
                .collect();
            passes.iter_mut().for_each(Pass::round);
            let mut coder = Coder { medians: [[0; 3]; 2], rate: Rate::new(n, 16384, true, false) };
            coder.rate.at = [16000 << 16, 0];
            let mut ours = passes.clone();
            let task = Task { passes: &mut ours, coder: &mut coder, shape: &mut Shape::default(), weights: None, data: &data, joint: false, exact: None };
            let done = if n == 1 { encode::<1>(task) } else { encode::<2>(task) };
            let mut residuals = data.clone();
            for p in &mut passes {
                p.process::<true>(&mut residuals, n, 0);
                p.rotate(data.len());
            }
            let mut entropy = Entropy::default();
            assert!(done.words == entropy.encode(&residuals, n), "round {round}: {n} channels, {:?}", passes.iter().map(Pass::term).collect::<Vec<_>>());
            for (a, b) in ours.iter().zip(&passes) {
                let seen = |p: &Pass| (0..n).flat_map(|c| (1..=crate::wavpack::wave::reach(p.term())).map(move |back| (c, back))).map(|(c, back)| p.sample(c, 0, back)).collect::<Vec<_>>();
                assert!(a.weights() == b.weights() && seen(a) == seen(b), "round {round}, term {}", a.term());
            }
        }
    }

    /// The reader's quick versions for the usual files do as the one for all: from silence to the
    /// loudest, from few bits to so many that all is exact, now and then with far larger samples.
    #[test]
    fn usual_files_as_all_others() {
        fn check<const N: usize>(round: u32, next: &mut impl FnMut() -> u32) {
            let size = 1 + round / 2 % 28;
            let frames: Vec<Frame> = (0..900)
                .map(|i| {
                    let mut one = || {
                        let size = if next() % 97 == 0 { (size + 6).min(28) } else { size };
                        if i % 200 > 170 { 0 } else { (next() >> (31 - size)) as i32 - (1 << size >> 1) }
                    };
                    let first = one();
                    [first, if N == 2 { one() } else { 0 }]
                })
                .collect();
            let bits = if round % 7 == 0 { 16384 } else { 300 + next() % 1500 };
            let mut coder = Coder { medians: [[0; 3]; 2], rate: Rate::new(N, bits, true, false) };
            let begun = coder.rate.clone();
            let mut exact = Writer::default();
            let task = Task {
                passes: &mut [], coder: &mut coder, shape: &mut Shape::default(), weights: None, data: &frames, joint: false, exact: Some(&mut exact),
            };
            let done = encode::<N>(task);
            let [words, rest] = [done.words, exact.finish()].map(|mut w| {
                w.extend([0xff; crate::wavpack::words::SLACK]);
                w
            });
            let read = |usual: bool, with_rest: bool| {
                let (mut got, mut missing) = (vec![[0; 2]; 900], vec![[0; 2]; 900]);
                let mut w = Words::new(N, &[0; 12][..6 * N], &words).unwrap();
                let mut r = Words::new(0, &[], &rest).unwrap();
                let mut rate = begun.clone();
                assert!(rate.usual(N));
                // In parts, as it is used.
                for (got, missing) in got.chunks_mut(400).zip(missing.chunks_mut(400)) {
                    if usual {
                        w.read_hybrid::<N>(&mut rate, with_rest.then_some(&mut r), got, missing).unwrap();
                    } else if with_rest {
                        w.read_hybrid_any::<N, true, false, false>(&mut rate, &mut r, got, missing).unwrap();
                    } else {
                        w.read_hybrid_any::<N, false, false, false>(&mut rate, &mut r, got, missing).unwrap();
                    }
                }
                (got, missing, w.medians, w.held)
            };
            let (got, missing, ..) = read(true, true);
            assert!(read(true, true) == read(false, true), "round {round}, {N} channels");
            assert!(got.iter().zip(&missing).zip(&frames).all(|((a, b), c)| [a[0] + b[0], a[1] + b[1]] == *c), "round {round}, {N} channels");
            let (a, b) = (read(true, false), read(false, false));
            assert!((a.0, a.2, a.3) == (b.0, b.2, b.3), "round {round}, {N} channels, without the rest");
        }
        let mut x = 9u32;
        let mut next = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x >> 1
        };
        for round in 0..400 {
            if round % 2 == 0 { check::<2>(round, &mut next) } else { check::<1>(round, &mut next) }
        }
    }
}
