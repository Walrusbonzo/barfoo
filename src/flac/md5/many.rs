//! Eight MD5s at once, one in each lane of AVX2's vectors. Written for barfoo.
//!
//! One hash can't use vectors, as every step waits for the one before. Eight unrelated ones take
//! about as long as one and a half.
use super::K;
use std::arch::x86_64::*;

pub(super) const LANES: usize = 8;

/// Hashes the first `count` blocks of each lane into its state.
pub(super) fn transform(states: &mut [[u32; 4]; LANES], blocks: &[&[[u8; 64]]; LANES], count: usize) {
    assert!(available() && blocks.iter().all(|b| b.len() >= count));
    // SAFETY: the processor has what each needs, and the blocks are there.
    unsafe {
        if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vl") {
            avx512(states, blocks, count)
        } else {
            avx2(states, blocks, count)
        }
    }
}

pub(super) fn available() -> bool {
    is_x86_feature_detected!("avx2")
}

/// The words of all eight blocks, turned so that each vector has one word of each.
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn words(blocks: &[&[[u8; 64]]; LANES], at: usize) -> [__m256i; 16] {
    let mut out = [_mm256_setzero_si256(); 16];
    for half in 0..2 {
        let mut r = [_mm256_setzero_si256(); 8];
        for (r, b) in r.iter_mut().zip(blocks) {
            *r = _mm256_loadu_si256(b.as_ptr().add(at).cast::<__m256i>().add(half));
        }
        let mut t = r;
        for i in 0..4 {
            t[2 * i] = _mm256_unpacklo_epi32(r[2 * i], r[2 * i + 1]);
            t[2 * i + 1] = _mm256_unpackhi_epi32(r[2 * i], r[2 * i + 1]);
        }
        for i in [0, 4] {
            r[i] = _mm256_unpacklo_epi64(t[i], t[i + 2]);
            r[i + 1] = _mm256_unpackhi_epi64(t[i], t[i + 2]);
            r[i + 2] = _mm256_unpacklo_epi64(t[i + 1], t[i + 3]);
            r[i + 3] = _mm256_unpackhi_epi64(t[i + 1], t[i + 3]);
        }
        for i in 0..4 {
            out[8 * half + i] = _mm256_permute2x128_si256::<0x20>(r[i], r[i + 4]);
            out[8 * half + i + 4] = _mm256_permute2x128_si256::<0x31>(r[i], r[i + 4]);
        }
    }
    out
}

