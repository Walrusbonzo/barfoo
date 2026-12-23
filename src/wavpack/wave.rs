//! All of a block's predictors in one loop. Written for barfoo; the arithmetic is that of
//! `predict`, which follows WavPack 5.9.0 (see COPYING.WavPack).
//!
//! A predictor needs its own last result (when decoding) or its last weight (when encoding)
//! before it can go on, so one by itself mostly waits. Here they all advance together, each one
//! frame behind the one before it: at step `t`, predictor `p` does frame `t - p`, whose input the
//! one before it made in the last step. They share vectors, two channels each, and a step takes
//! about as long as one predictor's wait however many there are.
//!
//! The first and last frames, where only some of the predictors have work, go through the
//! ordinary loops of `predict`.
use super::predict::Pass;

/// Vectors of 32-bit lanes; two neighbours, a pair, are the channels of one predictor.
pub(super) trait Vector: Copy {
    const PAIRS: usize;
    /// Weights, and what is added to them, are kept shifted up by this much.
    const SCALE: u32 = 0;
    unsafe fn load(p: *const i32) -> Self;
    unsafe fn store(self, p: *mut i32);
    unsafe fn add(self, o: Self) -> Self;
    unsafe fn sub(self, o: Self) -> Self;
    unsafe fn and(self, o: Self) -> Self;
    unsafe fn or(self, o: Self) -> Self;
    /// `(self * w + 512) >> 10` as if in 64 bits, for weights under 2^20.
    unsafe fn apply(self, w: Self) -> Self;
    /// `self << n`, lane by lane, for `n` of 0 or 1.
    unsafe fn double(self, n: Self) -> Self;
    /// `self >> n`, lane by lane, for `n` of 0 or 1.
    unsafe fn halve(self, n: Self) -> Self;
    /// `self` with the sign of `a * b`, or 0 where either is 0.
    unsafe fn signed(self, a: Self, b: Self) -> Self;
    unsafe fn clamp(self, low: Self, high: Self) -> Self;
    /// The two channels of each pair exchanged.
    unsafe fn swap(self) -> Self;
    /// `o` where the mask is set.
    unsafe fn blend(self, o: Self, mask: Self) -> Self;
    /// Every pair moved up one place, the first taken from the last of `below`.
    unsafe fn slide(self, below: Self) -> Self;
    /// `frame` as the last pair; the others don't matter.
    unsafe fn enter(frame: *const [i32; 2]) -> Self;
    unsafe fn leave(self, frame: *mut [i32; 2]);
    /// A pair from each of these distances (in pairs) from `p`.
    unsafe fn gather(p: *const [i32; 2], at: &[isize]) -> Self;
    /// `frame` in every pair.
    unsafe fn all(frame: *const [i32; 2]) -> Self;
    /// `words::log` of the absolute values. Something of 6912 or more for 27 bits or more.
    unsafe fn size(self) -> Self;
    unsafe fn max(self, o: Self) -> Self;
    /// The `size` of both added up, and the larger of the two.
    #[inline(always)]
    unsafe fn sizes(self, o: Self) -> (Self, Self) {
        let (a, b) = (self.size(), o.size());
        (a.add(b), a.max(b))
    }
    /// `self + pred * w`, `w` being a weight, as `apply` has it.
    #[inline(always)]
    unsafe fn plus(self, pred: Self, w: Self) -> Self {
        self.add(pred.apply(w))
    }
    #[inline(always)]
    unsafe fn minus(self, pred: Self, w: Self) -> Self {
        self.sub(pred.apply(w))
    }
    /// The weight `self` after a frame: `delta` further, or back where the signs differ.
    #[inline(always)]
    unsafe fn moved(self, delta: Self, a: Self, b: Self) -> Self {
        self.add(delta.signed(a, b))
    }
    /// A weight as it is.
    #[inline(always)]
    unsafe fn unscaled(self) -> Self {
        self
    }
    /// The predictions of terms 1, 17 and 18 from the last sample and what it rose by.
    #[inline(always)]
    unsafe fn near(self, rise: Self, near: Self, slope: Self, half: Self) -> Self {
        self.double(half).and(near).add(rise.and(slope)).halve(half)
    }
    /// See `steps`, for a processor that has a better way.
    #[inline(always)]
    unsafe fn steps<const G: usize, const ENCODE: bool, const CROSS: bool>(s: &mut State, frame: *mut [i32; 2], count: usize) {
        steps::<Self, G, ENCODE, CROSS>(s, frame, count)
    }
}

