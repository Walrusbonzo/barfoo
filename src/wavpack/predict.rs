//! Prediction from WavPack 5.9.0, decorr_utils.c and unpack.c.
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
use super::{
    wave::{Fan, FAN},
    words::sample,
};
use crate::flac::Deferred;
use anyhow::{ensure, Result};

pub(super) fn weight(b: u8) -> i32 {
    let w = b as i8 as i32 * 8;
    w + ((w.max(0) + 64) >> 7)
}
pub(super) fn apply(w: i32, x: i32) -> i32 {
    ((w as i64 * x as i64 + 512) >> 10) as i32
}

/// How many frames at the start of a block predictors are trained on.
pub(super) const TRAINING: usize = 2048;

#[derive(Default, Clone)]
pub(super) struct Pass {
    term: i32,
    delta: i32,
    w: [i32; 2],
    history: [[i32; 8]; 2],
}

impl Pass {
    pub fn parse(n: usize, terms: &[u8], weights: &[u8], mut samples: &[u8]) -> Result<Vec<Self>> {
        ensure!(
            terms.len() <= 16 && weights.len() <= n * terms.len() && weights.len() % n == 0,
            "invalid WavPack weights"
        );
        let mut passes = Vec::with_capacity(terms.len());
        for (i, &code) in terms.iter().enumerate() {
            let term = (code & 31) as i32 - 5;
            ensure!(
                matches!(term, 1..=8 | 17 | 18) || n == 2 && (-3..=-1).contains(&term),
                "invalid WavPack predictor"
            );
            let mut p = Pass {
                term,
                delta: (code >> 5) as i32,
                ..Self::default()
            };
            for c in 0..n {
                p.w[c] = weight(*weights.get(i * n + c).unwrap_or(&0));
            }
            if !samples.is_empty() {
                if term > 8 {
                    for h in &mut p.history[..n] {
                        h[0] = sample(&mut samples)?;
                        h[1] = sample(&mut samples)?;
                    }
                } else {
                    for j in 0..term.max(1) as usize {
                        for h in &mut p.history[..n] {
                            h[j] = sample(&mut samples)?;
                        }
                    }
                }
            }
            passes.push(p);
        }
        ensure!(samples.is_empty(), "excess WavPack predictor history");
        passes.reverse();
        Ok(passes)
    }

    /// Undoes (or, with `ENCODE`, applies) the prediction of `frames`, of which the first is
    /// number `index` since the history was last in order.
    pub fn process<const ENCODE: bool>(&mut self, frames: &mut [[i32; 2]], n: usize, index: usize) {
        if n == 1 {
            self.process_n::<ENCODE, 1>(frames, index);
        } else {
            self.process_n::<ENCODE, 2>(frames, index);
        }
    }

    fn process_n<const ENCODE: bool, const N: usize>(&mut self, frames: &mut [[i32; 2]], index: usize) {
        // Dispatch once per batch, keeping the predictor and channel count
        // constant in the inner loop. Delay terms share one implementation.
        match self.term {
            17 => self.process_term::<ENCODE, N, 17>(frames, index),
            18 => self.process_term::<ENCODE, N, 18>(frames, index),
            -1 => self.process_term::<ENCODE, N, -1>(frames, index),
            -2 => self.process_term::<ENCODE, N, -2>(frames, index),
            -3 => self.process_term::<ENCODE, N, -3>(frames, index),
            1..=8 => self.process_term::<ENCODE, N, 1>(frames, index),
            _ => unreachable!("validated predictor term"),
        }
    }

    fn process_term<const ENCODE: bool, const N: usize, const TERM: i32>(
        &mut self,
        frames: &mut [[i32; 2]],
        index: usize,
    ) {
        if ENCODE && self.delta == 0 {
            // Nothing for a frame to wait for: the weights stay as they are.
            for (i, x) in frames.iter_mut().enumerate() {
                self.run::<ENCODE, false>(x, N, index + i, TERM);
            }
            return;
        }
        for (i, x) in frames.iter_mut().enumerate() {
            self.run::<ENCODE, true>(x, N, index + i, TERM);
        }
    }

