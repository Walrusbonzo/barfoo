//! Eight frames at once, for x86-64 CPUs with AVX2.
//!
//! Each bit of a frame waits for the one before it to come out of the arithmetic decoder, but
//! frames don't depend on each other. So the decoders of eight frames sit side by side in
//! vectors, a lane each, and every instruction does its work for all of them.
//!
//! The prediction is made as in `stretch`, a group of bits at a time, but with groups of eight:
//! when a group is complete, what it adds to the next 128 predictions is looked up in `Rows`.
//! The next group's own are made at once, and the others during it, a lane after every bit:
//! that fills the time the CPU spends waiting for the arithmetic decoder. Within a group, each
//! bit is added to the predictions that are left of it by multiplying: those are few, and the
//! same for all lanes.
//!
//! The arithmetic decoders fit in one AVX-512 vector. With two AVX2 vectors the numbers
//! are one place lower than in `Ac`, since AVX2 only compares signed ones.

use super::{DstDecoder, Start, AC_HISMAX, AC_QSTEP, LAGS, MAX_CHANNELS, PADDING};
use std::arch::x86_64::*;

/// How many frames.
pub(super) const LANES: usize = 8;
/// Bits in a group: a byte.
const GROUP: usize = 8;
/// The lanes of the 16-bit vectors that are in the first and the second 64-bit vector. In this
/// order it takes the fewest instructions to go from the one kind to the other.
const ORDER: [[usize; 4]; 2] = [[0, 1, 4, 5], [2, 3, 6, 7]];
/// The interval's highest bit with signed comparisons.
const TOP: u32 = 62;

/// For mono the next prediction immediately needs the bit just decoded. Keeping
/// the two halves separate is faster there, even when AVX-512 is available.
const fn full_width(wide: bool, channels: usize) -> bool {
    wide && channels > 1
}

/// What four bits, the newest lowest, add to the predictions from the next bit's on. Each row is
/// four cache lines: those of eight frames are more than a first-level cache holds.
#[derive(Clone)]
#[repr(C, align(64))]
struct Rows([[i16; LAGS]; 16]);

impl Rows {
    /// `coef`: the filter, starting with the coefficient for the newest bit.
    fn fill(&mut self, coef: &[i16; LAGS]) {
        let coef = |i: usize| coef.get(i).copied().unwrap_or(0);
        self.0[0] = std::array::from_fn(|m| -(0..4).map(|i| coef(m + i)).sum::<i16>());
        for bits in 1..16usize {
            let newest = bits.trailing_zeros() as usize;
            let without = self.0[bits & (bits - 1)];
            self.0[bits] = std::array::from_fn(|m| without[m] + 2 * coef(m + newest));
        }
    }
}

/// What the loop works on, by channel and lane.
#[repr(C, align(64))]
struct Work {
    /// The probability tables in use, shifted up by 24. One extra entry lets
    /// `from_four!` read eight bytes even at the last index.
    p: [[[u32; AC_HISMAX + 1]; LANES]; MAX_CHANNELS],
    /// Predictions from the groups before the last. The first eight are due now.
    sums: [[[i16; LAGS]; LANES]; MAX_CHANNELS],
    /// `[channel][distance]`: the coefficients for the bits up to seven back.
    near: [[[i16; LANES]; GROUP]; MAX_CHANNELS],
    rows: [[*const Rows; LANES]; MAX_CHANNELS],
    /// The last group's bits, the newest lowest.
    last: [[u16; LANES]; MAX_CHANNELS],
    /// Up to where every bit has an even chance.
    even: [[usize; LANES]; MAX_CHANNELS],
    /// Number of coefficients in each active filter.
    order: [[usize; LANES]; MAX_CHANNELS],
    /// Each lane's fixed probability, or zero if the table varies. Valid
    /// probabilities are in 1..=128 before shifting.
    fixed: [[i64; LANES]; MAX_CHANNELS],
    /// Every lane in the channel can skip the lookup.
    constant: [bool; MAX_CHANNELS],
    /// The filter and the probability table in use.
    held: [[Option<(usize, usize)>; LANES]; MAX_CHANNELS],
}