/// The most lanes: 16 predictors, two channels.
pub(super) const LANES: usize = 32;
pub(super) type Row = [i32; LANES];
/// Rows of history kept in one piece before the last eight move to the front again.
pub(super) const ROWS: usize = 128;

#[repr(C, align(64))]
pub(super) struct State {
    /// The last result of each predictor, which is the next one's input.
    pub out: Row,
    pub weight: Row,
    pub delta: Row,
    /// Lanes that predict from the last sample: terms 1, 17 and 18.
    pub near: Row,
    /// Lanes that add its difference from the one before: terms 17 and 18.
    pub slope: Row,
    /// 1 for term 18, which is half of twice the sample and that: wrapped as WavPack does.
    pub half: Row,
    /// Lanes that predict from the other channel's last sample.
    pub cross: Row,
    /// Lanes that predict from the other channel's sample of the same frame.
    pub same: Row,
    /// The weights' limits.
    pub limit: Row,
    pub floor: Row,
    /// Lanes that predict from further back, and where from: pairs from the row being made.
    pub distant: Row,
    pub far: [isize; LANES / 2],
    pub rows: [Row; ROWS + 8],
    /// What the processor's own `steps` does on the way, if it does something.
    pub work: *mut (),
}

/// How many samples back a term goes.
pub(super) fn reach(term: i32) -> usize {
    if term > 8 { 2 } else { term.max(1) as usize }
}

/// `count` steps, the first of which takes in `frame`: rows 8 on are filled.
///
/// # Safety
/// The processor must have what `V` needs. There must be `count` frames there, and all those
/// before that the predictors are still at.
#[inline(always)]
pub(super) unsafe fn steps<V: Vector, const G: usize, const ENCODE: bool, const CROSS: bool>(s: &mut State, mut frame: *mut [i32; 2], count: usize) {
    let lanes = 2 * V::PAIRS;
    let get = |r: &Row| -> [V; G] { std::array::from_fn(|g| V::load(r.as_ptr().add(g * lanes))) };
    let (mut out, mut weight) = (get(&s.out), get(&s.weight));
    let (delta, near, slope, half) = (get(&s.delta), get(&s.near), get(&s.slope), get(&s.half));
    let (cross, same, distant) = (get(&s.cross), get(&s.same), get(&s.distant));
    let (floor, limit) = (get(&s.floor), get(&s.limit));
    let any = |r: &Row| -> [bool; G] { std::array::from_fn(|g| r[g * lanes..(g + 1) * lanes].iter().any(|&m| m != 0)) };
    let (across, old) = (any(&std::array::from_fn(|i| s.cross[i] | s.same[i])), any(&s.distant));
    for row in 8..8 + count {
        let row = s.rows.as_mut_ptr().add(row).cast::<i32>();
        let entering = V::enter(frame);
        for g in (0..G).rev() {
            let x = out[g].slide(if g == 0 { entering } else { out[g - 1] });
            let back = |n: usize| V::load(row.sub(n * LANES).add(g * lanes));
            let h = if ENCODE { back(1) } else { out[g] };
            let mut pred = h.near(h.sub(back(2)), near[g], slope[g], half[g]);
            if old[g] {
                pred = pred.or(V::gather(row.cast(), &s.far[g * V::PAIRS..(g + 1) * V::PAIRS]).and(distant[g]));
            }
            let across = CROSS && across[g];
            if across {
                pred = pred.or(h.swap().and(cross[g]));
            }
            let mut y;
            if ENCODE {
                if across {
                    pred = pred.or(x.swap().and(same[g]));
                }
                y = x.minus(pred, weight[g]);
                weight[g] = weight[g].moved(delta[g], y, pred);
                x.store(row.add(g * lanes));
            } else {
                y = x.plus(pred, weight[g]);
                if across {
                    // The channel that follows the other's sample of the same frame.
                    pred = pred.or(y.swap().and(same[g]));
                    y = y.blend(x.plus(pred, weight[g]), same[g]);
                }
                weight[g] = weight[g].moved(delta[g], x, pred);
                y.store(row.add(g * lanes));
            }
            if across {
                weight[g] = weight[g].clamp(floor[g], limit[g]);
            }
            out[g] = y;
        }
        out[G - 1].leave(frame.sub(G * V::PAIRS - 1));
        frame = frame.add(1);
    }
    for g in 0..G {
        out[g].store(s.out.as_mut_ptr().add(g * lanes));
        weight[g].store(s.weight.as_mut_ptr().add(g * lanes));
    }
}