    /// Runs every predictor over `frames`, in turn or, where the processor can, all at once. One
    /// by itself is faster without vectors.
    ///
    /// `md5` is audio waiting to be hashed: when encoding, some of that is done on the way, on
    /// processors where that saves time.
    pub fn chain<const ENCODE: bool>(passes: &mut [Self], frames: &mut [[i32; 2]], n: usize, md5: Option<&mut Deferred>) {
        let steady = Self::steady(passes, frames.len());
        #[cfg(target_arch = "x86_64")]
        if frames.len() >= 64 && passes.len() > 1 && steady && super::x86::avx2() {
            // SAFETY: the processor has AVX2, and the lengths and weights are in range.
            unsafe { super::x86::passes::<ENCODE>(passes, frames, n, md5) };
            return;
        }
        #[cfg(target_arch = "aarch64")]
        if frames.len() >= 64 && passes.len() > 1 && super::arm::available() {
            // SAFETY: the lengths and weights are in range.
            unsafe { super::arm::passes::<ENCODE>(passes, frames, n) };
            return;
        }
        let _ = (steady, md5);
        for p in passes {
            p.process::<ENCODE>(frames, n, 0);
        }
    }

    /// Undoes the prediction of a hybrid block's `frames`, and adds the same to their `exact`
    /// samples, where one channel is predicted from the other's exact ones.
    pub fn both<const N: usize>(&mut self, frames: &mut [[i32; 2]], exact: &mut [[i32; 2]]) {
        for (i, (x, y)) in frames.iter_mut().zip(exact).enumerate() {
            for k in 0..N {
                let c = if self.term == -2 { 1 - k } else { k };
                let h = &self.history[c];
                let pred = match self.term {
                    17 => h[0].wrapping_mul(2).wrapping_sub(h[1]),
                    18 => h[0].wrapping_mul(3).wrapping_sub(h[1]) >> 1,
                    1..=8 => h[i & 7],
                    -1 if c == 1 => y[0],
                    -2 if c == 0 => y[1],
                    _ => h[0],
                };
                y[c] = y[c].wrapping_add(apply(self.w[c], pred));
            }
            self.run::<false, true>(x, N, i, self.term);
        }
    }

    /// What it was, but without weights and history.
    pub fn cleared(&self) -> Self {
        Self { term: self.term, delta: self.delta, ..Self::default() }
    }
    /// What frame `i` of a hybrid block is predicted from. Such files are only made without -1 and -2.
    #[inline(always)]
    fn from(&self, c: usize, i: usize) -> i32 {
        let h = &self.history[c];
        match self.term {
            17 => h[0].wrapping_mul(2).wrapping_sub(h[1]),
            18 => h[0].wrapping_mul(3).wrapping_sub(h[1]) >> 1,
            1..=8 => h[i & 7],
            _ => h[0],
        }
    }
    /// Takes the prediction from frame `i` of a hybrid block, and gives it back.
    #[inline(always)]
    pub fn ahead<const N: usize>(&self, x: &mut [i32; 2], i: usize) -> [i32; 2] {
        let mut taken = [0; 2];
        for c in 0..N {
            taken[c] = apply(self.w[c], self.from(c, i));
            x[c] = x[c].wrapping_sub(taken[c]);
        }
        taken
    }
    /// Once it is known what became of frame `i`: adapts to that, and adds what was taken from it.
    #[inline(always)]
    pub fn learn<const N: usize>(&mut self, x: &mut [i32; 2], taken: [i32; 2], i: usize) {
        for c in 0..N {
            let pred = self.from(c, i);
            let sign = (x[c] ^ pred) >> 31;
            let w = &mut self.w[c];
            *w += if (x[c] != 0) & (pred != 0) { (self.delta ^ sign) - sign } else { 0 };
            if self.term < 0 {
                *w = (*w).clamp(-1024, 1024);
            }
            x[c] = x[c].wrapping_add(taken[c]);
            let h = &mut self.history[c];
            if self.term > 8 {
                h[1] = h[0];
                h[0] = x[c];
            } else if self.term > 0 {
                h[(i + self.term as usize) & 7] = x[c];
            }
        }
        if self.term < 0 {
            (self.history[0][0], self.history[1][0]) = (x[1], x[0]);
        }
    }

    /// The vectors' multiplications hold for weights under 2^20, which one moves towards by its
    /// delta a frame.
    fn steady(passes: &[Self], frames: usize) -> bool {
        let room = (1 << 20) - 8 * frames as i64;
        passes.iter().flat_map(|p| p.w).all(|w| (w.unsigned_abs() as i64) < room)
    }

