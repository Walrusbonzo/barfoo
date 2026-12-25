//! Filter selection from WavPack 5.9.0, extra1.c and extra2.c.
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
use super::{
    predict::{Pass, TRAINING},
    specs,
    wave::ABREAST,
    words::log,
};
use crate::flac::Deferred;
type Frame = [i32; 2];
#[derive(Default)]
pub(super) struct Search {
    best: usize,
    mask: usize,
    delta_decay: Option<f32>,
}
/// About how many 256ths of a bit the residuals take: `u64::MAX` if one is of `limit` or more.
pub(super) fn cost(data: &[Frame], n: usize, limit: u32) -> u64 {
    fn sum(samples: impl Iterator<Item = i32>, limit: u32) -> u64 {
        let mut bits = 0;
        for x in samples {
            let size = log(x.unsigned_abs());
            if size >= limit {
                return u64::MAX;
            }
            bits += size as u64;
        }
        bits
    }
    if n == 2 {
        sum(data.as_flattened().iter().copied(), limit)
    } else {
        sum(data.iter().map(|v| v[0]), limit)
    }
}
fn overhead(n: usize, term: i32, count: usize, hybrid: bool) -> u64 {
    if hybrid {
        return 0;
    }
    ((n * if term > 8 { 4 } else { 2 } + count * (n + 1)) as u64) << 11
}
fn transform(data: &[Frame], joint: bool) -> Vec<Frame> {
    let mut out = data.to_vec();
    if joint {
        for x in &mut out {
            x[0] -= x[1];
            x[1] += x[0] >> 1;
        }
    }
    out
}
struct Candidate {
    cost: u64,
    passes: Vec<Pass>,
    data: Vec<Frame>,
    joint: bool,
}
impl Candidate {
    fn trial(
        input: &[Frame],
        n: usize,
        terms: &[i8],
        delta: i32,
        joint: bool,
        limit: u32,
        search: bool,
        trained: Option<&[Pass]>,
        hybrid: bool,
        md5: &mut Deferred,
    ) -> Self {
        let mut data = transform(input, joint);
        let mut passes: Vec<Pass> = Vec::with_capacity(terms.len());
        // Training looks at no more than the start, unless the weights are to stay still, so
        // each predictor needs the ones before it to have done only that much.
        let untrained = if trained.is_some() { &[] } else { terms };
        if let Some(trained) = trained {
            passes.extend_from_slice(&trained[..terms.len()]);
        }
        let mut start = data[..if trained.is_some() {
            0
        } else if delta == 0 {
            data.len()
        } else {
            data.len().min(TRAINING)
        }]
            .to_vec();
        let mut next = vec![[0; 2]; start.len()];
        for &t in untrained {
            let term = if n == 1 && t < 0 { 1 } else { t as i32 };
            let p = Pass::train(&start, n, &[term], delta, passes.is_empty(), search);
            p[0].clone().forward(&start, &mut next, n);
            std::mem::swap(&mut start, &mut next);
            passes.extend(p);
        }
        Pass::forward_all(&mut passes.clone(), &mut data, n, md5);
        let cost = cost(&data, n, limit).saturating_add(overhead(
            n,
            terms.first().copied().unwrap_or(0) as i32,
            terms.len(),
            hybrid,
        ));
        Self {
            cost,
            passes,
            data,
            joint,
        }
    }

    // -hhx4 uses a single branch at each depth. Retain the best prefix
    // even when a longer chain stops improving the estimated coding cost.
    fn refine(&mut self, input: &[Frame], n: usize, limit: u32, initial_delta: i32, hybrid: bool, md5: &mut Deferred) {
        let depth = self.passes.len();
        let mut current = transform(input, self.joint);
        let mut next = vec![[0; 2]; current.len()];
        let mut score = cost(&current, n, u32::MAX);
        let mut prefix: Vec<Pass> = Vec::new();
        for i in 0..depth {
            let terms: Vec<i32> = [-3, -2, -1, 1, 2, 3, 4, 5, 6, 7, 8, 17, 18]
                .into_iter()
                .filter(|&term| !((n == 1 && term < 0) || (term == 17 && i + 1 < depth) || (hybrid && matches!(term, -1 | -2))))
                .collect();
            let trials = Pass::train(&current, n, &terms, initial_delta, i == 0, true);
            let costs = Pass::costs(&trials, &current, n, limit);
            // The first of the cheapest.
            let (total, p) = costs
                .into_iter()
                .zip(trials)
                .map(|(cost, p)| {
                    let over = overhead(n, prefix.first().map_or(p.term(), Pass::term), i + 1, hybrid);
                    (cost.saturating_add(over), p)
                })
                .reduce(|a, b| if b.0 < a.0 { b } else { a })
                .unwrap();
            if total >= score && total >= self.cost {
                break;
            }
            p.clone().forward(&current, &mut next, n);
            std::mem::swap(&mut current, &mut next);
            prefix.push(p);
            if total < self.cost {
                self.cost = total;
                self.passes.clone_from(&prefix);
                self.data.clone_from(&current);
            }
            if total >= score {
                break;
            }
            score = total;
        }
        let Some(first) = self.passes.first() else {
            return;
        };
        let delta = first.delta();
        let terms: Vec<_> = self.passes.iter().map(|p| p.term() as i8).collect();
        // A delta of 0 trains on the whole block, so not with the others.
        let near = (delta - 2..=delta + 2).filter(|&d| d != delta && (1..=7).contains(&d));
        let ready = Ready::new(input, n, true, near.map(|d| (d as usize, (self.joint, d, &terms[..]))).collect());
        for step in [-1, 1] {
            let mut d = delta + step;
            while (hybrid as i32..=7).contains(&d) {
                let candidate = Self::trial(input, n, &terms, d, self.joint, limit, true, ready.get(d as usize), hybrid, md5);
                if candidate.cost >= self.cost {
                    break;
                }
                *self = candidate;
                d += step;
            }
            if self.passes[0].delta() < delta {
                break;
            }
        }
    }
}

