//! Eight blocks of the fast mode at once, a lane of a vector each. The arithmetic is that of
//! `read_fast`. Only for x86-64: ARM's dividers are too slow for it.
//!
//! Its two divisions are made with 64-bit floating point numbers, which hold everything here
//! exactly. The range over a table's sum is multiplied by the sum's reciprocal: with a half added to
//! the range, the result is at least 1/81920 away from any whole number, and wrong by less than a
//! tenth of that. The other is a division, and two whole numbers of 32 bits can't have a quotient so
//! near a whole number that it is rounded to it.

use super::vector::{Lanes, Tables, L};
use super::FastReader;

/// From how many blocks on it is faster than two by turns.
pub(super) const LEAST: usize = 6;

/// What a table of probabilities adds up to.
#[derive(Clone, Copy, Default)]
#[repr(C, align(16))]
pub(super) struct Sum {
    /// 1 / total, or 0.
    pub inverse: f64,
    pub total: i32,
    /// Where the table's part of `text` starts.
    pub text: i32,
}

/// Zeros after each block's bytes, so that reading may run past them.
const PAST: usize = 8;

/// The blocks' tables, one after the other.
#[derive(Default)]
pub(super) struct Fast {
    /// 32 to a block.
    sums: Vec<Sum>,
    /// By block, table and byte: what comes before it in the table, and below that its own.
    shares: Vec<u32>,
    /// The byte for each value there can be.
    text: Vec<u8>,
    src: Vec<u8>,
}

pub(super) trait Divide: Tables {
    /// The unit and the value's place in the table, with the tables' sums and starts. Where the
    /// unit is 0 or the value past the table, that place isn't under the sum, both unsigned.
    unsafe fn divide(range: Self, value: Self, sums: *const Sum, which: &[i32; L]) -> (Self, Self, Self, Self);
    /// Four bytes from each address, the first lowest. `at` counts bytes.
    unsafe fn bytes_at(base: *const u8, at: &[i32; L]) -> Self;
    unsafe fn words_at(base: *const u32, at: &[i32; L]) -> Self;
    unsafe fn swap_bytes(self) -> Self;
    /// Shifts left by each lane's own number in `n`: 32 gives 0.
    unsafe fn left_by(self, n: Self) -> Self;
    /// Shifts right by 32 less each lane's own number, 0 to 32, and zeros in: 0 gives 0.
    unsafe fn right_by_rest(self, n: Self) -> Self;
    /// How many leading bits are 0, by whole bytes.
    unsafe fn zero_bytes(self) -> Self;
    unsafe fn least(self, b: Self) -> Self;
}