/// Runs `passes` over `frames` with `G` vectors.
///
/// # Safety
/// The processor must have what `V` needs. `passes` must fit `G * V::PAIRS`, `frames` must
/// be longer than that, and no weight may reach 2^20 on the way. `work` is as `V::steps` wants it.
#[inline(always)]
pub(super) unsafe fn run<V: Vector, const G: usize, const ENCODE: bool, const CROSS: bool>(
    passes: &mut [Pass],
    frames: &mut [[i32; 2]],
    n: usize,
    work: *mut (),
) {
    let count = G * V::PAIRS;
    let total = frames.len();
    debug_assert!(passes.len() <= count && count < total && 2 * count <= LANES);
    for (p, pass) in passes.iter_mut().enumerate() {
        pass.process::<ENCODE>(&mut frames[..count - 1 - p], n, 0);
    }
    let mut s = State {
        out: [0; LANES],
        weight: [0; LANES],
        delta: [0; LANES],
        near: [0; LANES],
        slope: [0; LANES],
        half: [0; LANES],
        cross: [0; LANES],
        same: [0; LANES],
        limit: [i32::MAX; LANES],
        floor: [i32::MIN; LANES],
        distant: [0; LANES],
        // Predictors with no far term read their own last sample, and drop it.
        far: std::array::from_fn(|p| p as isize - LANES as isize / 2),
        rows: [[0; LANES]; ROWS + 8],
        work,
    };
    for p in 0..count {
        if p + 1 < count {
            [s.out[2 * p], s.out[2 * p + 1]] = frames[count - 2 - p];
        }
        let Some(pass) = passes.get(p) else { continue };
        let term = pass.term();
        // The number of the next frame this one does.
        let next = count - 1 - p;
        for c in 0..n {
            let i = 2 * p + c;
            s.weight[i] = pass.weights()[c] << V::SCALE;
            s.delta[i] = pass.delta() << V::SCALE;
            s.near[i] = -((term == 1 || term > 8) as i32);
            s.slope[i] = -((term > 8) as i32);
            s.half[i] = (term == 18) as i32;
            if term < 0 {
                let same = (term == -1 && c == 1) || (term == -2 && c == 0);
                s.same[i] = -(same as i32);
                s.cross[i] = -(!same as i32);
                (s.floor[i], s.limit[i]) = (-1024 << V::SCALE, 1024 << V::SCALE);
            }
            if !ENCODE && p + 1 == count {
                s.out[i] = pass.sample(c, next, 1);
            }
            for back in 1..=reach(term) {
                s.rows[8 - back][i] = pass.sample(c, next, back);
            }
        }
        if (2..=8).contains(&term) {
            s.far[p] = p as isize - term as isize * (LANES as isize / 2);
            s.distant[2 * p..2 * p + 2].fill(-1);
        }
    }
    let base = frames.as_mut_ptr();
    let mut t = count - 1;
    let mut steps = 0;
    while t < total {
        if steps != 0 {
            s.rows.copy_within(ROWS.., 0);
        }
        steps = ROWS.min(total - t);
        V::steps::<G, ENCODE, CROSS>(&mut s, base.add(t), steps);
        t += steps;
    }
    let filled = 8 + steps;
    for p in 1..count {
        frames[total - p] = [s.out[2 * p - 2], s.out[2 * p - 1]];
    }
    for (p, pass) in passes.iter_mut().enumerate() {
        let next = total - p;
        for c in 0..n {
            let i = 2 * p + c;
            pass.set_weight(c, s.weight[i] >> V::SCALE);
            for back in 1..=reach(pass.term()) {
                pass.set_sample(c, next, back, s.rows[filled - back][i]);
            }
        }
        pass.process::<ENCODE>(&mut frames[next..], n, next);
    }
}

/// `run` with as many vectors as the predictors need.
///
/// # Safety
/// As for `run`.
#[inline(always)]
pub(super) unsafe fn all<V: Vector, const ENCODE: bool>(passes: &mut [Pass], frames: &mut [[i32; 2]], n: usize, work: *mut ()) {
    let cross = passes.iter().any(|p| p.term() < 0);
    macro_rules! pick {
        ($($g:literal)*) => {
            match (passes.len().div_ceil(V::PAIRS), cross) {
                $(($g, false) => run::<V, $g, ENCODE, false>(passes, frames, n, work),
                  ($g, true) => run::<V, $g, ENCODE, true>(passes, frames, n, work),)*
                _ => unreachable!("at most 16 predictors"),
            }
        };
    }
    if V::PAIRS == 2 {
        pick!(1 2 3 4 5 6 7 8)
    } else if V::PAIRS == 4 {
        pick!(1 2 3 4)
    } else {
        pick!(1 2)
    }
}