    /// Runs each predictor over `frames`, which stay as they are. With `COST`, gives what their
    /// residuals would cost: see `search::cost`. With `SUM`, the sums of the weights after every
    /// frame, channel by channel.
    pub fn fan<const COST: bool, const SUM: bool>(passes: &mut [Self], frames: &[[i32; 2]], n: usize, limit: u32) -> Fan {
        #[cfg(target_arch = "x86_64")]
        if frames.len() >= 64 && passes.len() > 1 && Self::steady(passes, frames.len()) && super::x86::avx2() {
            // SAFETY: the processor has AVX2, and the lengths and weights are in range.
            return unsafe { super::x86::fan::<COST, SUM>(passes, frames, n, limit) };
        }
        #[cfg(target_arch = "aarch64")]
        if frames.len() >= 64 && passes.len() > 1 && super::arm::available() {
            // SAFETY: the lengths are in range, and it sees to the weights.
            if let Some(fan) = unsafe { super::arm::fan::<COST, SUM>(passes, frames, n, limit) } {
                return fan;
            }
        }
        let mut fan = Fan::default();
        let mut data = if COST { vec![[0; 2]; frames.len()] } else { Vec::new() };
        for (i, p) in passes.iter_mut().enumerate() {
            fan.sums[i] = p.apart::<SUM, COST>(frames, &mut data, n);
            if COST {
                fan.costs[i] = super::search::cost(&data, n, limit);
            }
        }
        fan
    }

