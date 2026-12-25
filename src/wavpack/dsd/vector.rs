//! The high mode's decoder with vectors: several blocks at once, a lane each. Each bit of a block
//! waits for the one before it, but blocks don't depend on each other. The arithmetic is that of
//! `read_bit` and `Filter`.
//!
//! `read` is the loop in Rust. The assembly beside it takes its place where that is faster.

use super::{Coder, High, HighReader, DECAY, DOWN, ONE, UP};

/// How many blocks. With AVX-512 it could be sixteen, for a tenth less time.
pub(super) const L: usize = 8;
/// From how many it is faster than one after the other.
pub(super) const WORTH: usize = if cfg!(target_arch = "aarch64") { 6 } else { 3 };

/// Vectors of `L` 32-bit numbers.
///
/// # Safety
/// The CPU must have the instructions that the type stands for, for all of it.
pub(super) trait Lanes: Copy {
    unsafe fn load(v: &[i32; L]) -> Self;
    unsafe fn store(self) -> [i32; L];
    unsafe fn all(v: i32) -> Self;
    unsafe fn add(self, b: Self) -> Self;
    unsafe fn sub(self, b: Self) -> Self;
    unsafe fn mul(self, b: Self) -> Self;
    unsafe fn and(self, b: Self) -> Self;
    unsafe fn or(self, b: Self) -> Self;
    unsafe fn xor(self, b: Self) -> Self;
    unsafe fn left<const N: i32>(self) -> Self;
    /// Shifts copies of the sign in.
    unsafe fn right<const N: i32>(self) -> Self;
    /// Shifts zeros in.
    unsafe fn right_unsigned<const N: i32>(self) -> Self;
    /// `self + b.right::<N>()`, which ARM does in one.
    #[inline(always)]
    unsafe fn add_right<const N: i32>(self, b: Self) -> Self {
        self.add(b.right::<N>())
    }
    /// All bits set where `self` is at most `b`, both unsigned.
    unsafe fn at_most(self, b: Self) -> Self;
    /// `a` where all bits of `self` are set, `b` where none is.
    unsafe fn choose(self, a: Self, b: Self) -> Self;
    /// Whether any lane has all bits set. The others have none.
    unsafe fn any(self) -> bool;
}

/// Those with a table for each lane. An entry of a slot under 256 is meant.
pub(super) trait Tables: Lanes {
    /// Each lane's entry of its own table.
    unsafe fn look_up(tables: &[[i32; 256]; L], slots: &[i32; L]) -> Self;
    unsafe fn put(self, tables: &mut [[i32; 256]; L], slots: &[i32; L]);
}

#[derive(Clone, Copy)]
struct Filters<V> {
    f1: V,
    f2: V,
    f3: V,
    f4: V,
    f5: V,
    slope: V,
    factor: V,
    value: V,
}
impl<V: Lanes> Filters<V> {
    /// As `Filter::update`, and `Filter::fade` after every byte.
    #[inline(always)]
    unsafe fn update(self, bit: V, fade: bool) -> Self {
        let steep = self.slope.left::<3>();
        let (above, below) = (self.value.add(steep), self.value.sub(steep));
        let sign = above.xor(bit).right::<31>().or(V::all(1));
        let mut factor = self.factor.add(sign.and(above.xor(below).right::<31>()));
        if fade {
            factor = factor.sub(factor.add(V::all(512)).right::<10>());
        }
        let target = bit.and(V::all(ONE));
        let f1 = self.f1.add_right::<6>(target.sub(self.f1));
        let f2 = self.f2.add_right::<4>(target.sub(self.f2));
        let f3 = self.f3.add_right::<4>(f2.sub(self.f3));
        let f4 = self.f4.add_right::<4>(f3.sub(self.f4));
        let rise = f4.sub(self.f5).right::<4>();
        let f5 = self.f5.add(rise);
        let slope = self.slope.add_right::<3>(rise.sub(self.slope));
        Filters { f1, f2, f3, f4, f5, slope, factor, value: f1.sub(f5).add_right::<2>(slope.mul(factor)) }
    }
}