/// `words::log` from a float's exponent and highest eight bits of fraction: their sum with
/// `(25 * a + b * f) >> 8`, where `f` is the lower four of the eight and the higher four choose
/// `a` and `b` from here. It is exact.
pub(super) const CURVE: [(u8, i8); 16] = [
    (5, 108), (69, 84), (123, 64), (162, 51), (194, 34), (215, 19), (226, 0), (226, 0),
    (227, -8), (219, -24), (202, -30), (182, -38), (156, -48), (124, -54), (87, -54), (49, -66),
];
/// `CURVE`'s `a`s and `b`s apart. Constants, as a closure in the loop isn't sure to be inlined.
pub(super) const CURVE_A: [u8; 16] = curve(0);
pub(super) const CURVE_B: [u8; 16] = curve(1);
const fn curve(part: usize) -> [u8; 16] {
    let (mut out, mut i) = ([0; 16], 0);
    while i < 16 {
        out[i] = if part == 0 { CURVE[i].0 } else { CURVE[i].1 as u8 };
        i += 1;
    }
    out
}

/// The most predictors `fan` takes.
pub(super) const FAN: usize = LANES / 2;

/// What `fan` gives for each predictor: with `COST`, what its residuals would cost (`u64::MAX` if
/// one reaches the limit); with `SUM`, the sums of its weights after every frame.
#[derive(Default)]
pub(super) struct Fan {
    pub costs: [u64; FAN],
    pub sums: [[i64; 2]; FAN],
}

