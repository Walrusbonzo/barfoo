// Part of barfoo's DTS decoder, under the GNU Lesser General Public License, version 2.1 or later:
// see COPYING.DTS at the root of this repository for the full text.

//! What the decoder's vectors are made with: portable loops, which on x86-64 are compiled a second
//! time for AVX2, and explicit vectors beside them where the compiler makes poor ones.
//!
//! The core's filters multiply numbers of 24 bits by others of up to 28 and add up to 16 products,
//! which stays below 2^53. So `f64` holds them exactly, and unlike 64-bit integers every processor
//! can multiply it in vectors.

/// What `BARFOO_DTS` says: `plain` forces the portable code, `avx2` keeps from AVX-512.
fn wanted(what: &str) -> bool {
    std::env::var_os("BARFOO_DTS").is_some_and(|v| v == what)
}

#[cfg(test)]
thread_local! {
    /// The most that `level` says, and 0 for NEON to be turned off.
    pub static MOST: std::cell::Cell<u8> = const { std::cell::Cell::new(u8::MAX) };
}

/// 1 with AVX2 and what always comes with it, 2 with AVX-512 too.
#[cfg(target_arch = "x86_64")]
pub fn level() -> u8 {
    use std::is_x86_feature_detected as has;
    static LEVEL: std::sync::LazyLock<u8> = std::sync::LazyLock::new(|| {
        if wanted("plain") || !(has!("avx2") && has!("fma") && has!("bmi1") && has!("bmi2") && has!("lzcnt") && has!("movbe")) {
            0
        } else if has!("avx512f") && has!("avx512vl") && !wanted("avx2") {
            2
        } else {
            1
        }
    });
    #[cfg(test)]
    return MOST.get().min(*LEVEL);
    #[cfg(not(test))]
    *LEVEL
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
pub fn neon() -> bool {
    static NEON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| !wanted("plain"));
    #[cfg(test)]
    return *NEON && MOST.get() > 0;
    #[cfg(not(test))]
    *NEON
}

/// Whether vectors are to be used in functions compiled for them: NEON may be turned off, for testing.
#[inline(always)]
pub fn vectors() -> bool {
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    return neon();
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
    true
}

