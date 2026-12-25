//! Hybrid mode from WavPack 5.9.0: entropy_utils.c, read_words.c, write_words.c, unpack.c and pack.c.
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
//!
//! The .wv file holds the samples as closely as its bitrate allows. The .wvc file beside it, where
//! there is one, holds what is missing from them, and both together are lossless.
use super::{
    encode::{field, general, header, limit, split, Format, Stream, SAFE},
    predict::{apply, Pass},
    shaping::Profile,
    short,
    words::{exp, log, sample, step, Entropy, Words, Writer},
    FALSE_STEREO, FIRST, HYBRID, INT32, JOINT, MONO,
};
use anyhow::{ensure, Result};

/// The flags that only hybrid blocks have.
pub(super) const SHAPED: u32 = 0x40;
pub(super) const BY_LEVEL: u32 = 0x200;
pub(super) const BALANCED: u32 = 0x400;
pub(super) const NEW_SHAPING: u32 = 0x2000_0000;

/// How far off a sample may be, which goes by how loud the residuals are.
#[derive(Clone, Default)]
pub(super) struct Rate {
    /// The bitrate in the upper 16 bits, and what is added to it with each frame.
    pub at: [u32; 2],
    delta: [u32; 2],
    /// The residuals' average size, as a logarithm times 256.
    pub slow: [u32; 2],
    limit: [u32; 2],
    pub by_level: bool,
    pub balanced: bool,
}
impl Rate {
    pub fn read(n: usize, flags: u32, mut field: &[u8]) -> Result<Self> {
        let mut r = Self { by_level: flags & BY_LEVEL != 0, balanced: flags & BALANCED != 0, ..Self::default() };
        if r.by_level {
            for slow in &mut r.slow[..n] {
                *slow = exp(short(&mut field)? as i32) as u32;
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
        self.quiet(c);
        self.slow[c] = self.slow[c].wrapping_add(log(x));
    }
    /// Counts one that is 0 in a run of those.
    #[inline(always)]
    pub fn quiet(&mut self, c: usize) {
        self.slow[c] = self.slow[c].wrapping_sub(self.slow[c].wrapping_add(128) >> 8);
    }
    /// The next frame's limits.
    #[inline(always)]
    pub fn frame<const N: usize>(&mut self) {
        let mut bits = [0i32; 2];
        for c in 0..N {
            self.at[c] = self.at[c].wrapping_add(self.delta[c]);
            bits[c] = (self.at[c] >> 16) as i32;
        }
        if !self.by_level {
            for c in 0..N {
                self.limit[c] = exp(bits[c]) as u32;
            }
            return;
        }
        let level = self.slow.map(|s| (s.wrapping_add(128) >> 8) as i32);
        if N == 2 && self.balanced {
            // The louder channel gets more of the bits.
            let balance = (level[1] - level[0] + bits[1] + 1) >> 1;
            bits = if balance > bits[0] {
                [0, bits[0] * 2]
            } else if -balance > bits[0] {
                [bits[0] * 2, 0]
            } else {
                [bits[0] - balance, bits[0] + balance]
            };
        }
        for c in 0..N {
            let size = level[c] - bits[c] + 0x100;
            self.limit[c] = if size > 0 { exp(size) as u32 } else { 0 };
        }
    }
    #[inline(always)]
    pub fn limit(&self, c: usize) -> u32 {
        self.limit[c]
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
    /// What the last error adds to a sample, and whether it is itself a part of this one's error.
    #[inline(always)]
    pub fn moved(weight: i32, error: i32, new: bool) -> (i32, bool) {
        let x = apply(weight, error).wrapping_neg();
        if new && weight < 0 && x != 0 {
            // Always a little less, so that it dies away.
            return (if x == error { x - x.signum() } else { x }, true);
        }
        (x, false)
    }
}

/// The correction file's part of a block.
pub(super) struct Rest<'a> {
    /// None when nothing had to be corrected.
    pub words: Option<Words<'a>>,
    pub shape: Shape,
}

impl Words<'_> {
    /// A value from 0 to `max`, of which the lower ones may take a bit less.
    #[inline(always)]
    fn value(&mut self, max: u32) -> u32 {
        let short = 31 - (max | 1).leading_zeros();
        let x = self.cache as u32 & ((1 << short) - 1);
        let extra = (2u32 << short).wrapping_sub(max + 1);
        let long = (x >= extra) as u32;
        let next = (self.cache >> short) as u32 & 1;
        self.consume(short + long);
        if long != 0 { (2 * x + next).wrapping_sub(extra) } else { x }
    }
    #[inline(always)]
    fn bit(&mut self) -> bool {
        let bit = self.cache & 1 != 0;
        self.consume(1);
        bit
    }
    /// The next frames' residuals of a hybrid block, and with `rest` what is to be added to each.
    pub fn read_hybrid<const N: usize>(&mut self, rate: &mut Rate, mut rest: Option<&mut Words>, frames: &mut [[i32; 2]], missing: &mut [[i32; 2]]) -> Result<()> {
        const MOST: u32 = 0x7fff_ffff;
        for (frame, missing) in frames.iter_mut().zip(missing) {
            for c in 0..N {
                missing[c] = 0;
                if self.medians[0][0] < 2 && self.medians[1][0] < 2 && self.held.is_none() && self.silent()? {
                    rate.quiet(c);
                    frame[c] = 0;
                    continue;
                }
                self.refill();
                let count = self.class()?;
                if c == 0 {
                    rate.frame::<N>();
                }
                let (low, max) = step(&mut self.medians[c], count);
                let (mut low, mut high) = (low & MOST, low.wrapping_add(max) & MOST);
                high = high.max(low);
                let limit = rate.limit(c);
                let mut x;
                if limit == 0 {
                    x = low + self.value(high - low);
                } else {
                    x = (high + low + 1) >> 1;
                    // Halved until it is close enough.
                    while high - low > limit {
                        if self.bit() {
                            low = x;
                        } else {
                            high = x - 1;
                        }
                        x = (high + low + 1) >> 1;
                    }
                }
                let sign = (self.bit() as i32).wrapping_neg();
                if let (Some(rest), true) = (&mut rest, limit != 0) {
                    rest.refill();
                    let exact = low + rest.value(high - low);
                    missing[c] = ((exact as i32 - x as i32) ^ sign) - sign;
                }
                if rate.by_level {
                    rate.heard(c, x);
                }
                frame[c] = x as i32 ^ sign;
            }
        }
        if let Some(rest) = rest {
            rest.check()?;
        }
        self.check()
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
            add(batch, exact);
        }
        batch.iter_mut().for_each(joint);
        if let Some(rest) = &mut rest {
            exact.iter_mut().for_each(joint);
            if flags & SHAPED != 0 {
                let s = &mut rest.shape;
                for (v, x) in batch.iter().zip(exact.iter_mut()) {
                    for c in 0..N {
                        let weight = s.weight(c);
                        let (moved, whole) = Shape::moved(weight, s.error[c], flags & NEW_SHAPING != 0);
                        s.error[c] = (if whole { moved } else { 0 }).wrapping_sub(x[c].wrapping_sub(v[c]));
                        x[c] = x[c].wrapping_sub(moved);
                    }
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

type Frame = [i32; 2];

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
        self.slow = [0; 2];
        for _ in 0..2048usize.div_ceil(residuals.len()) {
            for frame in residuals.iter().rev() {
                for (c, x) in frame[..n].iter().enumerate() {
                    self.heard(c, x.unsigned_abs());
                }
            }
        }
    }
    /// As the file has it, which is rounded here too.
    fn metadata(&mut self, n: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for slow in &mut self.slow[..n] {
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
    if code < extra {
        (code, short)
    } else {
        let far = code + extra;
        (far >> 1 | (far & 1) << short, short + 1)
    }
}

#[derive(Clone, Default)]
struct Coder {
    medians: [[u32; 3]; 2],
    rate: Rate,
}
impl Coder {
    #[inline(always)]
    fn near<const N: usize>(&mut self, c: usize, v: i32) -> Near {
        let v = (v ^ (v >> 31)) as u32;
        if c == 0 {
            self.rate.frame::<N>();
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

/// Writes the words of a hybrid block, one after another: what one is decides the next one's.
#[derive(Default)]
struct Sender {
    out: Writer,
    /// The held word: ones to come, whether a zero ends them, and what follows.
    ones: u32,
    zero: bool,
    body: u32,
    len: u32,
    zeros: u32,
}
impl Sender {
    fn flush(&mut self) {
        if self.zeros != 0 {
            self.out.run(self.zeros);
            self.zeros = 0;
        }
        if self.ones >= 16 {
            self.out.put(0xffff, 17);
            self.out.run(self.ones - 16);
            self.zero = false;
        } else {
            self.out.put((1 << self.ones) - 1, self.ones);
        }
        self.ones = 0;
        self.out.put(0, self.zero as u32);
        self.zero = false;
        self.out.put(self.body, self.len);
        (self.body, self.len) = (0, 0);
    }
    /// Writes a sample, and with `exact` what is missing from it. Gives what a decoder will have.
    #[inline(always)]
    fn send<const N: usize>(&mut self, coder: &mut Coder, c: usize, v: i32, exact: Option<&mut Writer>) -> i32 {
        if coder.medians[0][0] < 2 && coder.medians[1][0] < 2 && !self.zero {
            if v == 0 {
                if self.zeros == 0 {
                    coder.medians = [[0; 3]; 2];
                }
                self.zeros += 1;
                coder.rate.quiet(c);
                return 0;
            }
            if self.zeros != 0 {
                self.flush();
            } else {
                self.out.put(0, 1);
            }
        }
        let near = coder.near::<N>(c, v);
        let mut count = near.count;
        if self.zero {
            let more = count != 0;
            self.ones += more as u32;
            self.flush();
            self.zero = more;
            count -= more as u32;
        } else {
            self.zero = true;
        }
        self.ones = count * 2;
        self.body = near.code | (v as u32 >> 31) << near.len;
        self.len = near.len + 1;
        if !self.zero {
            self.flush();
        }
        if let (Some(exact), true) = (exact, coder.rate.limit(c) != 0) {
            let (code, len) = value((v ^ (v >> 31)) as u32 - near.low, near.high - near.low);
            exact.put(code, len);
        }
        near.x as i32 ^ (v >> 31)
    }
}

/// Encodes a block: gives its words, its checksum as a decoder will have it, and all the
/// residuals' bits together.
fn encode<const N: usize>(
    passes: &mut [Pass],
    coder: &mut Coder,
    shape: &mut Shape,
    weights: Option<&[i16]>,
    data: &[Frame],
    joint: bool,
    mut exact: Option<&mut Writer>,
) -> (Vec<u8>, u32, u32) {
    let mut sender = Sender::default();
    let (mut crc, mut most) = (u32::MAX, 0);
    let mut taken = [[0; 2]; 16];
    for (i, frame) in data.iter().enumerate() {
        let mut v = *frame;
        for c in 0..N {
            let weight = match weights {
                Some(w) => w[i] as i32,
                None => shape.weight(c),
            };
            let (moved, whole) = Shape::moved(weight, shape.error[c], true);
            let x = v[c].wrapping_add(moved);
            shape.error[c] = (if whole { v[c] } else { x }).wrapping_neg();
            v[c] = x;
        }
        if joint {
            v[0] = v[0].wrapping_sub(v[1]);
            v[1] = v[1].wrapping_add(v[0] >> 1);
        }
        for (p, taken) in passes.iter().zip(&mut taken) {
            *taken = p.ahead::<N>(&mut v, i);
        }
        for c in 0..N {
            most |= (v[c] ^ (v[c] >> 31)) as u32;
        }
        for c in 0..N {
            v[c] = sender.send::<N>(coder, c, v[c], exact.as_deref_mut());
        }
        // The predictors only know what a decoder will.
        for (p, taken) in passes.iter_mut().zip(&taken).rev() {
            p.learn::<N>(&mut v, *taken, i);
        }
        if joint {
            v[1] = v[1].wrapping_sub(v[0] >> 1);
            v[0] = v[0].wrapping_add(v[1]);
        }
        for c in 0..N {
            shape.error[c] = shape.error[c].wrapping_add(v[c]);
            crc = crc.wrapping_mul(3).wrapping_add(v[c] as u32);
        }
    }
    sender.flush();
    for p in passes {
        p.rotate(data.len());
    }
    (sender.out.finish(), crc, most)
}

/// The samples with about the noise they will have: for the search for predictors, which do worse
/// with it.
fn noisy(data: &[Frame], n: usize, bits: u32, twice: bool, shape: &Shape, weights: Option<&[i16]>) -> Vec<Frame> {
    let mut residuals = data.to_vec();
    let mut next = residuals.clone();
    for term in [18, 18, 2, 17, 3] {
        Pass::train(&residuals, n, &[term], 2, true, false)[0].forward(&residuals, &mut next, n);
        std::mem::swap(&mut residuals, &mut next);
    }
    let mut entropy = Entropy::default();
    entropy.scan(&residuals, n);
    let mut coder = Coder { medians: entropy.medians(), rate: Rate::new(n, bits, true, twice) };
    coder.rate.scan(&residuals, n);
    let mut shape = Shape { error: [0; 2], ..shape.clone() };
    let mut out = data.to_vec();
    for (i, (out, frame)) in out.iter_mut().zip(&residuals).enumerate() {
        for c in 0..n {
            let weight = weights.map_or_else(|| shape.weight(c), |w| w[i] as i32);
            let (moved, whole) = Shape::moved(weight, shape.error[c], true);
            let r = frame[c];
            let near = if n == 1 { coder.near::<1>(c, r) } else { coder.near::<2>(c, r) };
            let noise = (near.x as i32 ^ (r >> 31)).wrapping_sub(r);
            shape.error[c] = if whole { noise.wrapping_add(moved) } else { noise };
            out[c] = out[c].wrapping_add(noise).wrapping_add(moved);
        }
    }
    out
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
    slow: [u32; 2],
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
        let State { slow, shape, profile } = &mut state;
        let weights = (wanted.dynamic && !wanted.exact).then(|| profile.weights(data.len()));
        let mut rate = Rate::new(n, wanted.bits, true, twice);
        rate.slow = *slow;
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
            let (words, lossy, most) = run(&mut self.passes, &mut coder, shape, weights, data, self.joint, wanted.exact.then_some(&mut exact));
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
            *slow = coder.rate.slow;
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