pub(super) struct Many {
    work: Box<Work>,
    /// Every lane's filters.
    rows: Vec<Vec<Rows>>,
    /// Where the output of a lane goes that has no frame of its own.
    spare: Vec<u8>,
    /// Whether the CPU has the parts of AVX-512 that help.
    pub(super) wide: bool,
}

/// A frame: the decoder that has read its header, where that ended, and where the bits go.
pub(super) type Frame<'a> = (&'a mut DstDecoder, Start, &'a mut [u8]);

/// Addresses and the arithmetic decoders, when the loop starts.
struct Lanes {
    a: [i64; LANES],
    v: [i64; LANES],
    valid: [i64; LANES],
    next: [i64; LANES],
    last: [i64; LANES],
    out: [*mut u8; LANES],
}

impl Many {
    /// None if this CPU can't.
    pub(super) fn new() -> Option<Many> {
        let can = is_x86_feature_detected!("avx2");
        can.then(|| Many {
            // Safety: numbers, null pointers and `None`s of all zeros are valid; `held` is set
            // before every use.
            work: unsafe {
                let mut work = Box::<Work>::new_uninit();
                work.as_mut_ptr().write_bytes(0, 1);
                (&raw mut (*work.as_mut_ptr()).held).write([[None; LANES]; MAX_CHANNELS]);
                work.assume_init()
            },
            rows: vec![Vec::new(); LANES],
            spare: Vec::new(),
            wide: is_x86_feature_detected!("avx512bw") && is_x86_feature_detected!("avx512cd") && is_x86_feature_detected!("avx512vl"),
        })
    }

    /// Break-even batch size. The single-frame loop can overlap more of the
    /// predictions as the channel count grows.
    pub(super) fn minimum(&self, channels: usize) -> usize {
        match channels {
            1 | 2 => 4,
            3 => 5,
            _ if self.wide => 5,
            _ => 6,
        }
    }

    /// Decodes the bits of one to eight frames of the same number of channels and length.
    pub(super) fn decode(&mut self, frames: &mut [Frame]) {
        let (channels, frame_len) = (frames[0].0.channels, frames[0].0.frame_len);
        let total = channels * frame_len;
        assert!((1..=LANES).contains(&frames.len()) && (1..=MAX_CHANNELS).contains(&channels));
        self.spare.resize(total, 0);
        let mut lanes = Lanes { a: [0; LANES], v: [0; LANES], valid: [0; LANES], next: [0; LANES], last: [0; LANES], out: [self.spare.as_mut_ptr(); LANES] };
        let down = u32::from(!full_width(self.wide, channels));
        let rows = &mut self.rows[..frames.len()];
        for lane in 0..LANES {
            // Lanes left over do the first frame again and share its filter rows.
            let of = if lane < frames.len() { lane } else { 0 };
            let (dst, start, out) = &mut frames[of];
            assert!(dst.channels == channels && dst.frame_len == frame_len && out.len() >= total);
            // Refills expect fewer than 64 bits. Read the last byte again if necessary.
            let (valid, byte) = if start.valid == 64 { (56, start.byte - 1) } else { (start.valid, start.byte) };
            lanes.a[lane] = (start.a >> down) as i64;
            lanes.v[lane] = (start.v >> down) as i64;
            lanes.valid[lane] = valid as i64;
            let code = dst.padded.as_ptr().expose_provenance();
            lanes.next[lane] = (code + byte) as i64;
            const { assert!(PADDING >= 8) };
            lanes.last[lane] = (code + dst.padded.len() - 8) as i64;
            if let Some(rows) = rows.get_mut(lane) {
                lanes.out[lane] = out.as_mut_ptr();
                if rows.len() < dst.filters {
                    rows.resize(dst.filters, Rows([[0; LAGS]; 16]));
                }
                for (rows, coef) in rows.iter_mut().zip(&dst.coef[..dst.filters]) {
                    rows.fill(coef);
                }
            }
            for ch in 0..channels {
                self.work.held[ch][lane] = None;
                self.work.even[ch][lane] = if dst.half_prob[ch] { dst.pred_order[dst.fseg.table[ch][0] as usize] } else { 0 };
            }
        }
        let decoders: [&DstDecoder; LANES] = std::array::from_fn(|lane| &*frames[if lane < frames.len() { lane } else { 0 }].0);
        macro_rules! go {
            ($($n:literal)*) => {
                // Safety: `new` has found the features. Every `out` has room for the frame, and
                // every `next` is in a buffer with eight bytes from `last` on.
                match channels {
                    $($n if self.wide => unsafe { run_avx512::<$n>(&mut self.work, rows, &decoders, lanes) },
                      $n => unsafe { run_avx2::<$n>(&mut self.work, rows, &decoders, lanes) },)*
                    _ => unreachable!(),
                }
            };
        }
        go!(1 2 3 4 5 6);
    }
}