/// Runs predictors side by side, all over the same frames, which stay as they are.
///
/// # Safety
/// The processor must have what `V` needs. `passes` must fit `G * V::PAIRS`, `frames` must be
/// at least 8, and no weight may reach 2^20 on the way.
#[inline(always)]
pub(super) unsafe fn fan<V: Vector, const G: usize, const COST: bool, const SUM: bool>(
    passes: &mut [Pass],
    frames: &[[i32; 2]],
    n: usize,
    limit: u32,
) -> Fan {
    let total = frames.len();
    let lanes = 2 * V::PAIRS;
    debug_assert!(passes.len() <= G * V::PAIRS && G * lanes <= LANES && total >= 8);
    let begun = 8 + total % 2;
    let Fan { mut costs, mut sums } = Fan::default();
    let [mut weight, mut delta, mut near, mut slope, mut half] = [[0i32; LANES]; 5];
    let [mut cross, mut same, mut distant] = [[0i32; LANES]; 3];
    let (mut floor, mut most) = ([i32::MIN; LANES], [i32::MAX; LANES]);
    let mut far = [-1isize; FAN];
    for (p, pass) in passes.iter_mut().enumerate() {
        // After eight frames whatever a predictor needs is in `frames`.
        let mut head = [[0; 2]; 9];
        let head = &mut head[..begun];
        head.copy_from_slice(&frames[..begun]);
        if SUM {
            sums[p] = pass.sums(head, n);
        } else {
            pass.process::<true>(head, n, 0);
        }
        if COST {
            costs[p] = super::search::cost(head, n, limit);
        }
        let term = pass.term();
        for c in 0..n {
            let i = 2 * p + c;
            weight[i] = pass.weights()[c] << V::SCALE;
            delta[i] = pass.delta() << V::SCALE;
            near[i] = -((term == 1 || term > 8) as i32);
            slope[i] = -((term > 8) as i32);
            half[i] = (term == 18) as i32;
            if term < 0 {
                let now = (term == -1 && c == 1) || (term == -2 && c == 0);
                same[i] = -(now as i32);
                cross[i] = -(!now as i32);
                (floor[i], most[i]) = (-1024 << V::SCALE, 1024 << V::SCALE);
            }
        }
        if (2..=8).contains(&term) {
            far[p] = -term as isize;
            distant[2 * p..2 * p + 2].fill(-1);
        }
    }
    let get = |r: &Row| -> [V; G] { std::array::from_fn(|g| V::load(r.as_ptr().add(g * lanes))) };
    let any = |r: &Row| -> [bool; G] { std::array::from_fn(|g| r[g * lanes..(g + 1) * lanes].iter().any(|&m| m != 0)) };
    let (across, back) = (any(&std::array::from_fn(|i| cross[i] | same[i])), any(&distant));
    let mut w = get(&weight);
    let (delta, near, slope, half) = (get(&delta), get(&near), get(&slope), get(&half));
    let (cross, same, distant) = (get(&cross), get(&same), get(&distant));
    let (floor, most) = (get(&floor), get(&most));
    let mut sum = get(&[0; LANES]);
    let (mut top, zero) = (sum, sum);
    let mut heavy = zero;
    // Two at a time, for the sizes.
    for t in (begun..total).step_by(2) {
        let mut before = zero;
        for i in 0..2 {
            let frame = frames.as_ptr().add(t + i);
            let (x, h) = (V::all(frame), V::all(frame.sub(1)));
            let rise = h.sub(V::all(frame.sub(2)));
            for g in 0..G {
                let mut pred = h.near(rise, near[g], slope[g], half[g]);
                if back[g] {
                    pred = pred.or(V::gather(frame, &far[g * V::PAIRS..(g + 1) * V::PAIRS]).and(distant[g]));
                }
                if across[g] {
                    pred = pred.or(h.swap().and(cross[g])).or(x.swap().and(same[g]));
                }
                let y = x.minus(pred, w[g]);
                w[g] = w[g].moved(delta[g], y, pred);
                if across[g] {
                    w[g] = w[g].clamp(floor[g], most[g]);
                }
                if SUM {
                    heavy[g] = heavy[g].add(w[g].unscaled());
                }
                if COST && i == 0 {
                    before[g] = y;
                } else if COST {
                    let (both, larger) = before[g].sizes(y);
                    sum[g] = sum[g].add(both);
                    top[g] = top[g].max(larger);
                }
            }
        }
        // Weights are under 2^20, so 1024 of them fit.
        if SUM && (t % 1024 < 2 || t + 2 == total) {
            let mut row = [0i32; LANES];
            for g in 0..G {
                std::mem::replace(&mut heavy[g], zero[g]).store(row.as_mut_ptr().add(g * lanes));
            }
            for (sum, x) in sums.as_flattened_mut().iter_mut().zip(row) {
                *sum += x as i64;
            }
        }
    }
    let mut rows = [[0i32; LANES]; 3];
    for g in 0..G {
        for (row, v) in rows.iter_mut().zip([w[g], sum[g], top[g]]) {
            v.store(row.as_mut_ptr().add(g * lanes));
        }
    }
    let [weight, sum, top] = rows;
    for (p, pass) in passes.iter_mut().enumerate() {
        for c in 0..n {
            let i = 2 * p + c;
            pass.set_weight(c, weight[i] >> V::SCALE);
            for back in 1..=reach(pass.term()) {
                pass.set_sample(c, total, back, frames[total - back][c]);
            }
            costs[p] = if COST && top[i] as u32 >= limit { u64::MAX } else { costs[p].saturating_add(sum[i] as u32 as u64) };
        }
    }
    Fan { costs, sums }
}

/// The most chains of predictors `train` takes.
pub(super) const ABREAST: usize = 8;
/// A frame of each chain's own.
pub(super) type Abreast = [[i32; 2]; ABREAST];