/// Decodes the first `len` bytes of each of `N` channels.
///
/// # Safety
/// As for `Lanes`.
#[inline(always)]
unsafe fn read<V: Tables, const N: usize>(blocks: &mut [HighReader; L], outs: &mut [&mut [u8]; L], len: usize) {
    assert!(outs.iter().all(|o| o.len() >= len * N));
    macro_rules! gather {
        ($b:ident => $e:expr) => {{
            let mut v = [0; L];
            for (v, $b) in v.iter_mut().zip(blocks.iter()) {
                *v = $e as i32;
            }
            V::load(&v)
        }};
    }
    macro_rules! filter {
        ($c:expr) => {
            Filters {
                f1: gather!(b => b.filters[$c].f1),
                f2: gather!(b => b.filters[$c].f2),
                f3: gather!(b => b.filters[$c].f3),
                f4: gather!(b => b.filters[$c].f4),
                f5: gather!(b => b.filters[$c].f5),
                slope: gather!(b => b.filters[$c].slope),
                factor: gather!(b => b.filters[$c].factor),
                value: gather!(b => b.filters[$c].value),
            }
        };
    }
    let mut filters = [filter!(0); N];
    if N == 2 {
        filters[1] = filter!(1);
    }
    let mut tables = [[0; 256]; L];
    for (t, b) in tables.iter_mut().zip(blocks.iter()) {
        *t = b.table;
    }
    let mut low = gather!(b => b.r.low);
    let mut range = gather!(b => b.r.range);
    let mut value = gather!(b => b.r.value);
    let mut crc = gather!(b => b.crc);
    // The next bytes of each block, the first highest, and how many there are.
    let mut coming = gather!(b => b.r.ahead());
    let mut left = V::all(4);
    let ones = V::all(-1);
    let first_byte = V::all(0xff_ffff);
    for i in 0..len {
        let mut bytes = [V::all(0); N];
        for k in 0..8 {
            for c in 0..N {
                let f = &mut filters[c];
                let slots = f.value.right_unsigned::<8>().and(V::all(255)).store();
                let p = V::look_up(&tables, &slots);
                let part = range.right_unsigned::<8>().mul(p.right_unsigned::<16>());
                // 0 or -1.
                let bit = value.at_most(part);
                let toward = V::all(DOWN).add(bit.and(V::all(UP - DOWN)));
                p.add_right::<DECAY>(toward.sub(p)).put(&mut tables, &slots);
                let past = part.sub(ones);
                low = bit.choose(low, low.add(past));
                value = bit.choose(value, value.sub(past));
                range = bit.choose(part, range.sub(past));
                bytes[c] = bytes[c].add(bytes[c]).sub(bit);
                loop {
                    // Lanes where both ends of the range have the same first byte shift it out.
                    let same = low.xor(low.add(range)).at_most(first_byte);
                    value = same.choose(value.left::<8>().or(coming.right_unsigned::<24>()), value);
                    low = same.choose(low.left::<8>(), low);
                    range = same.choose(range.left::<8>().or(V::all(255)), range);
                    coming = same.choose(coming.left::<8>(), coming);
                    left = left.add(same);
                    let empty = left.at_most(V::all(0));
                    if !low.xor(low.add(range)).at_most(first_byte).or(empty).any() {
                        break;
                    }
                    if empty.any() {
                        // All of them, so that the next time is as far away as can be.
                        let had = left.store();
                        let mut next = [0; L];
                        for l in 0..L {
                            let r = &mut blocks[l].r;
                            r.at += 4 - had[l] as usize;
                            next[l] = r.ahead() as i32;
                        }
                        coming = V::load(&next);
                        left = V::all(4);
                    }
                }
                *f = f.update(bit, k == 7);
            }
        }
        for c in 0..N {
            crc = crc.add(crc).add(crc).add(bytes[c]);
            let bytes = bytes[c].store();
            for l in 0..L {
                // SAFETY: checked above.
                *outs[l].get_unchecked_mut(i * N + c) = bytes[l] as u8;
            }
        }
    }
    macro_rules! scatter {
        ($v:expr, $b:ident => $place:expr) => {
            for ($b, v) in blocks.iter_mut().zip($v.store()) {
                $place = v as _;
            }
        };
    }
    for (c, f) in filters.iter().enumerate() {
        scatter!(f.f1, b => b.filters[c].f1);
        scatter!(f.f2, b => b.filters[c].f2);
        scatter!(f.f3, b => b.filters[c].f3);
        scatter!(f.f4, b => b.filters[c].f4);
        scatter!(f.f5, b => b.filters[c].f5);
        scatter!(f.slope, b => b.filters[c].slope);
        scatter!(f.factor, b => b.filters[c].factor);
        scatter!(f.value, b => b.filters[c].value);
    }
    scatter!(low, b => b.r.low);
    scatter!(range, b => b.r.range);
    scatter!(value, b => b.r.value);
    scatter!(crc, b => b.crc);
    for ((b, t), had) in blocks.iter_mut().zip(&tables).zip(left.store()) {
        b.table = *t;
        b.r.at += 4 - had as usize;
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{HighReader, Lanes, Tables, L};
    use std::arch::x86_64::*;

    /// An entry's address. `slot` is under 256.
    macro_rules! at {
        ($tables:expr, $slots:expr, $l:expr) => {
            $tables.as_ptr().cast::<i32>().add($l * 256 + *$slots.get_unchecked($l) as usize)
        };
    }

    #[rustfmt::skip]
    impl Lanes for __m256i {
        #[inline(always)] unsafe fn load(v: &[i32; L]) -> Self { _mm256_loadu_si256(v.as_ptr().cast()) }
        #[inline(always)] unsafe fn store(self) -> [i32; L] { std::mem::transmute(self) }
        #[inline(always)] unsafe fn all(v: i32) -> Self { _mm256_set1_epi32(v) }
        #[inline(always)] unsafe fn add(self, b: Self) -> Self { _mm256_add_epi32(self, b) }
        #[inline(always)] unsafe fn sub(self, b: Self) -> Self { _mm256_sub_epi32(self, b) }
        #[inline(always)] unsafe fn mul(self, b: Self) -> Self { _mm256_mullo_epi32(self, b) }
        #[inline(always)] unsafe fn and(self, b: Self) -> Self { _mm256_and_si256(self, b) }
        #[inline(always)] unsafe fn or(self, b: Self) -> Self { _mm256_or_si256(self, b) }
        #[inline(always)] unsafe fn xor(self, b: Self) -> Self { _mm256_xor_si256(self, b) }
        #[inline(always)] unsafe fn left<const N: i32>(self) -> Self { _mm256_slli_epi32::<N>(self) }
        #[inline(always)] unsafe fn right<const N: i32>(self) -> Self { _mm256_srai_epi32::<N>(self) }
        #[inline(always)] unsafe fn right_unsigned<const N: i32>(self) -> Self { _mm256_srli_epi32::<N>(self) }
        #[inline(always)] unsafe fn at_most(self, b: Self) -> Self { _mm256_cmpeq_epi32(_mm256_min_epu32(self, b), self) }
        #[inline(always)] unsafe fn choose(self, a: Self, b: Self) -> Self { _mm256_blendv_epi8(b, a, self) }
        #[inline(always)] unsafe fn any(self) -> bool { _mm256_testz_si256(self, self) == 0 }
    }
    #[rustfmt::skip]
    impl Tables for __m256i {
        #[inline(always)] unsafe fn look_up(t: &[[i32; 256]; L], s: &[i32; L]) -> Self {
            macro_rules! two { ($l:expr) => {
                _mm_insert_epi32::<1>(_mm_cvtsi32_si128(*at!(t, s, $l)), *at!(t, s, $l + 1))
            }; }
            macro_rules! four { ($l:expr) => { _mm_unpacklo_epi64(two!($l), two!($l + 2)) }; }
            _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(four!(0)), four!(4))
        }
        #[inline(always)] unsafe fn put(self, t: &mut [[i32; 256]; L], s: &[i32; L]) {
            macro_rules! four { ($v:expr, $l:expr) => {{
                let v = $v;
                *at!(t, s, $l).cast_mut() = _mm_cvtsi128_si32(v);
                *at!(t, s, $l + 1).cast_mut() = _mm_extract_epi32::<1>(v);
                *at!(t, s, $l + 2).cast_mut() = _mm_extract_epi32::<2>(v);
                *at!(t, s, $l + 3).cast_mut() = _mm_extract_epi32::<3>(v);
            }}; }
            four!(_mm256_castsi256_si128(self), 0);
            four!(_mm256_extracti128_si256::<1>(self), 4);
        }
    }

    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    pub(super) unsafe fn avx2<const N: usize>(blocks: &mut [HighReader; L], outs: &mut [&mut [u8]; L], len: usize) {
        super::read::<__m256i, N>(blocks, outs, len)
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::{Lanes, Tables, L};
    use std::arch::aarch64::*;

    #[derive(Clone, Copy)]
    pub(super) struct Two(int32x4_t, int32x4_t);

    #[rustfmt::skip]
    impl Lanes for Two {
        #[inline(always)] unsafe fn load(v: &[i32; L]) -> Self { Two(vld1q_s32(v.as_ptr()), vld1q_s32(v.as_ptr().add(4))) }
        #[inline(always)] unsafe fn store(self) -> [i32; L] { std::mem::transmute(self) }
        #[inline(always)] unsafe fn all(v: i32) -> Self { Two(vdupq_n_s32(v), vdupq_n_s32(v)) }
        #[inline(always)] unsafe fn add(self, b: Self) -> Self { Two(vaddq_s32(self.0, b.0), vaddq_s32(self.1, b.1)) }
        #[inline(always)] unsafe fn sub(self, b: Self) -> Self { Two(vsubq_s32(self.0, b.0), vsubq_s32(self.1, b.1)) }
        #[inline(always)] unsafe fn mul(self, b: Self) -> Self { Two(vmulq_s32(self.0, b.0), vmulq_s32(self.1, b.1)) }
        #[inline(always)] unsafe fn and(self, b: Self) -> Self { Two(vandq_s32(self.0, b.0), vandq_s32(self.1, b.1)) }
        #[inline(always)] unsafe fn or(self, b: Self) -> Self { Two(vorrq_s32(self.0, b.0), vorrq_s32(self.1, b.1)) }
        #[inline(always)] unsafe fn xor(self, b: Self) -> Self { Two(veorq_s32(self.0, b.0), veorq_s32(self.1, b.1)) }
        #[inline(always)] unsafe fn left<const N: i32>(self) -> Self { Two(vshlq_n_s32::<N>(self.0), vshlq_n_s32::<N>(self.1)) }
        #[inline(always)] unsafe fn right<const N: i32>(self) -> Self { Two(vshrq_n_s32::<N>(self.0), vshrq_n_s32::<N>(self.1)) }
        #[inline(always)] unsafe fn right_unsigned<const N: i32>(self) -> Self {
            macro_rules! one { ($v:expr) => { vreinterpretq_s32_u32(vshrq_n_u32::<N>(vreinterpretq_u32_s32($v))) }; }
            Two(one!(self.0), one!(self.1))
        }
        #[inline(always)] unsafe fn add_right<const N: i32>(self, b: Self) -> Self { Two(vsraq_n_s32::<N>(self.0, b.0), vsraq_n_s32::<N>(self.1, b.1)) }
        #[inline(always)] unsafe fn at_most(self, b: Self) -> Self {
            macro_rules! one { ($v:expr, $w:expr) => { vreinterpretq_s32_u32(vcleq_u32(vreinterpretq_u32_s32($v), vreinterpretq_u32_s32($w))) }; }
            Two(one!(self.0, b.0), one!(self.1, b.1))
        }
        #[inline(always)] unsafe fn choose(self, a: Self, b: Self) -> Self {
            Two(vbslq_s32(vreinterpretq_u32_s32(self.0), a.0, b.0), vbslq_s32(vreinterpretq_u32_s32(self.1), a.1, b.1))
        }
        #[inline(always)] unsafe fn any(self) -> bool {
            vget_lane_u64::<0>(vreinterpret_u64_s16(vqmovn_s32(vorrq_s32(self.0, self.1)))) != 0
        }
    }
    #[rustfmt::skip]
    impl Tables for Two {
        #[inline(always)] unsafe fn look_up(t: &[[i32; 256]; L], s: &[i32; L]) -> Self {
            macro_rules! at { ($l:expr) => { t.as_ptr().cast::<i32>().add($l * 256 + *s.get_unchecked($l) as usize) }; }
            // Each on its own: loading into a vector's lane waits for the lane before.
            macro_rules! two { ($a:expr, $b:expr) => {
                vzip1q_s32(vsetq_lane_s32::<0>(*at!($a), vdupq_n_s32(0)), vsetq_lane_s32::<0>(*at!($b), vdupq_n_s32(0)))
            }; }
            macro_rules! four { ($l:expr) => {
                vreinterpretq_s32_s64(vzip1q_s64(vreinterpretq_s64_s32(two!($l, $l + 1)), vreinterpretq_s64_s32(two!($l + 2, $l + 3))))
            }; }
            Two(four!(0), four!(4))
        }
        #[inline(always)] unsafe fn put(self, t: &mut [[i32; 256]; L], s: &[i32; L]) {
            macro_rules! at { ($l:expr) => { t.as_mut_ptr().cast::<i32>().add($l * 256 + *s.get_unchecked($l) as usize) }; }
            macro_rules! four { ($v:expr, $l:expr) => {
                vst1q_lane_s32::<0>(at!($l), $v);
                vst1q_lane_s32::<1>(at!($l + 1), $v);
                vst1q_lane_s32::<2>(at!($l + 2), $v);
                vst1q_lane_s32::<3>(at!($l + 3), $v);
            }; }
            four!(self.0, 0);
            four!(self.1, 4);
        }
    }
}