impl Work {
    /// Puts the tables in place that each lane needs from byte `byte` of the frame on.
    /// Gives the next byte at which some may change.
    ///
    /// # Safety
    /// The bytes before that one are in `out`.
    #[inline(never)]
    unsafe fn set_tables(&mut self, rows: &[Vec<Rows>], decoders: &[&DstDecoder; LANES], out: &[*mut u8; LANES], byte: usize) -> usize {
        let mut next = usize::MAX;
        for (lane, dst) in decoders.iter().enumerate() {
            let channels = dst.channels;
            for ch in 0..channels {
                for seg in [&dst.fseg, &dst.pseg] {
                    let mut end = 0;
                    for length in &seg.length[ch][..seg.count[ch] - 1] {
                        end += (seg.resolution * length) as usize;
                        if end > byte {
                            next = next.min(end);
                            break;
                        }
                    }
                }
                let (filter, table) = (dst.fseg.table_at(ch, byte * 8), dst.pseg.table_at(ch, byte * 8));
                let held = self.held[ch][lane].replace((filter, table));
                if held.is_none_or(|held| held.1 != table) {
                    let (p, last) = (&dst.p_one[table], dst.ptable_len[table] - 1);
                    self.p[ch][lane] = std::array::from_fn(|i| p[i.min(last)] << 24);
                    self.fixed[ch][lane] = if p[..=last].iter().all(|&v| v == p[0]) { (p[0] as i64) << 24 } else { 0 };
                }
                if held.is_none_or(|held| held.0 != filter) {
                    let rows = &rows.get(lane).unwrap_or(&rows[0])[filter];
                    self.rows[ch][lane] = rows;
                    self.order[ch][lane] = dst.pred_order[filter];
                    for (distance, near) in self.near[ch].iter_mut().enumerate().skip(1) {
                        near[lane] = dst.coef[filter][distance - 1];
                    }
                    // The predictions from the 128 bits before, which start as 0, 1, 0, 1...
                    // back from the newest. The last eight are still to be added.
                    let sums = &mut self.sums[ch][lane];
                    sums.fill(0);
                    for back in 1..LAGS / 8 {
                        let bits = if back < byte { unsafe { *out[lane].add((byte - 1 - back) * channels + ch) } } else { 0xaa } as usize;
                        for (bits, from) in [(bits & 15, back * 8), (bits >> 4, back * 8 + 4)] {
                            for (sum, add) in sums.iter_mut().zip(&rows.0[bits][from..]) {
                                *sum = sum.wrapping_add(*add);
                            }
                        }
                    }
                }
            }
        }
        for ch in 0..decoders[0].channels {
            self.constant[ch] = !self.fixed[ch].contains(&0);
        }
        next
    }
}

// Nothing below has a closure with vector instructions in it: the compiler doesn't always put
// those in place, and one call for every bit halves the speed.

/// Two vectors of the lanes' numbers, in `ORDER`.
macro_rules! in_order {
    ($x:expr) => {{
        let x: &[i64; LANES] = $x;
        let [[a, b, c, d], [e, f, g, h]] = ORDER;
        [_mm256_setr_epi64x(x[a], x[b], x[c], x[d]), _mm256_setr_epi64x(x[e], x[f], x[g], x[h])]
    }};
}
/// The 64-bit numbers at four addresses.
macro_rules! from_four {
    ($a:expr, $b:expr, $c:expr, $d:expr) => {{
        let low = _mm_loadh_pd(_mm_load_sd($a), $b);
        let high = _mm_loadh_pd(_mm_load_sd($c), $d);
        _mm256_castpd_si256(_mm256_set_m128d(high, low))
    }};
}