/// Makes a function that runs `$plain`, a function that is always put in place, compiled for what
/// the processor has. `$plain`'s first constant tells whether multiplying and adding is one
/// instruction.
macro_rules! compiled {
    ($(#[$doc:meta])* $vis:vis $name:ident = $plain:ident $(<$($gen:ident: $kind:ty),*>)? ($($arg:ident: $type:ty),*) $(-> $result:ty)?) => {
        $(#[$doc])*
        $vis fn $name $(<$(const $gen: $kind),*>)? ($($arg: $type),*) $(-> $result)? {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
                unsafe fn fast $(<$(const $gen: $kind),*>)? ($($arg: $type),*) $(-> $result)? {
                    $plain::<true $($(, $gen)*)?>($($arg),*)
                }
                if $crate::dts::fast::level() > 0 {
                    // SAFETY: the processor has them.
                    return unsafe { fast $(::<$($gen),*>)? ($($arg),*) };
                }
            }
            $plain::<{ cfg!(any(target_arch = "aarch64", target_arch = "arm")) } $($(, $gen)*)?>($($arg),*)
        }
    };
}
pub(crate) use compiled;

/// As many samples as are made at a time.
pub const LANES: usize = 8;
/// One of each of them.
pub type Lanes = [Num; LANES];

pub use num::*;

/// The numbers of the core's filters. Elsewhere than on ARM they are `f64`, as are the products: as
/// long as nothing gets longer than 53 bits it is exact.
#[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
mod num {
    pub type Num = f64;
    pub type Wide = f64;

    /// Added to a number below 2^51, this leaves no bits for a fraction, and the whole number in
    /// the lowest bits of the `f64`.
    pub const WHOLE: f64 = (3u64 << 51) as f64;

    pub const ZERO: Num = 0.0;

    /// A factor times 2^-`bits`.
    pub const fn factor(v: i32, bits: u32) -> Num {
        v as f64 / (1u64 << bits) as f64
    }

    /// `v` as if it had been multiplied by one.
    #[inline(always)]
    pub fn wide<const BITS: u32>(v: Num) -> Wide {
        v
    }

    #[inline(always)]
    pub fn product(a: Num, b: Num) -> Wide {
        a * b
    }

    /// Round a sum of products with factors of `BITS` bits to a whole number, halves upwards.
    #[inline(always)]
    pub fn round<const BITS: i32>(v: Wide) -> Num {
        // A little more, and there are no halves.
        let little = 1.0 / (2u64 << BITS) as f64;
        v + little + WHOLE - WHOLE
    }

    #[inline(always)]
    pub fn quarter(v: Num) -> Num {
        round::<2>(v * 0.25)
    }

    #[inline(always)]
    pub fn number(v: i32) -> Num {
        v as f64
    }

    #[inline(always)]
    pub fn whole(v: Num) -> i32 {
        (v + WHOLE).to_bits() as i32
    }

    /// Clip to 24 bits.
    #[inline(always)]
    pub fn clip(v: Num) -> Num {
        const LEAST: f64 = -8_388_608.0;
        const MOST: f64 = 8_388_607.0;
        // One instruction each on x86-64, where the functions for it need more.
        let v = if v > LEAST { v } else { LEAST };
        if v < MOST { v } else { MOST }
    }
}

/// On ARM they are whole numbers, whose products NEON adds up and rounds as easily.
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
mod num {
    pub type Num = i32;
    pub type Wide = i64;

    pub const ZERO: Num = 0;

    pub const fn factor(v: i32, _: u32) -> Num {
        v
    }

    #[inline(always)]
    pub fn wide<const BITS: u32>(v: Num) -> Wide {
        (v as i64) << BITS
    }

    #[inline(always)]
    pub fn product(a: Num, b: Num) -> Wide {
        a as i64 * b as i64
    }

    #[inline(always)]
    pub fn round<const BITS: i32>(v: Wide) -> Num {
        ((v + (1 << (BITS - 1))) >> BITS) as i32
    }

    #[inline(always)]
    pub fn quarter(v: Num) -> Num {
        (v + 2) >> 2
    }

    #[inline(always)]
    pub fn number(v: i32) -> Num {
        v
    }

    #[inline(always)]
    pub fn whole(v: Num) -> i32 {
        v
    }

    #[inline(always)]
    pub fn clip(v: Num) -> Num {
        v.clamp(-(1 << 23), (1 << 23) - 1)
    }
}

/// Eight numbers, and what the synthesis does with them.
pub trait Eight: Copy {
    /// Eight products.
    type Wide: Copy;

    fn load(from: &Lanes) -> Self;
    fn store(self, to: &mut Lanes);
    fn add(self, b: Self) -> Self;
    fn sub(self, b: Self) -> Self;
    fn abs(self) -> Self;
    fn clip(self) -> Self;
    /// As whole numbers.
    fn whole(self) -> [i32; LANES];
    /// What `up` and `down` need to multiply and divide by four where numbers are above 2^22, or
    /// None where none is.
    fn loud(self) -> Option<Self>;
    /// Divided, and rounded with halves upwards.
    fn down(self, loud: Self) -> Self;
    fn up(self, loud: Self) -> Self;

    /// The product with one, as a factor of 23 bits.
    fn wide(self) -> Self::Wide;
    fn times(self, by: Num) -> Self::Wide;
    /// Add the product to `sum`.
    fn times_add(self, by: Num, sum: Self::Wide) -> Self::Wide;
    fn add_wide(a: Self::Wide, b: Self::Wide) -> Self::Wide;
    fn sub_wide(a: Self::Wide, b: Self::Wide) -> Self::Wide;
    /// Sums of products with factors of `BITS` bits, rounded with halves upwards.
    fn round<const BITS: i32>(sum: Self::Wide) -> Self;

    /// The sums of eights of a row, from the last one on and each two before the one before, times
    /// those of `by`: of one half of the window for an output, and of another for the output that is
    /// made of the same values.
    #[inline(always)]
    fn products<const BITS: i32>(by: [&[Num; 8]; 2], row: &[Num; 14 + LANES]) -> [Self; 2] {
        let value = |k: usize| Self::load(row[14 - 2 * k..].first_chunk().unwrap());
        let v = value(0);
        let (mut a, mut b) = (v.times(by[0][0]), v.times(by[1][0]));
        for k in 1..8 {
            let v = value(k);
            a = v.times_add(by[0][k], a);
            b = v.times_add(by[1][k], b);
        }
        [Self::round::<BITS>(a), Self::round::<BITS>(b)]
    }
}

/// For any processor.
#[derive(Clone, Copy)]
pub struct Plain(Lanes);

#[inline(always)]
fn each<A: Copy, B: Copy, C>(a: [A; LANES], b: [B; LANES], f: impl Fn(A, B) -> C) -> [C; LANES] {
    std::array::from_fn(|t| f(a[t], b[t]))
}

impl Eight for Plain {
    type Wide = [Wide; LANES];

    #[inline(always)]
    fn load(from: &Lanes) -> Self {
        Plain(*from)
    }
    #[inline(always)]
    fn store(self, to: &mut Lanes) {
        *to = self.0;
    }
    #[inline(always)]
    fn add(self, b: Self) -> Self {
        Plain(each(self.0, b.0, |a, b| a + b))
    }
    #[inline(always)]
    fn sub(self, b: Self) -> Self {
        Plain(each(self.0, b.0, |a, b| a - b))
    }
    #[inline(always)]
    fn abs(self) -> Self {
        Plain(self.0.map(|v| v.abs()))
    }
    #[inline(always)]
    fn clip(self) -> Self {
        Plain(self.0.map(clip))
    }
    #[inline(always)]
    fn whole(self) -> [i32; LANES] {
        self.0.map(whole)
    }
    #[inline(always)]
    fn loud(self) -> Option<Self> {
        let limit = number(1 << 22);
        self.0.iter().any(|v| *v > limit).then(|| Plain(self.0.map(|v| if v > limit { number(4) } else { number(1) })))
    }
    #[inline(always)]
    fn down(self, loud: Self) -> Self {
        Plain(each(self.0, loud.0, |v, l| if l > number(1) { quarter(v) } else { v }))
    }
    #[inline(always)]
    fn up(self, loud: Self) -> Self {
        Plain(each(self.0, loud.0, |v, l| v * l))
    }
    #[inline(always)]
    fn wide(self) -> Self::Wide {
        self.0.map(wide::<23>)
    }
    #[inline(always)]
    fn times(self, by: Num) -> Self::Wide {
        self.0.map(|v| product(v, by))
    }
    #[inline(always)]
    fn times_add(self, by: Num, sum: Self::Wide) -> Self::Wide {
        each(self.0, sum, |v, s| product(v, by) + s)
    }
    #[inline(always)]
    fn add_wide(a: Self::Wide, b: Self::Wide) -> Self::Wide {
        each(a, b, |a, b| a + b)
    }
    #[inline(always)]
    fn sub_wide(a: Self::Wide, b: Self::Wide) -> Self::Wide {
        each(a, b, |a, b| a - b)
    }
    #[inline(always)]
    fn round<const BITS: i32>(sum: Self::Wide) -> Self {
        Plain(sum.map(round::<BITS>))
    }
    /// One by one, as there are too few registers for two sums at a time.
    #[inline(always)]
    fn products<const BITS: i32>(by: [&[Num; 8]; 2], row: &[Num; 14 + LANES]) -> [Self; 2] {
        by.map(|by| {
            let value = |k: usize| Self::load(row[14 - 2 * k..].first_chunk().unwrap());
            let mut sum = value(0).times(by[0]);
            for k in 1..8 {
                sum = value(k).times_add(by[k], sum);
            }
            Self::round::<BITS>(sum)
        })
    }
}

/// The same with AVX2 and with AVX-512. Their functions may only be used where `$have` is there,
/// and all of `f64`'s rules above hold for them.
#[cfg(target_arch = "x86_64")]
macro_rules! x86 {
    ($name:ident, $type:ty, $vectors:literal: $($q:literal)+, $lanes:literal, $have:literal: $load:ident $store:ident $set:ident $add:ident $sub:ident $mul:ident $fma:ident $min:ident $max:ident $abs:ident, $whole:ident) => {
        #[doc = concat!("With ", $have, ".")]
        #[derive(Clone, Copy)]
        pub struct $name([$type; $vectors]);

        // SAFETY: whoever uses this has made sure that the processor has it.
        impl Eight for $name {
            type Wide = Self;

            #[inline(always)]
            fn load(from: &Lanes) -> Self {
                Self([$(unsafe { $load(from[$lanes * $q..$lanes * ($q + 1)].as_ptr()) }),+])
            }
            #[inline(always)]
            fn store(self, to: &mut Lanes) {
                for (to, v) in to.chunks_exact_mut($lanes).zip(self.0) {
                    unsafe { $store(to.as_mut_ptr(), v) };
                }
            }
            #[inline(always)]
            fn add(self, b: Self) -> Self {
                Self([$(unsafe { $add(self.0[$q], b.0[$q]) }),+])
            }
            #[inline(always)]
            fn sub(self, b: Self) -> Self {
                Self([$(unsafe { $sub(self.0[$q], b.0[$q]) }),+])
            }
            #[inline(always)]
            fn abs(self) -> Self {
                Self([$(unsafe { $abs!(self.0[$q]) }),+])
            }
            #[inline(always)]
            fn clip(self) -> Self {
                Self([$(unsafe { $min($max(self.0[$q], $set(-8_388_608.0)), $set(8_388_607.0)) }),+])
            }
            #[inline(always)]
            fn whole(self) -> [i32; LANES] {
                let v = Self([$(unsafe { $add(self.0[$q], $set(WHOLE)) }),+]);
                $whole!(v.0)
            }
            #[inline(always)]
            fn loud(self) -> Option<Self> {
                let mut all = [0.0; LANES];
                self.store(&mut all);
                all.iter().any(|v| *v > 4_194_304.0).then(|| Self::load(&all.map(|v| if v > 4_194_304.0 { 4.0 } else { 1.0 })))
            }
            #[inline(always)]
            fn down(self, loud: Self) -> Self {
                // One quarter for four, and one for one.
                let by = Self([$(unsafe { $fma(loud.0[$q], $set(-0.25), $set(1.25)) }),+]);
                Self::round::<2>(Self([$(unsafe { $mul(self.0[$q], by.0[$q]) }),+]))
            }
            #[inline(always)]
            fn up(self, loud: Self) -> Self {
                Self([$(unsafe { $mul(self.0[$q], loud.0[$q]) }),+])
            }
            #[inline(always)]
            fn wide(self) -> Self {
                self
            }
            #[inline(always)]
            fn times(self, by: f64) -> Self {
                Self([$(unsafe { $mul(self.0[$q], $set(by)) }),+])
            }
            #[inline(always)]
            fn times_add(self, by: f64, sum: Self) -> Self {
                Self([$(unsafe { $fma(self.0[$q], $set(by), sum.0[$q]) }),+])
            }
            #[inline(always)]
            fn add_wide(a: Self, b: Self) -> Self {
                a.add(b)
            }
            #[inline(always)]
            fn sub_wide(a: Self, b: Self) -> Self {
                a.sub(b)
            }
            #[inline(always)]
            fn round<const BITS: i32>(sum: Self) -> Self {
                // Adding the little to a constant would lose it.
                Self([$(unsafe { $sub($add($add(sum.0[$q], $set(1.0 / (2u64 << BITS) as f64)), $set(WHOLE)), $set(WHOLE)) }),+])
            }
        }
    };
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{Eight, Lanes, LANES, WHOLE};
    use std::arch::x86_64::*;

    macro_rules! abs_256 {
        ($v:expr) => { _mm256_andnot_pd(_mm256_set1_pd(-0.0), $v) };
    }
    /// The lower halves of all.
    macro_rules! whole_256 {
        ($v:expr) => {
            unsafe {
                let low = _mm256_castps_si256(_mm256_shuffle_ps::<0x88>(_mm256_castpd_ps($v[0]), _mm256_castpd_ps($v[1])));
                std::mem::transmute::<__m256i, [i32; LANES]>(_mm256_permute4x64_epi64::<0xd8>(low))
            }
        };
    }
    macro_rules! abs_512 {
        ($v:expr) => { _mm512_abs_pd($v) };
    }
    macro_rules! whole_512 {
        ($v:expr) => { unsafe { std::mem::transmute::<__m256i, [i32; LANES]>(_mm512_cvtepi64_epi32(_mm512_castpd_si512($v[0]))) } };
    }

    x86!(Avx2, __m256d, 2: 0 1, 4, "AVX2 and FMA": _mm256_loadu_pd _mm256_storeu_pd _mm256_set1_pd _mm256_add_pd _mm256_sub_pd _mm256_mul_pd _mm256_fmadd_pd _mm256_min_pd _mm256_max_pd abs_256, whole_256);
    x86!(Avx512, __m512d, 1: 0, 8, "AVX-512": _mm512_loadu_pd _mm512_storeu_pd _mm512_set1_pd _mm512_add_pd _mm512_sub_pd _mm512_mul_pd _mm512_fmadd_pd _mm512_min_pd _mm512_max_pd abs_512, whole_512);
}
#[cfg(target_arch = "x86_64")]
pub use x86::*;

/// With NEON.
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
mod neon {
    use super::{Eight, Lanes, LANES};
    use crate::flac::neon::*;

    #[derive(Clone, Copy)]
    pub struct Neon([int32x4_t; 2]);

    // SAFETY: NEON is always there.
    impl Eight for Neon {
        type Wide = [int64x2_t; 4];

        #[inline(always)]
        fn load(from: &Lanes) -> Self {
            Neon([unsafe { vld1q_s32(from[0..4].as_ptr()) }, unsafe { vld1q_s32(from[4..8].as_ptr()) }])
        }
        #[inline(always)]
        fn store(self, to: &mut Lanes) {
            for (to, v) in to.chunks_exact_mut(4).zip(self.0) {
                unsafe { vst1q_s32(to.as_mut_ptr(), v) };
            }
        }
        #[inline(always)]
        fn add(self, b: Self) -> Self {
            Neon([unsafe { vaddq_s32(self.0[0], b.0[0]) }, unsafe { vaddq_s32(self.0[1], b.0[1]) }])
        }
        #[inline(always)]
        fn sub(self, b: Self) -> Self {
            Neon([unsafe { vsubq_s32(self.0[0], b.0[0]) }, unsafe { vsubq_s32(self.0[1], b.0[1]) }])
        }
        #[inline(always)]
        fn abs(self) -> Self {
            Neon([unsafe { vabsq_s32(self.0[0]) }, unsafe { vabsq_s32(self.0[1]) }])
        }
        #[inline(always)]
        fn clip(self) -> Self {
            Neon([unsafe { vminq_s32(vmaxq_s32(self.0[0], vdupq_n_s32(-(1 << 23))), vdupq_n_s32((1 << 23) - 1)) }, unsafe { vminq_s32(vmaxq_s32(self.0[1], vdupq_n_s32(-(1 << 23))), vdupq_n_s32((1 << 23) - 1)) }])
        }
        #[inline(always)]
        fn whole(self) -> [i32; LANES] {
            let mut to = [0; LANES];
            self.store(&mut to);
            to
        }
        #[inline(always)]
        fn loud(self) -> Option<Self> {
            // The bits to shift by.
            let loud = [unsafe { vandq_s32(vreinterpretq_s32_u32(vcgtq_s32(self.0[0], vdupq_n_s32(1 << 22))), vdupq_n_s32(2)) }, unsafe { vandq_s32(vreinterpretq_s32_u32(vcgtq_s32(self.0[1], vdupq_n_s32(1 << 22))), vdupq_n_s32(2)) }];
            (unsafe { vmaxvq_s32(vorrq_s32(loud[0], loud[1])) } > 0).then_some(Neon(loud))
        }
        #[inline(always)]
        fn down(self, loud: Self) -> Self {
            Neon([unsafe { vrshlq_s32(self.0[0], vnegq_s32(loud.0[0])) }, unsafe { vrshlq_s32(self.0[1], vnegq_s32(loud.0[1])) }])
        }
        #[inline(always)]
        fn up(self, loud: Self) -> Self {
            Neon([unsafe { vshlq_s32(self.0[0], loud.0[0]) }, unsafe { vshlq_s32(self.0[1], loud.0[1]) }])
        }
        #[inline(always)]
        fn wide(self) -> Self::Wide {
            let [a, b] = self.0;
            unsafe { [vshll_n_s32::<23>(vget_low_s32(a)), vshll_high_n_s32::<23>(a), vshll_n_s32::<23>(vget_low_s32(b)), vshll_high_n_s32::<23>(b)] }
        }
        #[inline(always)]
        fn times(self, by: i32) -> Self::Wide {
            let [a, b] = self.0;
            unsafe { [vmull_n_s32(vget_low_s32(a), by), vmull_high_n_s32(a, by), vmull_n_s32(vget_low_s32(b), by), vmull_high_n_s32(b, by)] }
        }
        #[inline(always)]
        fn times_add(self, by: i32, sum: Self::Wide) -> Self::Wide {
            let [a, b] = self.0;
            unsafe {
                [
                    vmlal_n_s32(sum[0], vget_low_s32(a), by),
                    vmlal_high_n_s32(sum[1], a, by),
                    vmlal_n_s32(sum[2], vget_low_s32(b), by),
                    vmlal_high_n_s32(sum[3], b, by),
                ]
            }
        }
        #[inline(always)]
        fn add_wide(a: Self::Wide, b: Self::Wide) -> Self::Wide {
            [unsafe { vaddq_s64(a[0], b[0]) }, unsafe { vaddq_s64(a[1], b[1]) }, unsafe { vaddq_s64(a[2], b[2]) }, unsafe { vaddq_s64(a[3], b[3]) }]
        }
        #[inline(always)]
        fn sub_wide(a: Self::Wide, b: Self::Wide) -> Self::Wide {
            [unsafe { vsubq_s64(a[0], b[0]) }, unsafe { vsubq_s64(a[1], b[1]) }, unsafe { vsubq_s64(a[2], b[2]) }, unsafe { vsubq_s64(a[3], b[3]) }]
        }
        #[inline(always)]
        fn round<const BITS: i32>(sum: Self::Wide) -> Self {
            let [a, b, c, d] = sum;
            unsafe { Neon([vrshrn_high_n_s64::<BITS>(vrshrn_n_s64::<BITS>(a), b), vrshrn_high_n_s64::<BITS>(vrshrn_n_s64::<BITS>(c), d)]) }
        }
        /// With factors by the four, where the compiler loads each by itself.
        #[inline(always)]
        fn products<const BITS: i32>(by: [&[i32; 8]; 2], row: &[i32; 14 + LANES]) -> [Self; 2] {
            // SAFETY: all are where they are loaded from.
            unsafe {
                let [a, b] = by.map(|by| [vld1q_s32(by.as_ptr()), vld1q_s32(by.as_ptr().add(4))]);
                let (mut x, mut y) = ([vdupq_n_s64(0); 4], [vdupq_n_s64(0); 4]);
                macro_rules! add {
                    ($($k:literal $half:literal $lane:literal)*) => {$(
                        let v = [vld1q_s32(row.as_ptr().add(14 - 2 * $k)), vld1q_s32(row.as_ptr().add(18 - 2 * $k))];
                        x[0] = vmlal_laneq_s32::<$lane>(x[0], vget_low_s32(v[0]), a[$half]);
                        x[1] = vmlal_high_laneq_s32::<$lane>(x[1], v[0], a[$half]);
                        x[2] = vmlal_laneq_s32::<$lane>(x[2], vget_low_s32(v[1]), a[$half]);
                        x[3] = vmlal_high_laneq_s32::<$lane>(x[3], v[1], a[$half]);
                        y[0] = vmlal_laneq_s32::<$lane>(y[0], vget_low_s32(v[0]), b[$half]);
                        y[1] = vmlal_high_laneq_s32::<$lane>(y[1], v[0], b[$half]);
                        y[2] = vmlal_laneq_s32::<$lane>(y[2], vget_low_s32(v[1]), b[$half]);
                        y[3] = vmlal_high_laneq_s32::<$lane>(y[3], v[1], b[$half]);
                    )*};
                }
                add!(0 0 0  1 0 1  2 0 2  3 0 3  4 1 0  5 1 1  6 1 2  7 1 3);
                [Self::round::<BITS>(x), Self::round::<BITS>(y)]
            }
        }
    }
}
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
pub use neon::Neon;

/// Makes a function that runs `$plain` with the best kind of `Eight` the processor has.
macro_rules! by_eight {
    ($(#[$doc:meta])* $vis:vis $name:ident = $plain:ident($($arg:ident: $type:ty),*)) => {
        $(#[$doc])*
        $vis fn $name($($arg: $type),*) {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2,fma")]
                unsafe fn avx2($($arg: $type),*) {
                    $plain::<$crate::dts::fast::Avx2>($($arg),*)
                }
                #[target_feature(enable = "avx512f,avx2,fma")]
                unsafe fn avx512($($arg: $type),*) {
                    $plain::<$crate::dts::fast::Avx512>($($arg),*)
                }
                // SAFETY: the processor has them.
                match $crate::dts::fast::level() {
                    2 => return unsafe { avx512($($arg),*) },
                    1 => return unsafe { avx2($($arg),*) },
                    _ => {}
                }
            }
            #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
            if $crate::dts::fast::neon() {
                return $plain::<$crate::dts::fast::Neon>($($arg),*);
            }
            $plain::<$crate::dts::fast::Plain>($($arg),*)
        }
    };
}
pub(crate) use by_eight;

/// What numbers are multiplied by, and then rounded and clipped to 24 bits: `by` over 2^`bits`. They
/// may have 24 bits, and the factor 23.
#[derive(Clone, Copy)]
pub struct Scale {
    by: i32,
    bits: u32,
}

impl Scale {
    #[inline(always)]
    pub fn new(by: i32, bits: u32) -> Self {
        Scale { by, bits }
    }

    /// Multiply a row.
    #[inline(always)]
    pub fn row<const FMA: bool>(self, row: &mut [i32]) {
        #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
        let row = if vectors() { self.eights(row) } else { row };
        #[cfg(target_arch = "x86_64")]
        // SAFETY: only true in functions for processors with AVX2 and FMA.
        let row = if FMA { unsafe { self.eights(row) } } else { row };
        // Half of the last place, so that halves are rounded upwards. A whole number has none.
        let one = 1.0 / (1u64 << self.bits) as f64;
        let (by, little) = (self.by as f64 * one, if self.bits > 0 { one / 2.0 } else { 0.0 });
        /// See `num`.
        const WHOLE: f64 = (3u64 << 51) as f64;
        const LEAST: f64 = WHOLE - 8_388_608.0;
        const MOST: f64 = WHOLE + 8_388_607.0;
        for v in row {
            let new = *v as f64 * by + little + WHOLE;
            let new = if new > LEAST { new } else { LEAST };
            *v = (if new < MOST { new } else { MOST }).to_bits() as i32;
        }
    }

    /// Multiply eight at a time, and return what is left.
    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    unsafe fn eights(self, row: &mut [i32]) -> &mut [i32] {
        use std::arch::x86_64::*;
        let one = 1.0 / (1u64 << self.bits) as f64;
        let by = _mm256_set1_pd(self.by as f64 * one);
        let little = _mm256_set1_pd(if self.bits > 0 { one / 2.0 } else { 0.0 });
        let (least, most) = (_mm256_set1_pd(-8_388_608.0), _mm256_set1_pd(8_388_607.0));
        // See `num`.
        let whole = _mm256_set1_pd((3u64 << 51) as f64);
        let (eights, rest) = row.as_chunks_mut::<8>();
        for row in eights {
            let a = _mm256_fmadd_pd(_mm256_cvtepi32_pd(_mm_loadu_si128(row.as_ptr().cast())), by, little);
            let b = _mm256_fmadd_pd(_mm256_cvtepi32_pd(_mm_loadu_si128(row.as_ptr().add(4).cast())), by, little);
            let a = _mm256_add_pd(_mm256_min_pd(_mm256_max_pd(a, least), most), whole);
            let b = _mm256_add_pd(_mm256_min_pd(_mm256_max_pd(b, least), most), whole);
            let both = _mm256_shuffle_ps::<0x88>(_mm256_castpd_ps(a), _mm256_castpd_ps(b));
            _mm256_storeu_si256(row.as_mut_ptr().cast(), _mm256_permute4x64_epi64::<0xd8>(_mm256_castps_si256(both)));
        }
        rest
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    #[inline(always)]
    fn eights(self, row: &mut [i32]) -> &mut [i32] {
        use crate::flac::neon::*;
        let (eights, rest) = row.as_chunks_mut::<8>();
        // SAFETY: NEON is always there, and eight numbers are read and written where there are as many.
        unsafe {
            let (by, down) = (vdupq_n_s32(self.by), vdupq_n_s64(-(self.bits as i64)));
            let (least, most) = (vdupq_n_s32(-(1 << 23)), vdupq_n_s32((1 << 23) - 1));
            for row in eights {
                for half in [0, 4] {
                    let v = vld1q_s32(row.as_ptr().add(half));
                    let a = vrshlq_s64(vmull_s32(vget_low_s32(v), vget_low_s32(by)), down);
                    let b = vrshlq_s64(vmull_high_s32(v, by), down);
                    let v = vqmovn_high_s64(vqmovn_s64(a), b);
                    vst1q_s32(row.as_mut_ptr().add(half), vminq_s32(vmaxq_s32(v, least), most));
                }
            }
        }
        rest
    }
}

/// Eight rows of eight as eight columns.
#[inline(always)]
pub fn turn(from: [&[i32; 8]; 8]) -> [[i32; 8]; 8] {
    let mut to = [[0; 8]; 8];
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 is always there, and four numbers are read or written where there are as many.
    unsafe {
        use std::arch::x86_64::*;
        for (i, half) in [(0, 0), (0, 4), (4, 0), (4, 4)] {
            let v: [__m128i; 4] = std::array::from_fn(|k| _mm_loadu_si128(from[i + k][half..half + 4].as_ptr().cast()));
            let (a, b) = (_mm_unpacklo_epi32(v[0], v[1]), _mm_unpackhi_epi32(v[0], v[1]));
            let (c, d) = (_mm_unpacklo_epi32(v[2], v[3]), _mm_unpackhi_epi32(v[2], v[3]));
            let all = [_mm_unpacklo_epi64(a, c), _mm_unpackhi_epi64(a, c), _mm_unpacklo_epi64(b, d), _mm_unpackhi_epi64(b, d)];
            for (k, v) in all.into_iter().enumerate() {
                _mm_storeu_si128(to[half + k][i..i + 4].as_mut_ptr().cast(), v);
            }
        }
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    // SAFETY: NEON is always there, and four numbers are read or written where there are as many.
    unsafe {
        use crate::flac::neon::*;
        for (i, half) in [(0, 0), (0, 4), (4, 0), (4, 4)] {
            let v: [int32x4_t; 4] = std::array::from_fn(|k| vld1q_s32(from[i + k][half..half + 4].as_ptr()));
            let (a, b) = (vreinterpretq_s64_s32(vzip1q_s32(v[0], v[1])), vreinterpretq_s64_s32(vzip2q_s32(v[0], v[1])));
            let (c, d) = (vreinterpretq_s64_s32(vzip1q_s32(v[2], v[3])), vreinterpretq_s64_s32(vzip2q_s32(v[2], v[3])));
            let all = [vzip1q_s64(a, c), vzip2q_s64(a, c), vzip1q_s64(b, d), vzip2q_s64(b, d)];
            for (k, v) in all.into_iter().enumerate() {
                vst1q_s32(to[half + k][i..i + 4].as_mut_ptr(), vreinterpretq_s32_s64(v));
            }
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")))]
    for (i, row) in from.iter().enumerate() {
        for (to, v) in to.iter_mut().zip(*row) {
            to[i] = *v;
        }
    }
    to
}

/// `interleave` for four samples of two channels together, or of one that is left over. Gives how many of
/// each channel that made.
#[cfg(target_arch = "arm")]
fn interleave_pairs(from: &[(&[i32], u32)], bits: u32, to: &mut [i32]) -> usize {
    use crate::flac::neon::*;
    let n = from.len().max(1);
    let count = to.len() / n / 4 * 4;
    assert!(from.iter().all(|f| f.0.len() >= count));
    // SAFETY: rows up to `count` are within all of `from` and `to`, as is each row's pair of channels.
    unsafe {
        let (least, most, up) = (vdupq_n_s32(-1 << (bits - 1)), vdupq_n_s32((1 << (bits - 1)) - 1), vdupq_n_s32(32 - bits as i32));
        let load = |from: *const i32, shift: int32x4_t| vshlq_s32(vminq_s32(vmaxq_s32(vshlq_s32(vld1q_s32(from), shift), least), most), up);
        for (c, pair) in from.chunks(2).enumerate() {
            let to = to.as_mut_ptr().add(2 * c);
            let (first, a_shift) = (pair[0].0.as_ptr(), vdupq_n_s32((pair[0].1 & 31) as i32));
            for at in (0..count).step_by(4) {
                let to = to.add(at * n);
                let a = load(first.add(at), a_shift);
                if let [_, (second, shift)] = pair {
                    let b = load(second.as_ptr().add(at), vdupq_n_s32((shift & 31) as i32));
                    let (e, f) = (vzip1q_s32(a, b), vzip2q_s32(a, b));
                    vst1_s32(to, vget_low_s32(e));
                    vst1_s32(to.add(n), vget_high_s32(e));
                    vst1_s32(to.add(2 * n), vget_low_s32(f));
                    vst1_s32(to.add(3 * n), vget_high_s32(f));
                } else {
                    vst1q_lane_s32::<0>(to, a);
                    vst1q_lane_s32::<1>(to.add(n), a);
                    vst1q_lane_s32::<2>(to.add(2 * n), a);
                    vst1q_lane_s32::<3>(to.add(3 * n), a);
                }
            }
        }
    }
    count
}

compiled! {
    /// Put the channels' samples in order, one of each at a time, left-justified. Each is shifted by
    /// its own number of bits first, and clipped to `bits`.
    pub interleave = plain_interleave(from: &[(&[i32], u32)], bits: u32, to: &mut [i32])
}

#[inline(always)]
fn plain_interleave<const FMA: bool>(from: &[(&[i32], u32)], bits: u32, to: &mut [i32]) {
    let (channels, most) = (from.len(), 1i32 << (bits - 1));
    let one = |v: i32, shift: u32| v.wrapping_shl(shift).clamp(-most, most - 1) << (32 - bits);
    let samples = to.len() / channels.max(1);
    let mut at = 0;
    #[cfg(target_arch = "arm")]
    if neon() {
        at = interleave_pairs(from, bits, to);
    }
    if (3..=8).contains(&channels) {
        // Eight are written at a time, of which the next ones overwrite what is too much.
        while at + 8 <= samples && at * channels + 7 * channels + 8 <= to.len() {
            let mut rows = [[0; 8]; 8];
            for (row, (from, shift)) in rows.iter_mut().zip(from) {
                let from: &[i32; 8] = from[at..].first_chunk().unwrap();
                for t in 0..8 {
                    row[t] = one(from[t], *shift);
                }
            }
            for (t, row) in turn(std::array::from_fn(|c| &rows[c])).iter().enumerate() {
                to[(at + t) * channels..][..8].copy_from_slice(row);
            }
            at += 8;
        }
    } else if let [(a, first), (b, second)] = from {
        for ((to, a), b) in to[2 * at..].chunks_exact_mut(2).zip(&a[at..]).zip(&b[at..]) {
            (to[0], to[1]) = (one(*a, *first), one(*b, *second));
        }
        return;
    }
    for (c, (from, shift)) in from.iter().enumerate().filter(|_| at < samples) {
        for (to, v) in to[at * channels + c..].iter_mut().step_by(channels).zip(&from[at..]) {
            *to = one(*v, *shift);
        }
    }
}