/// Chains of predictors trained together, by number.
#[derive(Default)]
struct Ready(Vec<(usize, Vec<Pass>)>);
impl Ready {
    fn new(input: &[Frame], n: usize, search: bool, chains: Vec<(usize, (bool, i32, &[i8]))>) -> Self {
        if chains.len() < 2 || !Pass::abreast(input.len()) {
            return Self::default();
        }
        let start = |joint| transform(&input[..TRAINING], n == 2 && joint);
        let work: Vec<_> = chains.iter().map(|&(_, (joint, delta, terms))| (terms, delta, start(joint))).collect();
        let trained = Pass::train_abreast(&work, n, search).unwrap_or_default();
        Self(chains.into_iter().map(|c| c.0).zip(trained).collect())
    }
    fn get(&self, number: usize) -> Option<&[Pass]> {
        self.0.iter().find(|r| r.0 == number).map(|r| &r.1[..])
    }
}

/// Where the search for a preset stands: the best so far, and what tells which is next.
#[derive(Clone, Copy)]
struct Step {
    best: usize,
    mask: usize,
}
impl Step {
    /// The preset to try next. This one is the best so far if that is cheaper.
    fn next(&mut self) -> usize {
        let mut index = self.best;
        while index == self.best {
            index = if self.mask == 0 {
                0
            } else {
                (self.best & (self.mask - 1)) | self.mask
            };
            self.mask = if self.mask == 0 {
                1
            } else {
                (self.mask << 1) & 255
            };
        }
        index
    }
    /// The next preset, and those likeliest to be tried after it, of `left` still to try. Which
    /// they are depends on how each does.
    fn ahead(self, left: usize) -> Vec<usize> {
        let mut found = Vec::new();
        let mut open = vec![(1.0, self, left)];
        while found.len() < ABREAST && !open.is_empty() {
            let likeliest = (0..open.len()).max_by(|&a, &b| f32::total_cmp(&open[a].0, &open[b].0)).unwrap();
            let (chance, mut step, left) = open.swap_remove(likeliest);
            let index = step.next();
            if !found.contains(&index) {
                found.push(index);
            }
            if left > 1 {
                // About three in ten are better than the best before.
                open.push((chance * 0.7, step, left - 1));
                open.push((chance * 0.3, Step { best: index, ..step }, left - 1));
            }
        }
        found
    }
}

impl Search {
    pub fn choose(
        &mut self,
        input: &[Frame],
        n: usize,
        quality: usize,
        mag: u32,
        reset: bool,
        hybrid: bool,
        md5: &mut Deferred,
    ) -> (Vec<Pass>, Vec<Frame>, bool) {
        if input.iter().all(|v| *v == [0; 2]) {
            return (Vec::new(), input.to_vec(), false);
        }
        let specs = match quality {
            0 => specs::FAST,
            1 => specs::DEFAULT,
            2 | 4 => specs::HIGH,
            _ => specs::VERY_HIGH,
        };
        // Hybrid files don't predict a channel from the other's sample of the same time.
        let mapped: Vec<(bool, i32, Vec<i8>)> = if hybrid {
            specs.iter().map(|s| (s.0, s.1, s.2.iter().map(|&t| if t < 0 { -3 } else { t }).collect())).collect()
        } else {
            Vec::new()
        };
        let spec = |i: usize| if hybrid { (mapped[i].0, mapped[i].1, &mapped[i].2[..]) } else { specs[i] };
        let limit = ((mag + 4) * 256).min(6912);
        if reset || quality == 5 {
            self.best = 0;
            self.mask = 0;
        }
        let count = match quality {
            4 => 2,
            5 => 9,
            _ => 1,
        };
        let mut winner: Option<Candidate> = None;
        let mut ready = Ready::default();
        for i in 0..count {
            let mut step = Step { best: self.best, mask: self.mask };
            if count > 1 && (i == 0 || ready.get({ step }.next()).is_none()) {
                let mut some = step.ahead(count - i.max(1));
                if i == 0 {
                    some.truncate(ABREAST - 1);
                    some.push(self.best);
                }
                ready = Ready::new(input, n, false, some.into_iter().map(|index| (index, spec(index))).collect());
            }
            let index = if i == 0 { self.best } else { step.next() };
            self.mask = step.mask;
            let (joint, delta, mut terms) = spec(index);
            let trial = loop {
                let t = Candidate::trial(input, n, terms, delta, n == 2 && joint, limit, false, ready.get(index), hybrid, md5);
                if t.cost != u64::MAX || terms.is_empty() {
                    break t;
                }
                terms = &terms[..terms.len() / 2];
            };
            if winner.as_ref().is_none_or(|w| trial.cost < w.cost) {
                self.best = index;
                winner = Some(trial);
            }
        }
        let mut chosen = winner.unwrap();
        if quality == 5 {
            // Keep the running adaptation rate even when the preset search restarts.
            let avg = self.delta_decay.unwrap_or(2.0) as f64;
            chosen.refine(input, n, limit, avg.round() as i32, hybrid, md5);
            if let Some(first) = chosen.passes.first() {
                self.delta_decay = Some(((avg * 2.0 + first.delta() as f64) / 3.0) as f32);
            }
        }
        (chosen.passes, chosen.data, chosen.joint)
    }
}