macro_rules! version {
    ($name:ident, $features:literal, $f:ident $g:ident $h:ident $i:ident $rotate:ident) => {
        #[target_feature(enable = $features)]
        unsafe fn $name(states: &mut [[u32; 4]; LANES], blocks: &[&[[u8; 64]]; LANES], count: usize) {
            let mut s: [__m256i; 4] = std::array::from_fn(|w| {
                let lane: [u32; LANES] = std::array::from_fn(|l| states[l][w]);
                std::mem::transmute(lane)
            });
            for at in 0..count {
                let m = words(blocks, at);
                let [mut a, mut b, mut c, mut d] = s;
                // `$x` steps from the start; the word is `$mul * step + $first`.
                macro_rules! step {
                    ($func:ident, $x:expr, $mul:literal, $first:literal, $by:literal) => {
                        let ready = _mm256_add_epi32(a, _mm256_add_epi32(m[($mul * $x + $first) % 16], _mm256_set1_epi32(K[$x] as i32)));
                        let sum = $func!(ready, b, c, d);
                        a = d;
                        d = c;
                        c = b;
                        b = _mm256_add_epi32($rotate!(sum, $by), b);
                    };
                }
                macro_rules! round {
                    ($func:ident, $from:literal, $mul:literal, $first:literal, $r0:literal $r1:literal $r2:literal $r3:literal) => {
                        round!(@ $func, $mul, $first, $r0 $r1 $r2 $r3, ($from) ($from + 4) ($from + 8) ($from + 12));
                    };
                    (@ $func2:ident, $mul2:literal, $first2:literal, $s0:literal $s1:literal $s2:literal $s3:literal, $x0:tt $x1:tt $x2:tt $x3:tt) => {
                        round!(# $func2, $mul2, $first2, $s0 $s1 $s2 $s3, $x0);
                        round!(# $func2, $mul2, $first2, $s0 $s1 $s2 $s3, $x1);
                        round!(# $func2, $mul2, $first2, $s0 $s1 $s2 $s3, $x2);
                        round!(# $func2, $mul2, $first2, $s0 $s1 $s2 $s3, $x3);
                    };
                    (# $func3:ident, $mul3:literal, $first3:literal, $q0:literal $q1:literal $q2:literal $q3:literal, $x:tt) => {
                        step!($func3, $x, $mul3, $first3, $q0);
                        step!($func3, $x + 1, $mul3, $first3, $q1);
                        step!($func3, $x + 2, $mul3, $first3, $q2);
                        step!($func3, $x + 3, $mul3, $first3, $q3);
                    };
                }
                round!($f, 0, 1, 0, 7 12 17 22);
                round!($g, 16, 5, 1, 5 9 14 20);
                round!($h, 32, 3, 5, 4 11 16 23);
                round!($i, 48, 7, 0, 6 10 15 21);
                for (s, x) in s.iter_mut().zip([a, b, c, d]) {
                    *s = _mm256_add_epi32(*s, x);
                }
            }
            for (w, s) in s.into_iter().enumerate() {
                let lane: [u32; LANES] = std::mem::transmute(s);
                for (state, x) in states.iter_mut().zip(lane) {
                    state[w] = x;
                }
            }
        }
    };
}

// Each gives `$x` plus the round's function of the other three. `$b` is the newest, so it goes in
// as late as it can.
macro_rules! f2 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        _mm256_add_epi32($x, _mm256_xor_si256($d, _mm256_and_si256($b, _mm256_xor_si256($c, $d))))
    };
}
macro_rules! g2 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        // The two halves have no bits in common.
        _mm256_add_epi32(_mm256_add_epi32($x, _mm256_andnot_si256($d, $c)), _mm256_and_si256($b, $d))
    };
}
macro_rules! h2 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        _mm256_add_epi32($x, _mm256_xor_si256($b, _mm256_xor_si256($c, $d)))
    };
}
macro_rules! i2 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        _mm256_add_epi32($x, _mm256_xor_si256($c, _mm256_or_si256($b, _mm256_xor_si256($d, _mm256_set1_epi32(-1)))))
    };
}
macro_rules! rotate2 {
    ($x:expr, $by:literal) => {
        _mm256_or_si256(_mm256_slli_epi32::<$by>($x), _mm256_srli_epi32::<{ 32 - $by }>($x))
    };
}
version!(avx2, "avx2", f2 g2 h2 i2 rotate2);

macro_rules! f5 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        _mm256_add_epi32($x, _mm256_ternarylogic_epi32::<0xca>($b, $c, $d))
    };
}
macro_rules! g5 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        _mm256_add_epi32($x, _mm256_ternarylogic_epi32::<0xe4>($b, $c, $d))
    };
}
macro_rules! h5 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        _mm256_add_epi32($x, _mm256_ternarylogic_epi32::<0x96>($b, $c, $d))
    };
}
macro_rules! i5 {
    ($x:expr, $b:expr, $c:expr, $d:expr) => {
        _mm256_add_epi32($x, _mm256_ternarylogic_epi32::<0x39>($b, $c, $d))
    };
}
macro_rules! rotate5 {
    ($x:expr, $by:literal) => {
        _mm256_rol_epi32::<$by>($x)
    };
}
version!(avx512, "avx2,avx512f,avx512vl", f5 g5 h5 i5 rotate5);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_versions_agree_with_the_portable_one() {
        if !available() {
            return;
        }
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let data: Vec<[u8; 64]> = (0..LANES * 9)
            .map(|_| {
                std::array::from_fn(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
            })
            .collect();
        let blocks: [&[[u8; 64]]; LANES] = std::array::from_fn(|l| &data[l * 9..(l + 1) * 9]);
        let start: [[u32; 4]; LANES] = std::array::from_fn(|l| [l as u32, 0xefcdab89, 0x98badcfe, !(l as u32)]);
        for count in [0, 1, 9] {
            let mut want = start;
            for (state, blocks) in want.iter_mut().zip(blocks) {
                for block in &blocks[..count] {
                    super::super::transform_portable(state, block);
                }
            }
            let mut got = start;
            // SAFETY: AVX2 is there.
            unsafe { avx2(&mut got, &blocks, count) };
            assert_eq!(got, want);
            let mut got = start;
            // Whichever is best here.
            transform(&mut got, &blocks, count);
            assert_eq!(got, want);
        }
    }
}