    /// `process::<true>` over `data`, which stays as it is: with `STORE` the residuals go to `out`,
    /// which may be empty otherwise, and with `SUM` it gives the sums of the weights after every
    /// frame. What a predictor looks back at is still there in `data`, so nothing is kept but the
    /// weights.
    pub fn apart<const SUM: bool, const STORE: bool>(&mut self, data: &[[i32; 2]], out: &mut [[i32; 2]], n: usize) -> [i64; 2] {
        let begun = data.len().min(8);
        let mut head = [[0; 2]; 8];
        head[..begun].copy_from_slice(&data[..begun]);
        let mut sums = [0; 2];
        if SUM {
            sums = self.sums(&mut head[..begun], n);
        } else {
            self.process::<true>(&mut head[..begun], n, 0);
        }
        if STORE {
            out[..begun].copy_from_slice(&head[..begun]);
        }
        if data.len() <= 8 {
            return sums;
        }
        let still = STORE && !SUM && self.delta == 0 && self.w.iter().all(|w| w.unsigned_abs() < 1 << 20);
        macro_rules! each {
            ($($term:pat => $as:literal)*) => {
                match (self.term, n) {
                    $(($term, 1) if still => self.still::<1, $as>(data, out),
                      ($term, _) if still => self.still::<2, $as>(data, out),
                      ($term, 1) => self.rest::<SUM, STORE, 1, $as>(data, out, &mut sums),
                      ($term, _) => self.rest::<SUM, STORE, 2, $as>(data, out, &mut sums),)*
                    _ => unreachable!("validated predictor term"),
                }
            };
        }
        each!(17 => 17 18 => 18 -1 => -1 -2 => -2 -3 => -3 1..=8 => 1);
        for c in 0..n {
            for back in 1..=super::wave::reach(self.term) {
                self.set_sample(c, data.len(), back, data[data.len() - back][c]);
            }
        }
        sums
    }
    /// What `TERM` makes of the frame `x`, `a` and `b` being the two before it, and `far` the one
    /// that a delay goes back to.
    #[inline(always)]
    fn predicted<const TERM: i32>(x: [i32; 2], a: [i32; 2], b: [i32; 2], far: [i32; 2], c: usize) -> i32 {
        match TERM {
            17 => a[c].wrapping_mul(2).wrapping_sub(b[c]),
            18 => a[c].wrapping_mul(3).wrapping_sub(b[c]) >> 1,
            -1 if c == 1 => x[0],
            -2 if c == 0 => x[1],
            -3..=-1 => a[1 - c],
            _ => far[c],
        }
    }
    /// The frames from the ninth on, with the one before each, the one before that, and the one
    /// that a delay goes back to.
    #[inline(always)]
    fn from_ninth<'a>(&self, data: &'a [[i32; 2]]) -> impl Iterator<Item = [&'a [i32; 2]; 4]> {
        let from = |back: usize| data[8 - back..data.len() - back].iter();
        let far = if (1..=8).contains(&self.term) { self.term as usize } else { 1 };
        from(0).zip(from(1)).zip(from(2)).zip(from(far)).map(|(((x, a), b), far)| [x, a, b, far])
    }
    #[inline(never)]
    fn rest<const SUM: bool, const STORE: bool, const N: usize, const TERM: i32>(&mut self, data: &[[i32; 2]], out: &mut [[i32; 2]], sums: &mut [i64; 2]) {
        let (mut w, delta, mut sum) = (self.w, self.delta, *sums);
        let mut step = |[x, a, b, far]: [&[i32; 2]; 4]| {
            let mut y = *x;
            for c in 0..N {
                let pred = Self::predicted::<TERM>(*x, *a, *b, *far, c);
                y[c] = x[c].wrapping_sub(apply(w[c], pred));
                let sign = (y[c] ^ pred) >> 31;
                w[c] += if (y[c] != 0) & (pred != 0) { (delta ^ sign) - sign } else { 0 };
                if TERM < 0 {
                    w[c] = w[c].clamp(-1024, 1024);
                }
                if SUM {
                    sum[c] += w[c] as i64;
                }
            }
            y
        };
        if STORE {
            for (at, y) in self.from_ninth(data).zip(&mut out[8..]) {
                *y = step(at);
            }
        } else {
            for at in self.from_ninth(data) {
                step(at);
            }
        }
        (self.w, *sums) = (w, sum);
    }
    /// `rest` with weights that don't move, so that no frame waits for another.
    fn still<const N: usize, const TERM: i32>(&self, data: &[[i32; 2]], out: &mut [[i32; 2]]) {
        #[cfg(target_arch = "x86_64")]
        if super::x86::avx2() {
            #[target_feature(enable = "avx2")]
            unsafe fn wide<const N: usize, const TERM: i32>(p: &Pass, data: &[[i32; 2]], out: &mut [[i32; 2]]) {
                p.still_any::<N, TERM>(data, out)
            }
            // SAFETY: the processor has AVX2.
            return unsafe { wide::<N, TERM>(self, data, out) };
        }
        self.still_any::<N, TERM>(data, out)
    }
    #[inline(always)]
    fn still_any<const N: usize, const TERM: i32>(&self, data: &[[i32; 2]], out: &mut [[i32; 2]]) {
        let w = self.w;
        for ([x, a, b, far], out) in self.from_ninth(data).zip(&mut out[8..]) {
            let mut y = *x;
            for c in 0..N {
                let pred = Self::predicted::<TERM>(*x, *a, *b, *far, c);
                // `apply` in 32 bits, which holds for weights under 2^20.
                let low = (pred & 1023).wrapping_mul(w[c]).wrapping_add(512) >> 10;
                y[c] = x[c].wrapping_sub((pred >> 10).wrapping_mul(w[c]).wrapping_add(low));
            }
            *out = y;
        }
    }

    /// `process`, giving the sums of the weights after every frame.
    pub fn sums(&mut self, frames: &mut [[i32; 2]], n: usize) -> [i64; 2] {
        let mut sums = [0; 2];
        for (i, frame) in frames.chunks_mut(8).enumerate() {
            // A term of its own for the compiler, once for eight frames.
            macro_rules! each {
                ($($term:pat => $as:literal)*) => {
                    match (self.term, n) {
                        $(($term, 1) => self.sum::<1, $as>(frame, i * 8, &mut sums),
                          ($term, _) => self.sum::<2, $as>(frame, i * 8, &mut sums),)*
                        _ => unreachable!("validated predictor term"),
                    }
                };
            }
            each!(17 => 17 18 => 18 -1 => -1 -2 => -2 -3 => -3 1..=8 => 1);
        }
        sums
    }
    #[inline(always)]
    fn sum<const N: usize, const TERM: i32>(&mut self, frames: &mut [[i32; 2]], index: usize, sums: &mut [i64; 2]) {
        for (i, x) in frames.iter_mut().enumerate() {
            self.run::<true, true>(x, N, index + i, TERM);
            for (s, w) in sums.iter_mut().zip(self.w) {
                *s += w as i64;
            }
        }
    }

    pub fn weights(&self) -> [i32; 2] {
        self.w
    }
    pub fn set_weight(&mut self, c: usize, w: i32) {
        self.w[c] = w;
    }
    fn slot(&self, c: usize, next: usize, back: usize) -> (usize, usize) {
        match self.term {
            17 | 18 => (c, back - 1),
            1..=8 => (c, (next + self.term as usize - back) & 7),
            // Each channel holds the sample it predicts from, the other's.
            _ => (1 - c, 0),
        }
    }
    /// Channel `c`'s sample `back` frames before number `next`.
    pub fn sample(&self, c: usize, next: usize, back: usize) -> i32 {
        let (c, i) = self.slot(c, next, back);
        self.history[c][i]
    }
    pub fn set_sample(&mut self, c: usize, next: usize, back: usize, x: i32) {
        // Terms -1 and -2 never look at one channel's last sample. It stays 0, as WavPack
        // leaves it, since the encoder writes it to the file.
        if (self.term, c) == (-1, 0) || (self.term, c) == (-2, 1) {
            return;
        }
        let (c, i) = self.slot(c, next, back);
        self.history[c][i] = x;
    }

    // For delay predictors, term selects the common loop while self.term
    // remains the actual distance in the history ring.
    #[inline(always)]
    fn run<const ENCODE: bool, const MOVE: bool>(&mut self, x: &mut [i32; 2], n: usize, index: usize, term: i32) {
        let mut pcm = *x;
        for k in 0..n {
            let c = if term == -2 { 1 - k } else { k };
            let h = &mut self.history[c];
            let pred = match term {
                17 => h[0].wrapping_mul(2).wrapping_sub(h[1]),
                18 => h[0].wrapping_mul(3).wrapping_sub(h[1]) >> 1,
                1..=8 => h[index & 7],
                -1 if c == 1 => pcm[0],
                -2 if c == 0 => pcm[1],
                _ => h[0],
            };
            let w = &mut self.w[c];
            let prediction = apply(*w, pred);
            if ENCODE {
                x[c] = pcm[c].wrapping_sub(prediction);
            } else {
                pcm[c] = x[c].wrapping_add(prediction);
            }
            let residual = x[c];
            // Opposite signs subtract delta. This sign tends to be unpredictable,
            // so use a mask to negate delta and suppress updates on zero.
            let sign = (residual ^ pred) >> 31;
            let update = (self.delta ^ sign) - sign;
            if MOVE {
                *w += if (residual != 0) & (pred != 0) {
                    update
                } else {
                    0
                };
                if term < 0 {
                    *w = (*w).clamp(-1024, 1024);
                }
            }
            if term > 8 {
                h[1] = h[0];
                h[0] = pcm[c];
            } else if term > 0 {
                h[(index + self.term as usize) & 7] = pcm[c];
            }
        }
        if term < 0 {
            if term != -2 {
                self.history[0][0] = pcm[1];
            }
            if term != -1 {
                self.history[1][0] = pcm[0];
            }
        }
        if !ENCODE {
            *x = pcm;
        }
    }
}