/// The arithmetic decoders, in `ORDER`: as in `Ac`, and the addresses of the code's next byte
/// and of the last place to read eight from.
struct State {
    a: [__m256i; 2],
    v: [__m256i; 2],
    valid: [__m256i; 2],
    next: [__m256i; 2],
    last: [__m256i; 2],
}

/// A byte of every channel in every lane while it is decoded.
struct Group<const C: usize> {
    /// Its number in the frame.
    byte: usize,
    /// What its bits are predicted from, with the bits so far.
    predictions: [[__m128i; GROUP]; C],
    bits: [__m128i; C],
    /// The rows of the group before.
    rows: [[[*const i16; 2]; LANES]; C],
}

/// `run` for CPUs with AVX2.
///
/// # Safety
/// As for `run`.
#[target_feature(enable = "avx2")]
unsafe fn run_avx2<const C: usize>(work: &mut Work, rows: &[Vec<Rows>], decoders: &[&DstDecoder; LANES], lanes: Lanes) {
    unsafe { run::<C, false>(work, rows, decoders, lanes) };
}

/// `run` for CPUs with AVX-512.
///
/// # Safety
/// As for `run`.
#[target_feature(enable = "avx2,avx512f,avx512bw,avx512cd,avx512vl")]
unsafe fn run_avx512<const C: usize>(work: &mut Work, rows: &[Vec<Rows>], decoders: &[&DstDecoder; LANES], lanes: Lanes) {
    unsafe { run::<C, true>(work, rows, decoders, lanes) };
}

/// # Safety
/// The CPU has AVX2 and, with `WIDE`, the parts of AVX-512 that `Many::new` asks for.
/// Every lane's `out` has room for a frame, and its `next` is in a buffer with eight bytes from `last` on. The decoders have `C` channels.
#[inline(always)]
unsafe fn run<const C: usize, const WIDE: bool>(work: &mut Work, rows: &[Vec<Rows>], decoders: &[&DstDecoder; LANES], lanes: Lanes) {
    let mut s = State { a: in_order!(&lanes.a), v: in_order!(&lanes.v), valid: in_order!(&lanes.valid), next: in_order!(&lanes.next), last: in_order!(&lanes.last) };
    let even = work.even[..C].iter().flatten().max().unwrap().div_ceil(GROUP);
    work.last = [[0xaa; LANES]; MAX_CHANNELS];
    let mut change = 0;
    for byte in 0..decoders[0].frame_len {
        unsafe {
            if byte == change {
                change = work.set_tables(rows, decoders, &lanes.out, byte);
            }
            // In mono the very next bit needs this prediction. Select the
            // constant-table loop here to keep the test out of each bit.
            if byte < even {
                group::<C, true, WIDE, false>(work, &mut s, &lanes.out, byte);
            } else if C == 1 && work.constant[0] {
                group::<C, false, WIDE, true>(work, &mut s, &lanes.out, byte);
            } else {
                group::<C, false, WIDE, false>(work, &mut s, &lanes.out, byte);
            }
        }
    }
}