/// Decodes `len` bytes of each of `N` channels. False when a block is damaged; what it did is then
/// worth nothing.
///
/// # Safety
/// As for `Lanes`.
#[inline(always)]
pub(super) unsafe fn read<V: Divide, const N: usize>(blocks: &mut [FastReader; L], outs: &mut [&mut [u8]; L], len: usize, m: &mut Fast) -> bool {
    assert!(outs.iter().all(|o| o.len() >= len * N));
    m.sums.clear();
    m.sums.resize(32 * L, Sum::default());
    m.shares.resize(32 * 256 * L, 0);
    m.text.clear();
    m.src.clear();
    let [mut at, mut ends, mut masks, mut starts] = [[0i32; L]; 4];
    for (l, b) in blocks.iter().enumerate() {
        for (i, bin) in b.bins.iter().enumerate() {
            let inverse = if bin.total == 0 { 0.0 } else { 1.0 / bin.total as f64 };
            m.sums[l * 32 + i] = Sum { inverse, total: bin.total as i32, text: m.text.len() as i32 + bin.lookup as i32 };
            m.shares[(l * 32 + i) * 256..][..256].copy_from_slice(&bin.share);
        }
        masks[l] = b.bins.len() as i32 - 1;
        starts[l] = l as i32 * 32;
        m.text.extend_from_slice(&b.lookup);
        at[l] = (m.src.len() + b.r.at) as i32;
        m.src.extend_from_slice(b.r.src);
        ends[l] = m.src.len() as i32;
        m.src.extend_from_slice(&[0; PAST]);
    }
    m.text.extend_from_slice(&[0; 4]);
    macro_rules! gather {
        ($b:ident => $e:expr) => {{
            let mut v = [0; L];
            for (v, $b) in v.iter_mut().zip(blocks.iter()) {
                *v = $e as i32;
            }
            V::load(&v)
        }};
    }
    let mut low = gather!(b => b.r.low);
    let mut range = gather!(b => b.r.range);
    let mut value = gather!(b => b.r.value);
    let mut crc = gather!(b => b.crc);
    let mut last = [gather!(b => b.last[0]), gather!(b => b.last[1])];
    let (mut at, ends, masks, starts) = (V::load(&at), V::load(&ends), V::load(&masks), V::load(&starts));
    let ones = V::all(-1);
    let (sums, shares, text, src) = (m.sums.as_ptr(), m.shares.as_ptr(), m.text.as_ptr(), m.src.as_ptr());
    for i in 0..len {
        for c in 0..N {
            let table = last[c].and(masks).add(starts);
            let which = table.store();
            let (unit, place) = loop {
                let (unit, place, total, start) = V::divide(range, value, sums, &which);
                let bad = total.at_most(place);
                if !bad.any() {
                    break (unit, place.add(start));
                }
                // Rare, but not damage where the range has become too small: then the value is
                // whole again from here on.
                let (bad, total) = (bad.store(), total.store());
                let [mut a, mut v, mut r, mut w] = [at.store(), value.store(), range.store(), low.store()];
                let ends = ends.store();
                for l in 0..L {
                    if bad[l] != 0 {
                        if total[l] == 0 || r[l] as u32 / total[l] as u32 != 0 {
                            return false;
                        }
                        if ends[l] - a[l] >= 4 {
                            v[l] = i32::from_be_bytes(src.add(a[l] as usize).cast::<[u8; 4]>().read());
                            a[l] += 4;
                        } else {
                            v[l] = v[l].wrapping_add(w[l]);
                        }
                        (w[l], r[l]) = (0, -1);
                    }
                }
                (at, value, range, low) = (V::load(&a), V::load(&v), V::load(&r), V::load(&w));
            };
            let byte = V::bytes_at(text, &place.store()).and(V::all(255));
            let share = V::words_at(shares, &table.left::<8>().or(byte).store());
            let before = share.right_unsigned::<16>().mul(unit);
            low = low.add(before);
            value = value.sub(before);
            range = share.and(V::all(0xffff)).mul(unit).add(ones);
            // As `Reader::settle`. Past the end of a block there are zeros.
            let bits = low.xor(low.add(range)).zero_bytes();
            let next = V::bytes_at(src, &at.store()).swap_bytes();
            value = value.left_by(bits).or(next.right_by_rest(bits));
            low = low.left_by(bits);
            range = range.xor(ones).left_by(bits).xor(ones);
            at = at.add(bits.right_unsigned::<3>()).least(ends);
            crc = crc.add(crc).add(crc).add(byte);
            last[c] = byte;
            let byte = byte.store();
            for l in 0..L {
                // SAFETY: checked above.
                *outs[l].get_unchecked_mut(i * N + c) = byte[l] as u8;
            }
        }
    }
    let [low, range, value, crc, at] = [low, range, value, crc, at].map(|v| v.store());
    let last = last.map(|v| v.store());
    let ends = ends.store();
    for (l, b) in blocks.iter_mut().enumerate() {
        (b.r.low, b.r.range, b.r.value, b.crc) = (low[l] as u32, range[l] as u32, value[l] as u32, crc[l] as u32);
        b.r.at = b.r.src.len() - (ends[l] - at[l]) as usize;
        b.last = [last[0][l] as usize, last[1][l] as usize];
    }
    true
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    macro_rules! eight {
        ($p:expr) => {{
            macro_rules! two { ($l:expr) => {
                _mm_insert_epi32::<1>(_mm_cvtsi32_si128($p($l).cast::<i32>().read_unaligned()), $p($l + 1).cast::<i32>().read_unaligned())
            }; }
            macro_rules! four { ($l:expr) => { _mm_unpacklo_epi64(two!($l), two!($l + 2)) }; }
            _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(four!(0)), four!(4))
        }};
    }
    /// Whole numbers of 32 bits as floating point ones, with `$more` added.
    macro_rules! double {
        ($v:expr, $more:expr) => {{
            const MAGIC: f64 = (1u64 << 52) as f64;
            let v = _mm256_or_si256(_mm256_cvtepu32_epi64($v), _mm256_castpd_si256(_mm256_set1_pd(MAGIC)));
            _mm256_sub_pd(_mm256_castsi256_pd(v), _mm256_set1_pd(MAGIC - $more))
        }};
    }
    impl Divide for __m256i {
        #[inline(always)]
        unsafe fn divide(range: Self, value: Self, sums: *const Sum, which: &[i32; L]) -> (Self, Self, Self, Self) {
            macro_rules! pair { ($l:expr) => {{
                let one = |l: usize| sums.add(*which.get_unchecked(l) as usize).cast::<__m128i>();
                _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(_mm_load_si128(one($l))), _mm_load_si128(one($l + 4)))
            }}; }
            // Lanes 0 and 4, 1 and 5, and so on.
            let (a, b, c, d) = (pair!(0), pair!(1), pair!(2), pair!(3));
            let (ab, cd) = (_mm256_unpackhi_epi32(a, b), _mm256_unpackhi_epi32(c, d));
            let (total, start) = (_mm256_unpacklo_epi64(ab, cd), _mm256_unpackhi_epi64(ab, cd));
            // Lanes 0, 1, 4, 5 and 2, 3, 6, 7.
            let (x, y) = (_mm256_castsi256_pd(_mm256_unpacklo_epi64(a, b)), _mm256_castsi256_pd(_mm256_unpacklo_epi64(c, d)));
            let inverse = (_mm256_permute2f128_pd::<0x20>(x, y), _mm256_permute2f128_pd::<0x31>(x, y));
            macro_rules! half { ($v:expr) => { (_mm256_castsi256_si128($v), _mm256_extracti128_si256::<1>($v)) }; }
            let (r, v) = (half!(range), half!(value));
            macro_rules! unit { ($r:expr, $i:expr) => { _mm256_floor_pd(_mm256_mul_pd(double!($r, 0.5), $i)) }; }
            // Lanes 0 to 3 and 4 to 7.
            let (u, w) = (unit!(r.0, inverse.0), unit!(r.1, inverse.1));
            let place = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm256_cvttpd_epi32(_mm256_div_pd(double!(v.0, 0.0), u))),
                _mm256_cvttpd_epi32(_mm256_div_pd(double!(v.1, 0.0), w)),
            );
            let magic = _mm256_set1_pd((1u64 << 52) as f64);
            let (u, w) = (_mm256_castpd_ps(_mm256_add_pd(u, magic)), _mm256_castpd_ps(_mm256_add_pd(w, magic)));
            let unit = _mm256_permute4x64_epi64::<0xd8>(_mm256_castps_si256(_mm256_shuffle_ps::<0x88>(u, w)));
            (unit, place, total, start)
        }
        #[inline(always)]
        unsafe fn bytes_at(base: *const u8, at: &[i32; L]) -> Self {
            eight!(|l: usize| base.add(*at.get_unchecked(l) as usize))
        }
        #[inline(always)]
        unsafe fn words_at(base: *const u32, at: &[i32; L]) -> Self {
            eight!(|l: usize| base.add(*at.get_unchecked(l) as usize))
        }
        #[inline(always)]
        unsafe fn swap_bytes(self) -> Self {
            let order = _mm256_broadcastsi128_si256(_mm_setr_epi8(3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12));
            _mm256_shuffle_epi8(self, order)
        }
        #[inline(always)]
        unsafe fn left_by(self, n: Self) -> Self {
            _mm256_sllv_epi32(self, n)
        }
        #[inline(always)]
        unsafe fn right_by_rest(self, n: Self) -> Self {
            _mm256_srlv_epi32(self, _mm256_sub_epi32(_mm256_set1_epi32(32), n))
        }
        #[inline(always)]
        unsafe fn zero_bytes(self) -> Self {
            let under = |n: u32| self.at_most(Self::all((n - 1) as i32));
            let count = under(1 << 24).add(under(1 << 16)).add(under(1 << 8).add(under(1)));
            Self::all(0).sub(count).left::<3>()
        }
        #[inline(always)]
        unsafe fn least(self, b: Self) -> Self {
            _mm256_min_epu32(self, b)
        }
    }

    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    pub(super) unsafe fn read<const N: usize>(blocks: &mut [FastReader; L], outs: &mut [&mut [u8]; L], len: usize, m: &mut Fast) -> bool {
        super::read::<__m256i, N>(blocks, outs, len, m)
    }
}

/// `read` for this CPU, which `vector::can` must be true of.
pub(super) fn read_fast<const N: usize>(blocks: &mut [FastReader; L], outs: &mut [&mut [u8]; L], len: usize, m: &mut Fast) -> bool {
    assert!(super::vector::can());
    // SAFETY: the CPU can.
    unsafe { x86::read::<N>(blocks, outs, len, m) }
}