/// Whether this CPU can.
pub(super) fn can() -> bool {
    #[cfg(target_arch = "x86_64")]
    return is_x86_feature_detected!("avx2") && is_x86_feature_detected!("bmi1") && is_x86_feature_detected!("bmi2") && is_x86_feature_detected!("lzcnt");
    #[cfg(not(target_arch = "x86_64"))]
    // Of 32-bit ARM only builds for CPUs with NEON are meant.
    return cfg!(any(target_arch = "aarch64", target_arch = "arm"));
}

/// Decodes the first `len` bytes of each channel of all blocks.
pub(super) fn read_high<const N: usize>(blocks: &mut [HighReader; L], outs: &mut [&mut [u8]; L], len: usize) {
    assert!(can());
    // SAFETY: the CPU can.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        if N == 2 || super::assembly::lanes::wide() {
            super::lanes::read::<N>(blocks, outs, len)
        } else {
            // One channel's filter is waited for: from memory, as there, it comes later.
            x86::avx2::<N>(blocks, outs, len)
        }
    }
    // SAFETY: all of them have NEON.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        if N == 2 {
            super::lanes::read::<N>(blocks, outs, len)
        } else {
            // There is no other channel's filter to go on with meanwhile.
            read::<arm::Two, N>(blocks, outs, len)
        }
    }
    #[cfg(target_arch = "arm")]
    super::arm32::read::<N>(blocks, outs, len);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
    let _ = (blocks, outs, len);
}

/// The high mode's encoder, as `super::write_plain`.
pub(super) fn write_high<const N: usize>(data: &[u8], state: &mut High, c: &mut Coder, out: &mut [u8], at: usize, limit: usize) -> usize {
    assert!(can());
    // SAFETY: the CPU can.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    return unsafe { super::assembly::write::<N>(data, state, c, out, at, limit) };
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    super::write_plain::<N>(data, state, c, out, at, limit)
}