/// Decodes byte `byte` of every channel in every lane.
/// `EVEN` handles the half-probability lead-in. `FIXED` is
/// the mono loop with a constant probability in each lane.
///
/// # Safety
/// As for `run`, with `byte` below the frame's length.
#[inline(always)]
unsafe fn group<const C: usize, const EVEN: bool, const WIDE: bool, const FIXED: bool>(work: &mut Work, s: &mut State, out: &[*mut u8; LANES], byte: usize) {
    let zero = _mm_setzero_si128();
    let mut g = Group::<C> { byte, predictions: [[zero; GROUP]; C], bits: [zero; C], rows: [[[std::ptr::null(); 2]; LANES]; C] };
    for ch in 0..C {
        let mut lanes = [zero; LANES];
        for lane in 0..LANES {
            let bits = work.last[ch][lane] as usize;
            // Safety: the rows are as `set_tables` left them, and the predictions
            // inside the sums. The older bits' row is due four places further on.
            unsafe {
                let all = work.rows[ch][lane];
                let rows = [(&raw const (*all).0[bits & 15]).cast::<i16>(), (&raw const (*all).0[bits >> 4]).cast::<i16>()];
                g.rows[ch][lane] = rows;
                let sum = _mm_loadu_si128(work.sums[ch][lane].as_ptr().cast());
                lanes[lane] = _mm_add_epi16(_mm_add_epi16(sum, _mm_load_si128(rows[0].cast())), _mm_loadu_si128(rows[1].add(4).cast()));
            }
        }
        g.predictions[ch] = transpose(lanes);
    }
    unsafe {
        step::<C, EVEN, 0, WIDE, FIXED>(work, s, &mut g);
        step::<C, EVEN, 1, WIDE, FIXED>(work, s, &mut g);
        step::<C, EVEN, 2, WIDE, FIXED>(work, s, &mut g);
        step::<C, EVEN, 3, WIDE, FIXED>(work, s, &mut g);
        step::<C, EVEN, 4, WIDE, FIXED>(work, s, &mut g);
        step::<C, EVEN, 5, WIDE, FIXED>(work, s, &mut g);
        step::<C, EVEN, 6, WIDE, FIXED>(work, s, &mut g);
        step::<C, EVEN, 7, WIDE, FIXED>(work, s, &mut g);
    }
    for ch in 0..C {
        let bits: [u16; LANES] = unsafe { std::mem::transmute(_mm_and_si128(g.bits[ch], _mm_set1_epi16(0xff))) };
        work.last[ch] = bits;
        for lane in 0..LANES {
            // Safety: the byte is in the frame.
            unsafe { *out[lane].add(byte * C + ch) = bits[lane] as u8 };
        }
    }
}

/// Bit `K` of the group, for every channel.
///
/// # Safety
/// As for `group`.
#[inline(always)]
unsafe fn step<const C: usize, const EVEN: bool, const K: usize, const WIDE: bool, const FIXED: bool>(work: &mut Work, s: &mut State, g: &mut Group<C>) {
    for ch in 0..C {
        if (K * C + ch) % 6 == 0 {
            unsafe { refill::<C, WIDE>(s) };
        }
        let prediction = g.predictions[ch][K];
        let size = _mm_srli_epi16(_mm_abs_epi16(prediction), AC_QSTEP as i32);
        let index: [u16; LANES] = unsafe { std::mem::transmute(_mm_min_epu16(size, _mm_set1_epi16(AC_HISMAX as i16 - 1))) };
        let tables = &work.p[ch];
        let p = if EVEN {
            let mut p = [128 << 24; LANES];
            for lane in 0..LANES {
                if g.byte * GROUP + K >= work.even[ch][lane] {
                    p[lane] = tables[lane][index[lane] as usize] as i64;
                }
            }
            in_order!(&p)
        } else if FIXED || (C > 1 && work.constant[ch]) {
            in_order!(&work.fixed[ch])
        } else {
            macro_rules! p {
                ($half:literal, $i:literal) => {{
                    let lane = ORDER[$half][$i];
                    tables[lane].as_ptr().add(index[lane] as usize).cast::<f64>()
                }};
            }
            // Safety: each index is below AC_HISMAX and the extra entry makes the
            // unaligned 64-bit load fit. Both versions of mul_epu32 use only the
            // low 32 bits of each lane, ignoring the neighbouring probability.
            unsafe {
                [
                    from_four!(p!(0, 0), p!(0, 1), p!(0, 2), p!(0, 3)),
                    from_four!(p!(1, 0), p!(1, 1), p!(1, 2), p!(1, 3)),
                ]
            }
        };
        let right = if full_width(WIDE, C) {
            unsafe { bit_512(s, p) }
        } else {
            unsafe { bit_256::<WIDE>(s, p) }
        };
        // All ones for a 1. The sign says what was predicted, a 0 if negative, and that holds where
        // `right` is all ones.
        let bit = _mm_xor_si128(_mm_srai_epi16(prediction, 15), right);
        g.bits[ch] = _mm_sub_epi16(_mm_add_epi16(g.bits[ch], g.bits[ch]), bit);
        // 1 or -1.
        let sample = _mm_or_si128(_mm_xor_si128(bit, _mm_set1_epi16(-1)), _mm_set1_epi16(1));
        for later in K + 1..GROUP {
            let near = unsafe { _mm_load_si128(work.near[ch][later - K].as_ptr().cast()) };
            g.predictions[ch][later] = _mm_add_epi16(g.predictions[ch][later], _mm_sign_epi16(near, sample));
        }
        // Safety: the two rows for this lane are from the active filter.
        unsafe {
            // Coefficients past the filter order are zero. Each filter change
            // rebuilds the sums, so shorter filters can leave the tail alone.
            // The lanes are independent. Updating them in reverse order is
            // faster in the AVX2 mono loop on Zen 4.
            let lane = if C == 1 && !WIDE { LANES - 1 - K } else { K };
            let sums = &mut work.sums[ch][lane];
            let rows = g.rows[ch][lane];
            // Mono is faster without the length test. Keep the same extent
            // when probabilities change, as only a filter change resets sums.
            let order = if C == 1 { LAGS } else { work.order[ch][lane] };
            match order {
                1..=16 => add_rows::<WIDE, 16>(sums, rows),
                17..=32 => add_rows::<WIDE, 32>(sums, rows),
                33..=64 => add_rows::<WIDE, 64>(sums, rows),
                65..=96 => add_rows::<WIDE, 96>(sums, rows),
                _ => add_rows::<WIDE, LAGS>(sums, rows),
            }
        }
    }
}