use super::words::{exp, log};
fn store(w: i32) -> u8 {
    let w = w.clamp(-1024, 1024);
    ((w - ((w.max(0) + 64) >> 7) + 4) >> 3) as u8
}
pub(super) fn signed(x: i32) -> i32 {
    log(x.unsigned_abs()) as i32 * x.signum()
}

impl Pass {
    pub fn term(&self) -> i32 {
        self.term
    }
    pub fn delta(&self) -> i32 {
        self.delta
    }
    pub fn round(&mut self) {
        for w in &mut self.w {
            *w = weight(store(*w));
        }
        for x in self.history.iter_mut().flatten() {
            *x = exp(signed(*x));
        }
    }
    pub fn rotate(&mut self, frames: usize) {
        if (1..=8).contains(&self.term) {
            for h in &mut self.history {
                h.rotate_left(frames & 7);
            }
        }
    }
    /// `fan` as `forward` would run them.
    pub fn costs(passes: &[Self], data: &[[i32; 2]], n: usize, limit: u32) -> [u64; FAN] {
        let mut passes = passes.to_vec();
        for p in &mut passes {
            p.round();
        }
        Self::fan::<true, false>(&mut passes, data, n, limit).costs
    }
    pub fn forward(&mut self, data: &[[i32; 2]], out: &mut [[i32; 2]], n: usize) {
        self.round();
        self.apart::<false, true>(data, out, n);
        self.rotate(data.len());
    }
    /// `forward` for all of them, one after another.
    pub fn forward_all(passes: &mut [Self], data: &mut [[i32; 2]], n: usize, md5: &mut Deferred) {
        for p in passes.iter_mut() {
            p.round();
        }
        Self::chain::<true>(passes, data, n, Some(md5));
        for p in passes {
            p.rotate(data.len());
        }
    }
    /// Predictors to try on the same data, trained in reverse on the first 2048 frames. Only
    /// the first pass stores sample history, so every other pass has to start forward from zero.
    pub fn train(
        data: &[[i32; 2]],
        n: usize,
        terms: &[i32],
        delta: i32,
        first: bool,
        search: bool,
    ) -> Vec<Self> {
        let mut passes: Vec<_> = terms.iter().map(|&term| Self::untrained(term, delta, search)).collect();
        let prefix: Vec<_> = data[..data.len().min(TRAINING)].iter().rev().copied().collect();
        for _ in 0..TRAINING.div_ceil(prefix.len()) {
            for p in &mut passes {
                p.round();
            }
            Self::fan::<false, false>(&mut passes, &prefix, n, 0);
            for p in &mut passes {
                p.rotate(prefix.len());
            }
        }
        for p in &mut passes {
            p.trained(delta, first);
        }
        if delta == 0 {
            // Weights that won't move: the average of what they would have been with a delta of 1.
            let mut trials = passes.clone();
            for p in &mut trials {
                p.delta = 1;
                p.round();
            }
            let sums = Self::fan::<false, true>(&mut trials, data, n, 0).sums;
            for (p, sum) in passes.iter_mut().zip(sums) {
                // extra1.c uses an unsigned sample count, extra2.c a signed one.
                p.w = sum.map(|v| {
                    if n == 1 {
                        (v as u32 / data.len() as u32) as i32
                    } else {
                        (v / data.len() as i64) as i32
                    }
                });
            }
        }
        passes
    }
    fn untrained(term: i32, delta: i32, search: bool) -> Self {
        let delta = if search { (delta + 1).clamp(3, 7) } else { delta };
        Self { term, delta, ..Self::default() }
    }
    /// Whether `train_abreast` can be used for blocks of `frames`.
    pub fn abreast(frames: usize) -> bool {
        #[cfg(target_arch = "x86_64")]
        return frames >= TRAINING && super::x86::avx2();
        #[cfg(target_arch = "aarch64")]
        return frames >= TRAINING && super::arm::available();
        #[allow(unreachable_code)]
        {
            let _ = frames;
            false
        }
    }
    /// Chains of predictors, each with its delta (not 0) and the first `TRAINING` frames it is
    /// for, trained side by side: what `train` and `forward` give for one predictor after
    /// another. None if the numbers are too large for the vectors.
    pub fn train_abreast(chains: &[(&[i8], i32, Vec<[i32; 2]>)], n: usize, search: bool) -> Option<Vec<Vec<Self>>> {
        let depth = chains.iter().map(|c| c.0.len()).max().unwrap_or(0);
        // Each depth's results go eight rows above what they come from.
        let mut rows = vec![[[0i32; 2]; super::wave::ABREAST]; 8 * depth + TRAINING + 16];
        let mut base = 8 * depth + 8;
        for (lane, chain) in chains.iter().enumerate() {
            for (row, frame) in rows[base..].iter_mut().zip(&chain.2[..TRAINING]) {
                row[lane] = *frame;
            }
        }
        let mut trained: Vec<Vec<Self>> = chains.iter().map(|c| Vec::with_capacity(c.0.len())).collect();
        for i in 0..depth {
            // A chain that is done goes on with anything.
            let term = |terms: &[i8]| terms.get(i).map_or(1, |&t| if n == 1 && t < 0 { 1 } else { t as i32 });
            let mut passes: Vec<_> = chains.iter().map(|c| Self::untrained(term(c.0), c.1, search)).collect();
            if !Self::run_abreast::<true>(&mut passes, &mut rows, base + TRAINING - 1, n) {
                return None;
            }
            for (lane, p) in passes.iter_mut().enumerate() {
                let reach = super::wave::reach(p.term);
                for (c, back) in (0..n).flat_map(|c| (1..=reach).map(move |back| (c, back))) {
                    p.set_sample(c, TRAINING, back, rows[base + back - 1][lane][c]);
                }
                p.rotate(TRAINING);
                p.trained(chains[lane].1, i == 0);
            }
            for (chain, p) in trained.iter_mut().zip(&passes) {
                chain.push(p.clone());
            }
            if i + 1 == depth {
                break;
            }
            for (lane, p) in passes.iter_mut().enumerate() {
                p.round();
                let reach = super::wave::reach(p.term);
                for (c, back) in (0..n).flat_map(|c| (1..=reach).map(move |back| (c, back))) {
                    rows[base - back][lane][c] = p.sample(c, 0, back);
                }
            }
            if !Self::run_abreast::<false>(&mut passes, &mut rows, base, n) {
                return None;
            }
            base -= 8;
            rows[base + TRAINING..][..8].fill(Default::default());
        }
        for (chain, passes) in chains.iter().zip(&mut trained) {
            passes.truncate(chain.0.len());
        }
        Some(trained)
    }
    fn run_abreast<const BACK: bool>(passes: &mut [Self], rows: &mut [super::wave::Abreast], first: usize, n: usize) -> bool {
        // `abreast` says the processor has what it takes. Weights begin at no more than 1024 and
        // move by up to 7 a frame, and the rows are there.
        #[cfg(target_arch = "x86_64")]
        // SAFETY: as above.
        unsafe {
            super::x86::train::<BACK>(passes, rows, first, TRAINING, n);
            true
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: as above.
        unsafe {
            super::arm::train::<BACK>(passes, rows, first, TRAINING, n)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = (passes, rows, first, n);
            false
        }
    }
    /// Turns the history of a predictor trained in reverse round.
    fn trained(&mut self, delta: i32, first: bool) {
        let p = self;
        let term = p.term;
        p.delta = delta;
        if !first {
            p.history = [[0; 8]; 2];
            return;
        }
        for h in &mut p.history {
            if term > 8 {
                let predict = |a: i32, b: i32| {
                    if term == 17 {
                        a.wrapping_mul(2).wrapping_sub(b)
                    } else {
                        a.wrapping_mul(3).wrapping_sub(b) >> 1
                    }
                };
                let a = predict(h[0], h[1]);
                h[1] = predict(a, h[0]);
                h[0] = a;
            } else if term > 1 {
                h[..term as usize].reverse();
            }
        }
    }
    pub fn metadata(passes: &mut [Self], n: usize) -> [Vec<u8>; 3] {
        let mut terms = Vec::new();
        let mut weights = Vec::new();
        let mut samples = Vec::new();
        for (i, p) in passes.iter_mut().enumerate() {
            terms.push(((p.term + 5) | (p.delta << 5)) as u8);
            weights.extend(p.w[..n].iter().map(|&v| store(v)));
            if i != 0 {
                p.history = [[0; 8]; 2];
                continue;
            }
            let mut write = |x| samples.extend_from_slice(&(signed(x) as i16).to_le_bytes());
            if p.term > 8 {
                for h in &p.history[..n] {
                    write(h[0]);
                    write(h[1]);
                }
            } else {
                for k in 0..p.term.max(1) as usize {
                    for h in &p.history[..n] {
                        write(h[k]);
                    }
                }
            }
        }
        while weights.len() >= n && weights[weights.len() - n..].iter().all(|&v| v == 0) {
            weights.truncate(weights.len() - n);
        }
        [terms, weights, samples]
    }
}

#[cfg(test)]
mod tests {
    use super::Pass;
    use crate::flac::Md5;