/// Runs predictors side by side, each over frames of its own: `count` of them, from row `first` on
/// or, with `BACK`, from there back. Whatever they look back at must be in the rows before (or
/// after). Without `BACK` the residuals are stored, eight rows further up. Only the weights of
/// `passes` change.
///
/// # Safety
/// The processor must have what `V` needs. `passes` must fit `G * V::PAIRS`, there must be eight
/// rows before the first and after the last, and no weight may reach 2^20 on the way.
#[inline(always)]
pub(super) unsafe fn train<V: Vector, const G: usize, const BACK: bool>(passes: &mut [Pass], rows: &mut [Abreast], first: usize, count: usize, n: usize) {
    let lanes = 2 * V::PAIRS;
    debug_assert!(passes.len() <= G * V::PAIRS && G * V::PAIRS <= ABREAST);
    debug_assert!(first >= 8 && if BACK { first + 8 < rows.len() && first + 1 >= count } else { first + count <= rows.len() });
    let [mut weight, mut delta, mut near, mut slope, mut half] = [[0i32; LANES]; 5];
    let [mut cross, mut same, mut distant] = [[0i32; LANES]; 3];
    let (mut floor, mut most) = ([i32::MIN; LANES], [i32::MAX; LANES]);
    let away = if BACK { ABREAST as isize } else { -(ABREAST as isize) };
    let mut far: [isize; ABREAST] = std::array::from_fn(|p| away + p as isize);
    for (p, pass) in passes.iter().enumerate() {
        let term = pass.term();
        for c in 0..n {
            let i = 2 * p + c;
            weight[i] = pass.weights()[c] << V::SCALE;
            delta[i] = pass.delta() << V::SCALE;
            near[i] = -((term == 1 || term > 8) as i32);
            slope[i] = -((term > 8) as i32);
            half[i] = (term == 18) as i32;
            if term < 0 {
                let now = (term == -1 && c == 1) || (term == -2 && c == 0);
                same[i] = -(now as i32);
                cross[i] = -(!now as i32);
                (floor[i], most[i]) = (-1024 << V::SCALE, 1024 << V::SCALE);
            }
        }
        if (2..=8).contains(&term) {
            far[p] = away * term as isize + p as isize;
            distant[2 * p..2 * p + 2].fill(-1);
        }
    }
    let get = |r: &Row| -> [V; G] { std::array::from_fn(|g| V::load(r.as_ptr().add(g * lanes))) };
    let any = |r: &Row| -> [bool; G] { std::array::from_fn(|g| r[g * lanes..(g + 1) * lanes].iter().any(|&m| m != 0)) };
    let (across, back) = (any(&std::array::from_fn(|i| cross[i] | same[i])), any(&distant));
    let mut w = get(&weight);
    let (delta, near, slope, half) = (get(&delta), get(&near), get(&slope), get(&half));
    let (cross, same, distant) = (get(&cross), get(&same), get(&distant));
    let (floor, most) = (get(&floor), get(&most));
    let mut row = rows.as_mut_ptr().add(first).cast::<[i32; 2]>();
    for _ in 0..count {
        for g in 0..G {
            let at = row.add(g * V::PAIRS);
            let (x, h) = (V::load(at.cast()), V::load(at.offset(away).cast()));
            let mut pred = h.near(h.sub(V::load(at.offset(2 * away).cast())), near[g], slope[g], half[g]);
            if back[g] {
                pred = pred.or(V::gather(row, &far[g * V::PAIRS..(g + 1) * V::PAIRS]).and(distant[g]));
            }
            if across[g] {
                pred = pred.or(h.swap().and(cross[g])).or(x.swap().and(same[g]));
            }
            let y = x.minus(pred, w[g]);
            w[g] = w[g].moved(delta[g], y, pred);
            if across[g] {
                w[g] = w[g].clamp(floor[g], most[g]);
            }
            if !BACK {
                y.store(row.sub(8 * ABREAST).add(g * V::PAIRS).cast());
            }
        }
        row = row.offset(-away);
    }
    for g in 0..G {
        w[g].store(weight.as_mut_ptr().add(g * lanes));
    }
    for (p, pass) in passes.iter_mut().enumerate() {
        for c in 0..n {
            pass.set_weight(c, weight[2 * p + c] >> V::SCALE);
        }
    }
}

/// `train` with as many vectors as the predictors need.
///
/// # Safety
/// As for `train`.
#[inline(always)]
pub(super) unsafe fn trains<V: Vector, const BACK: bool>(passes: &mut [Pass], rows: &mut [Abreast], first: usize, count: usize, n: usize) {
    macro_rules! pick {
        ($($g:literal)*) => {
            match passes.len().div_ceil(V::PAIRS) {
                $($g => train::<V, $g, BACK>(passes, rows, first, count, n),)*
                _ => unreachable!("at most 8 chains"),
            }
        };
    }
    if V::PAIRS == 2 {
        pick!(1 2 3 4)
    } else {
        pick!(1 2)
    }
}

/// `fan` with as many vectors as the predictors need.
///
/// # Safety
/// As for `fan`.
#[inline(always)]
pub(super) unsafe fn fans<V: Vector, const COST: bool, const SUM: bool>(passes: &mut [Pass], frames: &[[i32; 2]], n: usize, limit: u32) -> Fan {
    macro_rules! pick {
        ($($g:literal)*) => {
            match passes.len().div_ceil(V::PAIRS) {
                $($g => fan::<V, $g, COST, SUM>(passes, frames, n, limit),)*
                _ => unreachable!("at most 16 predictors"),
            }
        };
    }
    if V::PAIRS == 2 {
        pick!(1 2 3 4 5 6 7 8)
    } else if V::PAIRS == 4 {
        pick!(1 2 3 4)
    } else {
        pick!(1 2)
    }
}