/// Fills the code up to at least 56 bits. A bit uses up at most eight and looks at
/// twelve, so that lasts for six. Bits past the count are the code's own next ones,
/// which the next refill puts there again. Past the end, the zeros after the code
/// are read.
///
/// # Safety
/// `next` is in a buffer with eight bytes from `last` on.
#[inline(always)]
unsafe fn refill<const C: usize, const WIDE: bool>(s: &mut State) {
    let swap = _mm256_broadcastsi128_si256(_mm_setr_epi8(7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8));
    for i in 0..2 {
        let past = _mm256_cmpgt_epi64(s.next[i], s.last[i]);
        let from: [i64; 4] = unsafe { std::mem::transmute(_mm256_blendv_epi8(s.next[i], s.last[i], past)) };
        let from = [from[0] as usize as *const f64, from[1] as usize as _, from[2] as usize as _, from[3] as usize as _];
        // Safety: there are eight bytes from each.
        let code = unsafe { from_four!(from[0], from[1], from[2], from[3]) };
        let code = _mm256_shuffle_epi8(code, swap);
        let code = if full_width(WIDE, C) { code } else { _mm256_srli_epi64(code, 1) };
        s.v[i] = _mm256_or_si256(s.v[i], _mm256_srlv_epi64(code, s.valid[i]));
        let bytes = _mm256_srli_epi64(_mm256_sub_epi64(_mm256_set1_epi64x(63), s.valid[i]), 3);
        s.next[i] = _mm256_add_epi64(s.next[i], bytes);
        s.valid[i] = _mm256_add_epi64(s.valid[i], _mm256_slli_epi64(bytes, 3));
    }
}

/// `Ac::bit` for every lane: the probabilities are shifted up by 24. All ones for a
/// 1, in the order of the lanes.
///
/// # Safety
/// The CPU has the AVX-512 features checked in `Many::new`.
#[inline(always)]
unsafe fn bit_512(s: &mut State, p: [__m256i; 2]) -> __m128i {
    // State and the table loads are in two halves. Joining them keeps the lanes in ORDER.
    unsafe {
        let a: __m512i = std::mem::transmute(s.a);
        let v: __m512i = std::mem::transmute(s.v);
        let valid: __m512i = std::mem::transmute(s.valid);
        // The top four bits rounded by the fifth, shifted up by 28. The product
        // is shifted up by 52, just as in Ac.
        let fifth = _mm512_and_si512(_mm512_add_epi64(a, a), _mm512_set1_epi64(1 << 60));
        let high = _mm512_srli_epi64(_mm512_or_si512(a, fifth), 32);
        let p: __m512i = std::mem::transmute(p);
        let ap = _mm512_mul_epu32(_mm512_and_si512(high, _mm512_set1_epi64(15 << 28)), p);
        let h = _mm512_sub_epi64(a, ap);
        let one = _mm512_cmpgt_epu64_mask(h, v);
        let a = _mm512_mask_blend_epi64(one, ap, h);
        let v = _mm512_mask_sub_epi64(v, !one, v, h);
        let shift = _mm512_lzcnt_epi64(a);
        s.a = std::mem::transmute(_mm512_sllv_epi64(a, shift));
        s.v = std::mem::transmute(_mm512_sllv_epi64(v, shift));
        s.valid = std::mem::transmute(_mm512_sub_epi64(valid, shift));
        // Undo ORDER by swapping the middle pairs of 16-bit lanes.
        _mm_shuffle_epi32::<0xd8>(_mm_movm_epi16(one))
    }
}