    /// The vectors must do as the plain loops do, for every term, channel count and depth, with
    /// samples from silence to 31 bits.
    #[test]
    fn vectors_do_as_the_loops_do() {
        let mut x = 7u32;
        let mut next = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 1) as i32
        };
        for n in [1, 2] {
            let terms: Vec<i32> = if n == 2 { (-3..=-1).chain(1..=8).chain([17, 18]).collect() } else { (1..=8).chain([17, 18]).collect() };
            for (round, count) in (0..200).map(|i| (i, 1 + i % 16)) {
                let mut passes: Vec<Pass> = (0..count)
                    .map(|_| {
                        let mut p = Pass { term: terms[next() as usize % terms.len()], delta: next() >> 4 & 7, ..Pass::default() };
                        for c in 0..n {
                            p.w[c] = (next() >> 5) % 1025 - (next() >> 5) % 1025;
                            for back in 1..=super::super::wave::reach(p.term) {
                                p.set_sample(c, 0, back, next() >> 20);
                            }
                        }
                        p
                    })
                    .collect();
                let size = 31 - round as u32 % 31;
                let frames: Vec<[i32; 2]> = (0..64 + round * 5)
                    .map(|i| {
                        let mut v = || if i % 50 > 45 { 0 } else { (next() >> (31 - size)).wrapping_sub(1 << size >> 1) };
                        let l = v();
                        if n == 1 { [l, 0] } else { [l, v()] }
                    })
                    .collect();
                // The weights, and the samples that can still be asked for.
                let same = |a: &[Pass], b: &[Pass]| {
                    for (a, b) in a.iter().zip(b) {
                        assert_eq!(a.w, b.w, "term {}", a.term);
                        for (c, back) in (0..n).flat_map(|c| (1..=super::super::wave::reach(a.term)).map(move |b| (c, b))) {
                            let at = |p: &Pass| p.sample(c, frames.len(), back);
                            assert_eq!(at(a), at(b), "term {}", a.term);
                        }
                    }
                };
                // Side by side.
                let (mut one, mut all) = (passes.clone(), passes.clone());
                let limit = if round % 3 == 0 { size * 256 } else { 6912 };
                let fan = Pass::fan::<true, true>(&mut all, &frames, n, limit);
                for (i, p) in one.iter_mut().enumerate() {
                    let mut data = frames.clone();
                    assert_eq!(p.sums(&mut data, n), fan.sums[i], "term {}", p.term);
                    assert_eq!(super::super::search::cost(&data, n, limit), fan.costs[i], "term {}", p.term);
                }
                same(&one, &all);
                // One after another, there and back.
                let (mut one, mut all) = (passes.clone(), passes.clone());
                let (mut a, mut b) = (frames.clone(), frames.clone());
                for p in &mut one {
                    p.process::<true>(&mut a, n, 0);
                }
                // With 0 to 7 bytes a frame to hash, after some already hashed.
                let bytes: Vec<u8> = (0..frames.len() * (round % 8)).map(|i| (i * 7 + round) as u8).collect();
                let start = round * 5 % 70;
                let (mut whole, mut apart) = (Md5::new(), Md5::new());
                whole.update(&[1; 70][..start]);
                apart.update(&[1; 70][..start]);
                whole.update(&bytes);
                let mut md5 = apart.defer(&bytes);
                let blocks = md5.blocks();
                Pass::chain::<true>(&mut all, &mut b, n, Some(&mut md5));
                #[cfg(target_arch = "x86_64")]
                if super::super::x86::avx2() && count > 1 && blocks > 0 {
                    assert!(md5.blocks() < blocks, "nothing was hashed, round {round}");
                }
                let _ = blocks;
                drop(md5);
                assert_eq!(whole.finalize(), apart.finalize(), "MD5, round {round}");
                assert!(a == b, "encoding, round {round}");
                same(&one, &all);
                passes.reverse();
                let mut one = passes.clone();
                for p in &mut one {
                    p.process::<false>(&mut a, n, 0);
                }
                Pass::chain::<false>(&mut passes, &mut b, n, None);
                assert!(a == b && a == frames, "decoding, round {round}");
                same(&one, &passes);
            }
        }
    }

    #[test]
    fn trained_abreast_as_one_by_one() {
        use super::TRAINING;
        if !Pass::abreast(TRAINING) {
            return;
        }
        let mut x = 11u32;
        let mut next = move || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 1) as i32
        };
        for round in 0..48 {
            let n = 1 + round % 2;
            let count = 1 + round % 8;
            let work: Vec<(Vec<i8>, i32, Vec<[i32; 2]>)> = (0..count).map(|_| {
                let all = [-3, -2, -1, 1, 2, 3, 4, 5, 6, 7, 8, 17, 18];
                let terms = (0..1 + next() % 16).map(|_| all[next() as usize % all.len()]).collect();
                let size = 4 + round as u32 % 25;
                let mut at = [0i32; 2];
                let frames = (0..TRAINING).map(|_| {
                    for v in &mut at[..n] {
                        *v = (*v / 2).wrapping_add((next() >> (31 - size)) - (1 << size >> 1));
                    }
                    at
                }).collect();
                (terms, 1 + next() % 7, frames)
            }).collect();
            let chains: Vec<_> = work.iter().map(|w| (&w.0[..], w.1, w.2.clone())).collect();
            for search in [false, true] {
                // Too large for ARM's vectors, perhaps.
                let Some(trained) = Pass::train_abreast(&chains, n, search) else { continue };
                assert_eq!(trained.len(), count);
                for (chain, passes) in chains.iter().zip(&trained) {
                    let (mut data, mut out) = (chain.2.clone(), chain.2.clone());
                    assert_eq!(chain.0.len(), passes.len());
                    for (i, (&t, p)) in chain.0.iter().zip(passes).enumerate() {
                        let term = if n == 1 && t < 0 { 1 } else { t as i32 };
                        let one = Pass::train(&data, n, &[term], chain.1, i == 0, search).remove(0);
                        // The weights, and the samples that can be asked for.
                        let same = (one.term, one.delta, one.w) == (p.term, p.delta, p.w)
                            && (0..n).all(|c| (1..=super::super::wave::reach(term)).all(|back| one.sample(c, 0, back) == p.sample(c, 0, back)));
                        assert!(same, "term {term}, number {i}, round {round}");
                        one.clone().forward(&data, &mut out, n);
                        std::mem::swap(&mut data, &mut out);
                    }
                }
            }
        }
    }

    #[test]
    fn sizes_are_exact() {
        // Term 1 with no weight leaves the samples as they are: one more than last time each.
        for start in (0..1u32 << 18).step_by(4096).chain((18..27).map(|n| (1 << n) - 2048)).chain([(1 << 27) - 5000]) {
            let frames: Vec<[i32; 2]> = (0..4096).map(|i| [(start + i) as i32, -((start + i) as i32)]).collect();
            let mut passes = vec![Pass { term: 1, ..Pass::default() }; 2];
            let want: u64 = frames.iter().flatten().map(|x| crate::wavpack::words::log(x.unsigned_abs()) as u64).sum();
            assert_eq!(Pass::fan::<true, false>(&mut passes, &frames, 2, u32::MAX).costs[..2], [want; 2]);
        }
    }
}