/// As above, in two halves with signed comparisons.
#[inline(always)]
unsafe fn bit_256<const WIDE: bool>(s: &mut State, p: [__m256i; 2]) -> __m128i {
    let mut ones = [_mm256_setzero_si256(); 2];
    for i in 0..2 {
        let a = s.a[i];
        // The interval's top four bits, rounded up by the fifth, as bits 27 to 30 of
        // a 32-bit number. Times the probability that is the split.
        let fifth = _mm256_and_si256(_mm256_add_epi64(a, a), _mm256_set1_epi64x(1 << (TOP - 3)));
        let high = _mm256_srli_epi64(_mm256_or_si256(a, fifth), 32);
        let ap = _mm256_mul_epu32(_mm256_and_si256(high, _mm256_set1_epi64x(15 << (TOP - 3 - 32))), p[i]);
        let h = _mm256_sub_epi64(a, ap);
        let one = _mm256_cmpgt_epi64(h, s.v[i]);
        let a = _mm256_blendv_epi8(ap, h, one);
        let v = _mm256_sub_epi64(s.v[i], _mm256_andnot_si256(one, h));
        // Renormalise.
        let shift = if WIDE {
            // Safety: AVX-512CD is among the features.
            unsafe { _mm256_sub_epi64(_mm256_lzcnt_epi64(a), _mm256_set1_epi64x(63 - TOP as i64)) }
        } else {
            // Only the interval's top twelve bits can be set, so as a 32-bit float
            // its upper half is exact, and the exponent says where the first one is.
            let float = _mm256_castps_si256(_mm256_cvtepi32_ps(_mm256_srli_epi64(a, 32)));
            _mm256_sub_epi64(_mm256_set1_epi64x((127 + TOP - 32) as i64), _mm256_srli_epi64(float, 23))
        };
        s.a[i] = _mm256_sllv_epi64(a, shift);
        s.v[i] = _mm256_sllv_epi64(v, shift);
        s.valid[i] = _mm256_sub_epi64(s.valid[i], shift);
        ones[i] = one;
    }
    let ones = _mm256_castps_si256(_mm256_shuffle_ps(_mm256_castsi256_ps(ones[0]), _mm256_castsi256_ps(ones[1]), 0x88));
    _mm_packs_epi32(_mm256_castsi256_si128(ones), _mm256_extracti128_si256(ones, 1))
}

/// Add the last group's rows and advance the sums by one byte of DSD.
/// The first eight sums have already been consumed. Read eight places ahead
/// of each store, working forwards so no store overwrites a later load.
///
/// # Safety
/// The rows have `LAGS` numbers and are 16-byte aligned. The CPU has AVX2
/// and, for `WIDE`, AVX-512F and AVX-512BW.
#[inline(always)]
unsafe fn add_rows<const WIDE: bool, const LENGTH: usize>(sums: &mut [i16; LAGS], [newer, older]: [*const i16; 2]) {
    const { assert!(GROUP == 8 && LENGTH >= 16 && LENGTH <= LAGS && LENGTH % 16 == 0) };
    unsafe {
        let sums = sums.as_mut_ptr();
        let remaining = sums.add(GROUP);
        // The older bits' row is due four places further on.
        let (newer, older) = (newer.add(GROUP), older.add(GROUP + 4));
        let mut i = 0;
        if WIDE {
            while i + 32 <= LENGTH - 16 {
                let both = _mm512_add_epi16(_mm512_loadu_si512(newer.add(i).cast()), _mm512_loadu_si512(older.add(i).cast()));
                _mm512_storeu_si512(sums.add(i).cast(), _mm512_add_epi16(both, _mm512_loadu_si512(remaining.add(i).cast())));
                i += 32;
            }
        }
        while i < LENGTH - 16 {
            let both = _mm256_add_epi16(_mm256_loadu_si256(newer.add(i).cast()), _mm256_loadu_si256(older.add(i).cast()));
            _mm256_storeu_si256(sums.add(i).cast(), _mm256_add_epi16(both, _mm256_loadu_si256(remaining.add(i).cast())));
            i += 16;
        }
        // Nothing has been added to the last eight yet, and the older bits' row ends
        // inside them.
        let older = _mm_srli_si128(_mm_loadu_si128(older.sub(4).add(i).cast()), 8);
        _mm_storeu_si128(sums.add(i).cast(), _mm_add_epi16(_mm_load_si128(newer.add(i).cast()), older));
    }
}
/// Eight predictions of every lane to every lane's of eight predictions.
///
/// # Safety
/// The CPU has AVX2.
#[inline(always)]
unsafe fn transpose(x: [__m128i; 8]) -> [__m128i; 8] {
    macro_rules! four {
        ($a:expr, $b:expr, $c:expr, $d:expr) => {{
            let (l, h) = (_mm_unpacklo_epi32($a, $b), _mm_unpackhi_epi32($a, $b));
            let (m, i) = (_mm_unpacklo_epi32($c, $d), _mm_unpackhi_epi32($c, $d));
            (_mm_unpacklo_epi64(l, m), _mm_unpackhi_epi64(l, m), _mm_unpacklo_epi64(h, i), _mm_unpackhi_epi64(h, i))
        }};
    }
    let (a0, a1) = (_mm_unpacklo_epi16(x[0], x[1]), _mm_unpackhi_epi16(x[0], x[1]));
    let (b0, b1) = (_mm_unpacklo_epi16(x[2], x[3]), _mm_unpackhi_epi16(x[2], x[3]));
    let (c0, c1) = (_mm_unpacklo_epi16(x[4], x[5]), _mm_unpackhi_epi16(x[4], x[5]));
    let (d0, d1) = (_mm_unpacklo_epi16(x[6], x[7]), _mm_unpackhi_epi16(x[6], x[7]));
    let (p0, p1, p2, p3) = four!(a0, b0, c0, d0);
    let (p4, p5, p6, p7) = four!(a1, b1, c1, d1);
    [p0, p1, p2, p3, p4, p5, p6, p7]
}

/// Compare the overlapping vector updates with a separate copy of the old sums.
#[test]
fn advance_sums_in_place() {
    fn check<const LENGTH: usize>(wide: bool) {
        let mut rows = Rows([[0; LAGS]; 16]);
        rows.fill(&std::array::from_fn(|i| if i < LENGTH { (i * 79 % 511) as i16 - 255 } else { 0 }));
        let (newer, older) = (&rows.0[3], &rows.0[9]);
        let before = std::array::from_fn(|i| (i as i16).wrapping_mul(4093));
        for use_wide in [false, true] {
            if use_wide && !wide {
                continue;
            }
            let mut sums = before;
            let pair = [newer.as_ptr(), older.as_ptr()];
            // Safety: Many::new checked the CPU, and both rows are aligned and complete.
            unsafe {
                if use_wide {
                    add_rows::<true, LENGTH>(&mut sums, pair);
                } else {
                    add_rows::<false, LENGTH>(&mut sums, pair);
                }
            }
            for i in 0..LENGTH - GROUP {
                let j = i + GROUP;
                let old = if j < LENGTH - GROUP { before[j] } else { 0 };
                let want = old.wrapping_add(newer[j]).wrapping_add(older.get(j + 4).copied().unwrap_or(0));
                assert_eq!(sums[i], want, "length {LENGTH}, index {i}, wide {use_wide}");
            }
        }
    }
    if let Some(many) = Many::new() {
        check::<16>(many.wide);
        check::<32>(many.wide);
        check::<64>(many.wide);
        check::<96>(many.wide);
        check::<128>(many.wide);
    }
}
