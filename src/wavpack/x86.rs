//! The predictors' vectors on x86-64, chosen at run time. Written for barfoo.
use super::predict::Pass;
use super::wave::{self, Row, State, Vector};
use super::words::{Entropy, Medians, Put, MOST};
use crate::flac::{
    md5_groups::{f, four, g, h, i, quarter},
    Deferred,
};
use std::arch::{asm, x86_64::*};
use std::mem::{offset_of, size_of};

// The loop of `wave::steps` in assembly. Compiled from Rust it keeps its state in memory, and
// each step then waits for the last one's stores.
//
// rdi is the state, rsi the frame coming in, rdx the row being made, ecx the steps left, and
// r8d says which groups (vectors) have far terms (bit g) and terms across the channels
// (bit 4 + g). A group's last results are in ymm0 to ymm3 and its weights in ymm4 to ymm7;
// ymm8 is 1023 and ymm9 is 512.

/// ymm10: the group's input, the last results moved up by one predictor.
macro_rules! slide {
    ($out:literal, $below:literal) => {
        concat!("vperm2i128 ymm10, ", $below, ", ", $out, ", 0x21\n vpalignr ymm10, ", $out, ", ymm10, 8\n")
    };
}
/// ymm11: the predictions from `$h`, the last samples. With the channels' far and other terms.
macro_rules! predict {
    ($g:literal, $h:literal) => {
        concat!(
            "vpsllvd ymm11, ", $h, ", [rdi + {half} + 32*", $g, "]\n vpsubd ymm12, ", $h, ", [rdx - 256 + 32*", $g, "]\n",
            "vpand ymm11, ymm11, [rdi + {near} + 32*", $g, "]\n vpand ymm12, ymm12, [rdi + {slope} + 32*", $g, "]\n",
            "vpaddd ymm11, ymm11, ymm12\n vpsravd ymm11, ymm11, [rdi + {half} + 32*", $g, "]\n",
            "test r8d, 1 << ", $g, "\n jz 20f\n",
            "mov {t}, [rdi + {far} + 32*", $g, "]\n mov {u}, [rdi + {far} + 32*", $g, " + 16]\n",
            "vmovsd xmm13, qword ptr [rdx + 8*{t}]\n vmovsd xmm14, qword ptr [rdx + 8*{u}]\n",
            "mov {t}, [rdi + {far} + 32*", $g, " + 8]\n mov {u}, [rdi + {far} + 32*", $g, " + 24]\n",
            "vmovhps xmm13, xmm13, qword ptr [rdx + 8*{t}]\n vmovhps xmm14, xmm14, qword ptr [rdx + 8*{u}]\n",
            "vinserti128 ymm13, ymm13, xmm14, 1\n vpand ymm13, ymm13, [rdi + {distant} + 32*", $g, "]\n vpor ymm11, ymm11, ymm13\n",
            "20:\n",
            "test r8d, 16 << ", $g, "\n jz 21f\n",
            "vpshufd ymm13, ", $h, ", 0xb1\n vpand ymm13, ymm13, [rdi + {cross} + 32*", $g, "]\n vpor ymm11, ymm11, ymm13\n",
            "21:\n",
        )
    };
}
/// `$to`: the input and (`vpaddd`) or less (`vpsubd`) the weighted predictions. The product may
/// take more than 32 bits, so it is made from two parts of the prediction.
macro_rules! apply {
    ($to:literal, $w:literal, $op:literal) => {
        concat!(
            "vpand ymm13, ymm11, ymm8\n vpsrad ymm14, ymm11, 10\n vpmulld ymm13, ymm13, ", $w, "\n vpmulld ymm14, ymm14, ", $w, "\n",
            "vpaddd ymm13, ymm13, ymm9\n vpsrad ymm13, ymm13, 10\n ", $op, " ymm14, ymm10, ymm14\n ", $op, " ", $to, ", ymm14, ymm13\n",
        )
    };
}
macro_rules! decode {
    ($g:literal, $out:literal, $below:literal, $w:literal) => {
        concat!(
            slide!($out, $below), predict!($g, $out), apply!($out, $w, "vpaddd"),
            "vmovdqa ymm12, [rdi + {delta} + 32*", $g, "]\n vpsignd ymm12, ymm12, ymm10\n",
            "test r8d, 16 << ", $g, "\n jz 22f\n",
            // The channel that follows the other's sample of the same frame.
            "vmovdqa ymm15, [rdi + {same} + 32*", $g, "]\n vpshufd ymm13, ", $out, ", 0xb1\n vpand ymm13, ymm13, ymm15\n vpor ymm11, ymm11, ymm13\n",
            apply!("ymm13", $w, "vpaddd"), "vpblendvb ", $out, ", ", $out, ", ymm13, ymm15\n",
            "vpsignd ymm12, ymm12, ymm11\n vpaddd ", $w, ", ", $w, ", ymm12\n",
            "vpminsd ", $w, ", ", $w, ", [rdi + {limit} + 32*", $g, "]\n vpmaxsd ", $w, ", ", $w, ", [rdi + {floor} + 32*", $g, "]\n jmp 23f\n",
            "22:\n vpsignd ymm12, ymm12, ymm11\n vpaddd ", $w, ", ", $w, ", ymm12\n",
            "23:\n vmovdqa [rdx + 32*", $g, "], ", $out, "\n",
        )
    };
}
macro_rules! encode {
    ($g:literal, $out:literal, $below:literal, $w:literal) => {
        concat!(
            slide!($out, $below), "vmovdqa ymm15, [rdx - 128 + 32*", $g, "]\n vmovdqa [rdx + 32*", $g, "], ymm10\n", predict!($g, "ymm15"),
            "test r8d, 16 << ", $g, "\n jz 22f\n",
            "vpshufd ymm13, ymm10, 0xb1\n vpand ymm13, ymm13, [rdi + {same} + 32*", $g, "]\n vpor ymm11, ymm11, ymm13\n",
            "22:\n", apply!($out, $w, "vpsubd"),
            "vmovdqa ymm12, [rdi + {delta} + 32*", $g, "]\n vpsignd ymm12, ymm12, ymm11\n vpsignd ymm12, ymm12, ", $out, "\n vpaddd ", $w, ", ", $w, ", ymm12\n",
            "test r8d, 16 << ", $g, "\n jz 23f\n",
            "vpminsd ", $w, ", ", $w, ", [rdi + {limit} + 32*", $g, "]\n vpmaxsd ", $w, ", ", $w, ", [rdi + {floor} + 32*", $g, "]\n",
            "23:\n",
        )
    };
}
macro_rules! one {
    ($do:ident) => { concat!("vbroadcastsd ymm15, qword ptr [rsi]\n", $do!("0", "ymm0", "ymm15", "ymm4"), "vextracti128 xmm13, ymm0, 1\n") };
}
macro_rules! two {
    ($do:ident) => { concat!($do!("1", "ymm1", "ymm0", "ymm5"), "vbroadcastsd ymm15, qword ptr [rsi]\n", $do!("0", "ymm0", "ymm15", "ymm4"), "vextracti128 xmm13, ymm1, 1\n") };
}
macro_rules! three {
    ($do:ident) => {
        concat!($do!("2", "ymm2", "ymm1", "ymm6"), $do!("1", "ymm1", "ymm0", "ymm5"), "vbroadcastsd ymm15, qword ptr [rsi]\n", $do!("0", "ymm0", "ymm15", "ymm4"), "vextracti128 xmm13, ymm2, 1\n")
    };
}
macro_rules! quad {
    ($do:ident) => {
        concat!(
            $do!("3", "ymm3", "ymm2", "ymm7"), $do!("2", "ymm2", "ymm1", "ymm6"), $do!("1", "ymm1", "ymm0", "ymm5"),
            "vbroadcastsd ymm15, qword ptr [rsi]\n", $do!("0", "ymm0", "ymm15", "ymm4"), "vextracti128 xmm13, ymm3, 1\n"
        )
    };
}
macro_rules! steps {
    ($s:ident, $frame:ident, $count:ident, $g:literal, $code:expr, [$($before:tt)*], [$($after:tt)*], [$($option:tt)*], $($operand:tt)*) => {{
        let mut groups = 0u32;
        for i in 0..8 * $g {
            groups |= ($s.distant[i] as u32 & 1) << (i / 8) | (($s.cross[i] | $s.same[i]) as u32 & 1) << (4 + i / 8);
        }
        let get = |r: &Row, g: usize| _mm256_load_si256(r.as_ptr().add(8 * g).cast());
        let mut out: [__m256i; 4] = std::array::from_fn(|g| get(&$s.out, g));
        let mut weight: [__m256i; 4] = std::array::from_fn(|g| get(&$s.weight, g));
        let row = $s.rows.as_mut_ptr().add(8);
        std::arch::asm!(
            $($before)*
            ".p2align 5", "2:",
            $code,
            "vmovhps qword ptr [rsi + 8 - {back}], xmm13",
            "add rsi, 8", "add rdx, 128",
            $($after)*
            near = const offset_of!(State, near), slope = const offset_of!(State, slope), half = const offset_of!(State, half),
            far = const offset_of!(State, far), distant = const offset_of!(State, distant), cross = const offset_of!(State, cross),
            same = const offset_of!(State, same), delta = const offset_of!(State, delta), limit = const offset_of!(State, limit),
            floor = const offset_of!(State, floor), back = const 32 * $g,
            in("rdi") &mut *$s, inout("rsi") $frame => _, inout("rdx") row => _, inout("ecx") $count as u32 => _, in("r8d") groups,
            t = out(reg) _, u = out(reg) _,
            $($operand)*
            inout("ymm0") out[0], inout("ymm1") out[1], inout("ymm2") out[2], inout("ymm3") out[3],
            inout("ymm4") weight[0], inout("ymm5") weight[1], inout("ymm6") weight[2], inout("ymm7") weight[3],
            in("ymm8") _mm256_set1_epi32(1023), in("ymm9") _mm256_set1_epi32(512),
            out("ymm10") _, out("ymm11") _, out("ymm12") _, out("ymm13") _, out("ymm14") _, out("ymm15") _,
            options($($option)*),
        );
        for g in 0..4 {
            _mm256_store_si256($s.out.as_mut_ptr().add(8 * g).cast(), out[g]);
            _mm256_store_si256($s.weight.as_mut_ptr().add(8 * g).cast(), weight[g]);
        }
    }};
}

/// The audio's MD5, some of which the encoder's `steps` do between frames. MD5 is a chain of
/// steps that each wait for the last one, and so are the predictors: a processor has room for
/// both at once. In the loop that writes the numbers, it hasn't.
#[repr(C)]
struct Hashing {
    /// The block under way, and the end of the last one.
    block: *const [u8; 64],
    end: *const [u8; 64],
    /// The hash before that block, and in the middle of it.
    state: [u32; 4],
    words: [u32; 4],
    /// Where in the assembly to go on, from the block's first steps.
    next: usize,
    /// Whether 4 steps a frame are too few.
    dense: bool,
}
impl Hashing {
    fn new(md5: Option<&Deferred>, frames: usize) -> Self {
        let (blocks, state) = md5.map_or((&[][..], [0; 4]), |m| m.waiting());
        let std::ops::Range { start, end } = blocks.as_ptr_range();
        Self { block: start, end, state, words: state, next: 0, dense: blocks.len() * 16 > frames }
    }
}

// MD5 is the straight line, and calls the predictors' frame (label 2), which returns whether
// it was the last (the zero flag). The other way round, a jump from the frame to the steps
// that are next, is mispredicted nearly every time.

/// Four steps, a frame, and on to the next four, or out with their address.
macro_rules! some {
    ($j:tt, $here:literal, $next:literal) => {
        concat!($here, ":\n", quarter!($j), "lea {next}, [rip + ", $next, "f]\n call 2b\n jz 31f\n")
    };
}
/// Four steps with four more at once.
macro_rules! more {
    ($j:tt, $here:literal) => {
        concat!($here, ":\n", quarter!($j))
    };
}
/// The block's last four and a frame, then on to the next block or to frames alone.
macro_rules! last {
    () => {
        concat!(
            "75:\n", quarter!(15), "mov {u}, [rdi + {work}]\n",
            "add {a:e}, [{u} + {state}]\n add {b:e}, [{u} + {state} + 4]\n add {c:e}, [{u} + {state} + 8]\n add {d:e}, [{u} + {state} + 12]\n",
            "mov [{u} + {state}], {a:e}\n mov [{u} + {state} + 4], {b:e}\n mov [{u} + {state} + 8], {c:e}\n mov [{u} + {state} + 12], {d:e}\n",
            "add {p}, 64\n lea {next}, [rip + 60b]\n call 2b\n jz 31f\n",
            "mov {u}, [rdi + {work}]\n cmp {p}, [{u} + {end}]\n jne 60b\n",
            "30:\n call 2b\n jnz 30b\n",
        )
    };
}
/// `steps!` with one of those before every frame. `{next}` is the address of what to do next.
macro_rules! hashing {
    ($s:ident, $frame:ident, $count:ident, $g:literal, $code:expr, $($four:expr),*) => {{
        let h = &mut *$s.work.cast::<Hashing>();
        let [mut a, mut b, mut c, mut d] = h.words;
        steps!($s, $frame, $count, $g, $code, ["jmp 32f",], [
            "dec ecx", "ret",
            $($four,)*
            "jmp 31f",
            "32:",
            "mov {t}, [rdi + {work}]", "cmp {p}, [{t} + {end}]", "je 30b",
            "lea {t}, [rip + 60b]", "add {next}, {t}", "jmp {next}",
            "31:",
            "lea {t}, [rip + 60b]", "sub {next}, {t}",
        ], [],
            a = inout(reg) a, b = inout(reg) b, c = inout(reg) c, d = inout(reg) d,
            p = inout(reg) h.block, next = inout(reg) h.next,
            work = const offset_of!(State, work), state = const offset_of!(Hashing, state), end = const offset_of!(Hashing, end),
        );
        h.words = [a, b, c, d];
    }};
}
/// 4 steps a frame, for up to 4 bytes a frame.
macro_rules! light {
    ($s:ident, $frame:ident, $count:ident, $g:literal, $code:expr) => {
        hashing!($s, $frame, $count, $g, $code,
            some!(0, "60", "61"), some!(1, "61", "62"), some!(2, "62", "63"), some!(3, "63", "64"),
            some!(4, "64", "65"), some!(5, "65", "66"), some!(6, "66", "67"), some!(7, "67", "68"),
            some!(8, "68", "69"), some!(9, "69", "70"), some!(10, "70", "71"), some!(11, "71", "72"),
            some!(12, "72", "73"), some!(13, "73", "74"), some!(14, "74", "75"), last!())
    };
}
/// 4 and 8 by turns, a block in 11 frames: nearly enough for 6 bytes a frame.
macro_rules! dense {
    ($s:ident, $frame:ident, $count:ident, $g:literal, $code:expr) => {
        hashing!($s, $frame, $count, $g, $code,
            more!(0, "60"), some!(1, "61", "62"), some!(2, "62", "63"), more!(3, "63"),
            some!(4, "64", "65"), some!(5, "65", "66"), more!(6, "66"), some!(7, "67", "68"),
            some!(8, "68", "69"), more!(9, "69"), some!(10, "70", "71"), some!(11, "71", "72"),
            more!(12, "72"), some!(13, "73", "74"), some!(14, "74", "75"), last!())
    };
}

#[derive(Clone, Copy)]
pub(super) struct Avx2(__m256i);
impl super::hybrid::Lanes for Avx2 {
    const PAIRS: usize = 4;
    #[inline(always)]
    unsafe fn load(p: *const i32) -> Self {
        Self(_mm256_loadu_si256(p.cast()))
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut i32) {
        _mm256_storeu_si256(p.cast(), self.0)
    }
    #[inline(always)]
    unsafe fn pairs(a: i32, b: i32) -> Self {
        Self(_mm256_set1_epi64x((a as u32 as u64 | (b as u32 as u64) << 32) as i64))
    }
    #[inline(always)]
    unsafe fn first(self) -> (i32, i32) {
        let x = _mm_cvtsi128_si64(_mm256_castsi256_si128(self.0));
        (x as i32, (x >> 32) as i32)
    }
    #[inline(always)]
    unsafe fn add(self, o: Self) -> Self {
        Self(_mm256_add_epi32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn sub(self, o: Self) -> Self {
        Self(_mm256_sub_epi32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn and(self, o: Self) -> Self {
        Self(_mm256_and_si256(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn or(self, o: Self) -> Self {
        Self(_mm256_or_si256(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn halve(self, mask: Self) -> Self {
        Self(_mm256_blendv_epi8(self.0, _mm256_srai_epi32::<1>(self.0), mask.0))
    }
    #[inline(always)]
    unsafe fn swap(self, mask: Self) -> Self {
        Self(_mm256_blendv_epi8(self.0, _mm256_shuffle_epi32::<0xb1>(self.0), mask.0))
    }
    #[inline(always)]
    unsafe fn apply(self, weight: Self) -> Self {
        <Self as Vector>::apply(self, weight)
    }
    #[inline(always)]
    unsafe fn signed(self, a: Self, b: Self) -> Self {
        <Self as Vector>::signed(self, a, b)
    }
    #[inline(always)]
    unsafe fn clamp(self, most: Self) -> Self {
        let least = _mm256_sub_epi32(_mm256_setzero_si256(), most.0);
        Self(_mm256_max_epi32(_mm256_min_epi32(self.0, most.0), least))
    }
    #[inline(always)]
    unsafe fn sums(self, after: Self) -> Self {
        // Within the halves, then the upper one's to the lower one.
        let x = _mm256_add_epi32(self.0, _mm256_srli_si256::<8>(self.0));
        let upper = _mm256_permute2x128_si256::<0x81>(x, x);
        let x = _mm256_add_epi32(x, _mm256_unpacklo_epi64(upper, upper));
        Self(_mm256_add_epi32(x, _mm256_broadcastq_epi64(_mm256_castsi256_si128(after.0))))
    }
}
impl Vector for Avx2 {
    const PAIRS: usize = 4;
    #[inline(always)]
    unsafe fn load(p: *const i32) -> Self {
        Self(_mm256_loadu_si256(p.cast()))
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut i32) {
        _mm256_storeu_si256(p.cast(), self.0)
    }
    #[inline(always)]
    unsafe fn add(self, o: Self) -> Self {
        Self(_mm256_add_epi32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn sub(self, o: Self) -> Self {
        Self(_mm256_sub_epi32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn and(self, o: Self) -> Self {
        Self(_mm256_and_si256(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn or(self, o: Self) -> Self {
        Self(_mm256_or_si256(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn apply(self, w: Self) -> Self {
        let low = _mm256_mullo_epi32(_mm256_and_si256(self.0, _mm256_set1_epi32(1023)), w.0);
        let high = _mm256_mullo_epi32(_mm256_srai_epi32::<10>(self.0), w.0);
        let low = _mm256_srai_epi32::<10>(_mm256_add_epi32(low, _mm256_set1_epi32(512)));
        Self(_mm256_add_epi32(low, high))
    }
    #[inline(always)]
    unsafe fn double(self, n: Self) -> Self {
        Self(_mm256_sllv_epi32(self.0, n.0))
    }
    #[inline(always)]
    unsafe fn halve(self, n: Self) -> Self {
        Self(_mm256_srav_epi32(self.0, n.0))
    }
    #[inline(always)]
    unsafe fn signed(self, a: Self, b: Self) -> Self {
        Self(_mm256_sign_epi32(_mm256_sign_epi32(self.0, a.0), b.0))
    }
    #[inline(always)]
    unsafe fn clamp(self, low: Self, high: Self) -> Self {
        Self(_mm256_max_epi32(_mm256_min_epi32(self.0, high.0), low.0))
    }
    #[inline(always)]
    unsafe fn swap(self) -> Self {
        Self(_mm256_shuffle_epi32::<0xb1>(self.0))
    }
    #[inline(always)]
    unsafe fn blend(self, o: Self, mask: Self) -> Self {
        Self(_mm256_blendv_epi8(self.0, o.0, mask.0))
    }
    #[inline(always)]
    unsafe fn slide(self, below: Self) -> Self {
        // [below's upper half, own lower half], then eight bytes on.
        let middle = _mm256_permute2x128_si256::<0x21>(below.0, self.0);
        Self(_mm256_alignr_epi8::<8>(self.0, middle))
    }
    #[inline(always)]
    unsafe fn enter(frame: *const [i32; 2]) -> Self {
        Self(_mm256_castpd_si256(_mm256_broadcast_sd(&*frame.cast())))
    }
    #[inline(always)]
    unsafe fn leave(self, frame: *mut [i32; 2]) {
        _mm_storeh_pd(frame.cast(), _mm_castsi128_pd(_mm256_extracti128_si256::<1>(self.0)))
    }
    #[inline(always)]
    unsafe fn gather(p: *const [i32; 2], at: &[isize]) -> Self {
        let two = |i: usize| {
            let low = _mm_load_sd(p.offset(*at.get_unchecked(i)).cast());
            _mm_loadh_pd(low, p.offset(*at.get_unchecked(i + 1)).cast())
        };
        Self(_mm256_castpd_si256(_mm256_insertf128_pd::<1>(_mm256_castpd128_pd256(two(0)), two(2))))
    }
    #[inline(always)]
    unsafe fn all(frame: *const [i32; 2]) -> Self {
        Self::enter(frame)
    }
    #[inline(always)]
    unsafe fn max(self, o: Self) -> Self {
        Self(_mm256_max_epi32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn size(self) -> Self {
        let set = |x: i32| _mm256_set1_epi32(x);
        let table = |of: &'static [u8; 16]| _mm256_broadcastsi128_si256(_mm_loadu_si128(of.as_ptr().cast()));
        let x = _mm256_abs_epi32(self.0);
        let x = _mm256_add_epi32(x, _mm256_srli_epi32::<9>(x));
        // Without the bits that could make the conversion round up.
        let x = _mm256_andnot_si256(_mm256_srli_epi32::<24>(x), x);
        let x = _mm256_srli_epi32::<15>(_mm256_castps_si256(_mm256_cvtepi32_ps(x)));
        let part = _mm256_or_si256(_mm256_and_si256(_mm256_srli_epi32::<4>(x), set(15)), set(0x80808000u32 as i32));
        let a = _mm256_shuffle_epi8(table(&wave::CURVE_A), part);
        let b = _mm256_shuffle_epi8(table(&wave::CURVE_B), part);
        let f = _mm256_and_si256(_mm256_slli_epi32::<8>(x), set(0xf00));
        let more = _mm256_maddubs_epi16(_mm256_or_si256(a, f), _mm256_or_si256(_mm256_slli_epi32::<8>(b), set(25)));
        let x = _mm256_add_epi32(_mm256_sub_epi32(x, set(126 << 8)), _mm256_srli_epi32::<8>(more));
        Self(_mm256_max_epi32(x, _mm256_setzero_si256()))
    }
    /// As `size`, the two in the halves of each lane once they are floats' upper bits.
    #[inline(always)]
    unsafe fn sizes(self, o: Self) -> (Self, Self) {
        macro_rules! float {
            ($x:expr) => {{
                let x = _mm256_abs_epi32($x);
                let x = _mm256_add_epi32(x, _mm256_srli_epi32::<9>(x));
                _mm256_castps_si256(_mm256_cvtepi32_ps(_mm256_andnot_si256(_mm256_srli_epi32::<24>(x), x)))
            }};
        }
        let table = |of: &'static [u8; 16]| _mm256_broadcastsi128_si256(_mm_loadu_si128(of.as_ptr().cast()));
        let set = |x: i16| _mm256_set1_epi16(x);
        // The sign is 0 and the exponent under 160, so 16 bits hold it and the fraction's top 8.
        let (a, b) = (_mm256_srli_epi32::<15>(float!(self.0)), _mm256_slli_epi32::<1>(float!(o.0)));
        let x = _mm256_blend_epi16::<0xaa>(a, b);
        let part = _mm256_and_si256(_mm256_srli_epi16::<4>(x), set(15));
        let part = _mm256_or_si256(part, set(0x8000u16 as i16));
        let a = _mm256_shuffle_epi8(table(&wave::CURVE_A), part);
        let b = _mm256_shuffle_epi8(table(&wave::CURVE_B), part);
        let f = _mm256_slli_epi16::<8>(_mm256_and_si256(x, set(15)));
        let more = _mm256_maddubs_epi16(_mm256_or_si256(a, f), _mm256_or_si256(_mm256_slli_epi16::<8>(b), set(25)));
        let x = _mm256_add_epi16(x, _mm256_srli_epi16::<8>(more));
        // 0 becomes 0.
        let x = _mm256_subs_epu16(x, set(126 << 8));
        let larger = _mm256_max_epu16(x, _mm256_srli_epi32::<16>(x));
        (Self(_mm256_madd_epi16(x, set(1))), Self(_mm256_and_si256(larger, _mm256_set1_epi32(0xffff))))
    }
    #[inline(always)]
    unsafe fn steps<const G: usize, const ENCODE: bool, const CROSS: bool>(s: &mut State, frame: *mut [i32; 2], count: usize) {
        let _ = CROSS;
        steps::<G, ENCODE>(s, frame, count)
    }
}

/// # Safety
/// As for `wave::steps`, with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
unsafe fn steps<const G: usize, const ENCODE: bool>(s: &mut State, frame: *mut [i32; 2], count: usize) {
    const { assert!(size_of::<Row>() == 128) };
    // The decoder has nothing to hash.
    let dense = ENCODE && (*s.work.cast::<Hashing>()).dense;
    match (G, ENCODE, dense) {
        (1, false, _) => steps!(s, frame, count, 1, one!(decode), [], ["dec ecx", "jnz 2b",], [nostack],),
        (2, false, _) => steps!(s, frame, count, 2, two!(decode), [], ["dec ecx", "jnz 2b",], [nostack],),
        (3, false, _) => steps!(s, frame, count, 3, three!(decode), [], ["dec ecx", "jnz 2b",], [nostack],),
        (4, false, _) => steps!(s, frame, count, 4, quad!(decode), [], ["dec ecx", "jnz 2b",], [nostack],),
        (1, true, false) => light!(s, frame, count, 1, one!(encode)),
        (1, true, true) => dense!(s, frame, count, 1, one!(encode)),
        (2, true, false) => light!(s, frame, count, 2, two!(encode)),
        (2, true, true) => dense!(s, frame, count, 2, two!(encode)),
        (3, true, false) => light!(s, frame, count, 3, three!(encode)),
        (3, true, true) => dense!(s, frame, count, 3, three!(encode)),
        (4, true, false) => light!(s, frame, count, 4, quad!(encode)),
        (4, true, true) => dense!(s, frame, count, 4, quad!(encode)),
        _ => unreachable!(),
    }
}

/// Whether to use what is here. `BARFOO_WAVPACK=plain` forces the portable code
/// for PCM, for testing.
pub(super) fn avx2() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| {
        std::env::var_os("BARFOO_WAVPACK").is_none_or(|v| v != "plain")
            && std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
            && std::is_x86_feature_detected!("lzcnt")
    })
}
/// # Safety
/// As for `wave::run`, with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn passes<const ENCODE: bool>(passes: &mut [Pass], frames: &mut [[i32; 2]], n: usize, md5: Option<&mut Deferred>) {
    let mut h = Hashing::new(md5.as_deref(), frames.len());
    let start = h.block;
    wave::all::<Avx2, ENCODE>(passes, frames, n, (&raw mut h).cast());
    if let Some(md5) = md5 {
        // A block under way is left as it was before.
        md5.taken(h.block.offset_from(start) as usize, h.state);
    }
}

/// An AVX-512 version is 6% slower on Zen 4.
///
/// # Safety
/// As for `wave::fan`, with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn fan<const COST: bool, const SUM: bool>(passes: &mut [Pass], frames: &[[i32; 2]], n: usize, limit: u32) -> wave::Fan {
    wave::fans::<Avx2, COST, SUM>(passes, frames, n, limit)
}

/// # Safety
/// As for `wave::train`, with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn train<const BACK: bool>(passes: &mut [Pass], rows: &mut [wave::Abreast], first: usize, count: usize, n: usize) {
    wave::trains::<Avx2, BACK>(passes, rows, first, count, n)
}

/// What the assembly in `words` works from. The tables are `MOVES` again, turned about.
#[repr(C, align(32))]
struct WordState {
    add: [[u32; 4]; 4],
    times: [[u32; 4]; 4],
    shift: [u32; 4],
    one: [u32; 4],
    two: [u32; 4],
    bias: [u32; 4],
    channels: [WordChannel; 2],
    /// Where to stop: loading may go on 24 bytes from here.
    end: *const u8,
    frames_end: *mut [i32; 2],
}
#[repr(C, align(32))]
#[derive(Default)]
struct WordChannel {
    /// For classes 0, 1 and 2 up: the value's bits less one, and the class's highest value
    /// less the next power of two but one.
    class: [[u32; 2]; 4],
    /// The lowest value of classes 0 to 3.
    low: [u32; 4],
    /// The classes' widths.
    width: [u32; 4],
}

/// One sample of channel `$c`, its medians in `$m`. Leaves by `$out` with nothing of it used.
///
/// A sample can't start before the last one's length is known, so what counts is how long that
/// takes: about 16 cycles, from the bits to the class (`edx`), its width (`rcx`) and the shifts of
/// the bits (`r12`). The medians and what is worked out from them have until the channel's
/// next sample.
macro_rules! word {
    ($c:literal, $m:literal, $out:literal) => {
        concat!(
            // Refill: r12 the bits, r13 how many count, r14 the next byte.
            "mov rax, [r14]\n shlx rax, rax, r13\n or r12, rax\n",
            "mov ecx, r13d\n xor ecx, 63\n shr ecx, 3\n add r14, rcx\n or r13d, 56\n",
            // Both first medians near the bottom: zeros may come as runs.
            "mov eax, [rdi + {chan} + {low} + 4]\n add eax, [rdi + {chan} + {size} + {low} + 4]\n cmp eax, 2\n je ", $out, "f\n",
            // Unary code, unless the last sample said this one has none (r15 is 0, else -1).
            "mov rax, r12\n not rax\n tzcnt rax, rax\n and eax, r15d\n cmp eax, 15\n ja ", $out, "f\n",
            "mov ecx, eax\n sub ecx, r15d\n shrx r12, r12, rcx\n sub r13d, ecx\n",
            "mov edx, eax\n shr edx, 1\n add edx, r11d\n",
            "mov r11d, eax\n and r11d, 1\n not r15d\n sub r15d, r11d\n",
            // The class's shape.
            "mov rcx, [rdi + {chan} + ", $c, "*{size}]\n cmp edx, 1\n",
            "cmovae rcx, [rdi + {chan} + ", $c, "*{size} + 8]\n cmova rcx, [rdi + {chan} + ", $c, "*{size} + 16]\n",
            "mov r8d, 3\n cmp edx, 3\n cmovb r8d, edx\n sub edx, r8d\n",
            "imul edx, [rdi + {chan} + ", $c, "*{size} + {width} + 8]\n add edx, [rdi + {chan} + ", $c, "*{size} + {low} + 4*r8]\n",
            // Move the medians, and work out the classes for the next time.
            "shl r8d, 4\n vpaddd xmm2, ", $m, ", [rdi + r8]\n vpsrlvd xmm2, xmm2, xmm12\n vpmulld xmm2, xmm2, [rdi + r8 + {times}]\n vpaddd ", $m, ", ", $m, ", xmm2\n",
            "vpsrld xmm2, ", $m, ", 4\n vpaddd xmm3, xmm2, xmm13\n vmovdqa [rdi + {chan} + ", $c, "*{size} + {width}], xmm3\n",
            "vpslldq xmm3, xmm3, 4\n vpslldq xmm4, xmm3, 4\n vpaddd xmm3, xmm3, xmm4\n vpslldq xmm4, xmm4, 4\n vpaddd xmm3, xmm3, xmm4\n",
            "vmovdqa [rdi + {chan} + ", $c, "*{size} + {low}], xmm3\n",
            // The highest set bit, by way of a float's exponent. The bit below it is cleared
            // first, so that nothing rounds up.
            "vpor xmm3, xmm2, xmm13\n vpsrld xmm4, xmm3, 1\n vpandn xmm3, xmm4, xmm3\n vcvtdq2ps xmm3, xmm3\n vpsrld xmm3, xmm3, 23\n vpsubd xmm3, xmm3, xmm15\n",
            "vpsllvd xmm4, xmm14, xmm3\n vpsubd xmm4, xmm2, xmm4\n vpunpckldq xmm5, xmm3, xmm4\n vpunpckhdq xmm6, xmm3, xmm4\n",
            "vmovdqa [rdi + {chan} + ", $c, "*{size}], xmm5\n vmovdqa [rdi + {chan} + ", $c, "*{size} + 16], xmm6\n",
            // The value: n - 1 bits (eax), and one more when that isn't enough (r9d not negative).
            "bzhi rax, r12, rcx\n shrx r12, r12, rcx\n sub r13d, ecx\n rorx r9, rcx, 32\n lea r9d, [r9 + rax + 1]\n",
            "mov r10d, r12d\n and r10d, 1\n add r10d, r9d\n add r10d, eax\n mov rcx, r12\n shr rcx, 1\n",
            "test r9d, r9d\n cmovs r10d, eax\n cmovns r12, rcx\n shr r9d, 31\n lea r13d, [r13 + r9 - 2]\n",
            // The sign.
            "mov eax, r12d\n and eax, 1\n neg eax\n shr r12, 1\n add edx, r10d\n xor edx, eax\n mov [rsi + 4*", $c, "], edx\n",
        )
    };
}

/// Reads whole frames for as long as nothing unusual comes: runs of zeros, very long codes and
/// the last bytes are left to `Words::read_any`. Returns how many it did, and how many samples of
/// the next.
///
/// # Safety
/// Only with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn words<const N: usize>(w: &mut super::words::Words, frames: &mut [[i32; 2]]) -> (usize, usize) {
    use super::words::MOVES;
    if w.at + 24 > w.bytes.len() || frames.is_empty() {
        return (0, 0);
    }
    let start = frames.as_mut_ptr();
    let table = |f: fn((u32, u32)) -> u32| MOVES.map(|m| [f(m[0]), f(m[1]), f(m[2]), 0]);
    let mut s = WordState {
        add: table(|m| m.0),
        times: table(|m| m.1),
        shift: [7, 6, 5, 0],
        one: [1; 4],
        two: [2; 4],
        bias: [127; 4],
        channels: Default::default(),
        end: w.bytes.as_ptr().add(w.bytes.len() - 24),
        frames_end: start.add(frames.len()),
    };
    for (c, m) in s.channels.iter_mut().zip(&w.medians) {
        let max = m.map(|m| m >> 4);
        for (class, max) in c.class.iter_mut().zip(max) {
            let short = 31 - (max | 1).leading_zeros();
            *class = [short, max.wrapping_sub(2 << short)];
        }
        c.width = [max[0] + 1, max[1] + 1, max[2] + 1, 1];
        c.low = [0, c.width[0], c.width[0].wrapping_add(c.width[1]), c.width[0].wrapping_add(c.width[1]).wrapping_add(c.width[2])];
    }
    let (idle, more) = match w.held {
        None => (0, 0),
        Some(b) => (1 - b, b),
    };
    let four = |m: [u32; 3]| _mm_setr_epi32(m[0] as i32, m[1] as i32, m[2] as i32, 0);
    let (mut left, mut right) = (four(w.medians[0]), four(w.medians[1]));
    let (mut at, mut out) = (w.bytes.as_ptr().add(w.at), start);
    let (mut read, mut more, mut samples) = (idle.wrapping_sub(1), more, 0u32);
    macro_rules! run {
        ($($code:expr),*) => {
            std::arch::asm!(
                "vmovdqa xmm12, [rdi + {shift}]", "vmovdqa xmm13, [rdi + {one}]",
                "vmovdqa xmm14, [rdi + {two}]", "vmovdqa xmm15, [rdi + {bias}]",
                ".p2align 5",
                "2:",
                "cmp r14, [rdi + {end}]", "ja 3f",
                $($code,)*
                "add rsi, 8", "cmp rsi, [rdi + {frames_end}]", "jb 2b",
                "3:", "xor eax, eax", "jmp 5f",
                "4:", "mov eax, 1",
                "5:",
                times = const offset_of!(WordState, times), shift = const offset_of!(WordState, shift),
                one = const offset_of!(WordState, one), two = const offset_of!(WordState, two),
                bias = const offset_of!(WordState, bias), chan = const offset_of!(WordState, channels),
                end = const offset_of!(WordState, end), frames_end = const offset_of!(WordState, frames_end),
                size = const size_of::<WordChannel>(), low = const offset_of!(WordChannel, low), width = const offset_of!(WordChannel, width),
                in("rdi") &mut s, inout("rsi") out, inout("r14") at, inout("r12") w.cache, inout("r13d") w.left,
                inout("r15d") read, inout("r11d") more, out("eax") samples,
                out("rcx") _, out("rdx") _, out("r8") _, out("r9") _, out("r10") _,
                inout("xmm0") left, inout("xmm1") right,
                out("xmm2") _, out("xmm3") _, out("xmm4") _, out("xmm5") _, out("xmm6") _,
                out("xmm12") _, out("xmm13") _, out("xmm14") _, out("xmm15") _,
                options(nostack),
            )
        };
    }
    if N == 2 {
        run!(word!("0", "xmm0", "3"), word!("1", "xmm1", "4"))
    } else {
        run!(word!("0", "xmm0", "3"))
    }
    w.at = at.offset_from(w.bytes.as_ptr()) as usize;
    w.held = match (read, more) {
        (0, _) => Some(0),
        (_, 1) => Some(1),
        _ => None,
    };
    let three = |v: __m128i| {
        let mut m = [0u32; 4];
        _mm_storeu_si128(m.as_mut_ptr().cast(), v);
        [m[0], m[1], m[2]]
    };
    w.medians = [three(left), three(right)];
    (out.offset_from(start) as usize, samples as usize)
}

/// `Words::read` for this processor.
///
/// # Safety
/// Only with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn read_words<const N: usize>(w: &mut super::words::Words, mut frames: &mut [[i32; 2]]) -> anyhow::Result<()> {
    while !frames.is_empty() {
        let (done, samples) = words::<N>(w, frames);
        // Whatever stopped it, and a few frames more so as not to come back for each.
        let rest = &mut frames[done..];
        let few = rest.len().min(8);
        w.read_any::<N>(&mut rest[..few], samples)?;
        frames = &mut frames[done + few..];
    }
    Ok(())
}

/// `Entropy::write` for one channel.
///
/// # Safety
/// Only with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn write_one(e: &mut Entropy, frames: &[[i32; 2]]) -> Vec<u8> {
    e.write::<1, [[u32; 3]; 2]>(frames)
}
/// `Entropy::write` for two, whose classes and medians are worked out together.
///
/// # Safety
/// Only with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn write_two(e: &mut Entropy, frames: &[[i32; 2]]) -> Vec<u8> {
    if avx512() {
        e.write::<2, Both<true>>(frames)
    } else {
        e.write::<2, Both<false>>(frames)
    }
}
/// A channel in each half: its medians, and nothing. Made only by `write_two`; `WIDE` has AVX-512.
#[derive(Clone, Copy)]
struct Both<const WIDE: bool>(__m256i);
impl<const WIDE: bool> Medians for Both<WIDE> {
    #[inline(always)]
    fn new([l, r]: [[u32; 3]; 2]) -> Self {
        // SAFETY: only used where there is AVX2, here and below.
        Self(unsafe { _mm256_loadu_si256([l[0], l[1], l[2], 0, r[0], r[1], r[2], 0].as_ptr().cast()) })
    }
    #[inline(always)]
    fn get(self) -> [[u32; 3]; 2] {
        let mut m = [0u32; 8];
        unsafe { _mm256_storeu_si256(m.as_mut_ptr().cast(), self.0) };
        [[m[0], m[1], m[2]], [m[4], m[5], m[6]]]
    }
    #[inline(always)]
    fn write(&mut self, frames: &[[i32; 2]], p: &mut Put, bytes: &mut [u8]) -> usize {
        // SAFETY: only used where there is AVX2.
        unsafe {
            if WIDE {
                write_frames_512(self, frames, p, bytes)
            } else {
                write_frames(self, frames, p, bytes)
            }
        }
    }
}

/// What `write_frames` calculates with.
#[repr(C, align(32))]
struct Tables {
    numbers: [[i32; 8]; 12],
    codes: [[u8; 8]; 80],
    /// By the comparisons' signs, a channel's in each half byte: the two classes, for a shuffle
    /// that takes theirs of eight lanes. It ignores the higher bits, and there both are in one number.
    pick: [[u32; 2]; 256],
}
static TABLES: Tables = Tables {
    numbers: [
        // the first medians' bits that mean 4 or more, and 2 or more
        [-4, 0, 0, 0, -2, 0, 0, 0],
        // the first sample to the first four lanes, the second to the others
        [0x0302_0100, 0x0302_0100, 0x0302_0100, 0x0302_0100, 0x0706_0504, 0x0706_0504, 0x0706_0504, 0x0706_0504],
        [0, 1, 2, 3, 0, 1, 2, 3],
        // how the medians move: see `MOVES`
        [128, 64, 32, 0, 128, 64, 32, 0],
        [126, 62, 30, 0, 126, 62, 30, 0],
        [7, 6, 5, 0, 7, 6, 5, 0],
        [1; 8],
        [(1 << 24) - 1; 8],
        // a float's exponent, and what makes that the length less one of a short value and its sign
        [0x7f80_0000; 8],
        [-125; 8],
        // the highest bit, and a length less the zeros above the highest value
        [i32::MIN; 8],
        [32; 8],
    ],
    codes: super::words::CODES,
    pick: {
        let mut all = [[0; 2]; 256];
        let mut i = 0;
        while i < 16 {
            let (a, b) = (i as u32 / 4, i as u32 % 4);
            all[((14u8 << a & 15) | (14u8 << b & 15) << 4) as usize] = [a | (i as u32) << 8, 4 + b];
            i += 1;
        }
        all
    },
};

/// `Medians::write` for two channels: a frame's classes, medians, values and lengths are worked out
/// as vectors, and the word held back and the first of these two are appended in one go.
///
/// `value` is how the two samples' `{x}`, the part of a class, and `{max}`, the class's highest, become
/// words in `{x}` and their lengths in `{lens}`. It leaves by `jnz 5f` where the class is above 3.
macro_rules! frame_writer {
    ($name:ident, $features:literal, [$($value:literal)*], [$($mask:tt)*]) => {
        /// # Safety
        /// Only where the processor has the features.
        #[target_feature(enable = $features)]
        unsafe fn $name<const WIDE: bool>(medians: &mut Both<WIDE>, frames: &[[i32; 2]], p: &mut Put, bytes: &mut [u8]) -> usize {
            if frames.is_empty() || p.ones > 6 {
                return 0;
            }
            assert!(bytes.len() - p.at >= 7 * frames.len() + 8 && p.used < 8);
            let mut state = if p.unary == 0 { 0 } else { 16 + 8 * p.ones as u64 };
            let mut at = bytes.as_mut_ptr().add(p.at);
            let mut left = -(frames.len() as isize);
            let mut used = p.used as u64;
            // Where the second of two samples has them.
            let held = |x: u32| _mm256_setr_epi32(0, x as i32, 0, 0, 0, 0, 0, 0);
            let (body, len);
            // SAFETY: reads the frames there are, and the tables within their bounds: only the 16 pairs of
            // signs in `pick` can come up, as the lowest values rise. An append is at most MOST bits, which
            // moves `at` on by at most 7 bytes, and stores 8.
            asm!(
                ".p2align 5",
                "2:",
                // A run of zeros needs both first medians under 2. It may begin with the second sample,
                // and the first one can take 2 off its median before that.
                "vptest {m}, [{k}]",
                "jz 5f",
                "vpbroadcastq {x}, qword ptr [{end} + 8 * {left}]",
                "vpsrld {max}, {m}, 4",
                "vpsrad {sign}, {x}, 31",
                "vpxor {x}, {x}, {sign}",
                "vpshufb {x}, {x}, [{k} + 32]",
                // {x}: the samples less each class's lowest value
                "vpslldq {t}, {max}, 4",
                "vpslldq {u}, {max}, 8",
                "vpaddd {t}, {t}, {u}",
                "vpslldq {u}, {max}, 12",
                "vpaddd {t}, {t}, {u}",
                "vpsubd {x}, {x}, [{k} + 64]",
                "vpsubd {x}, {x}, {t}",
                "vmovmskps {a:e}, {x}",
                // {u}: the next medians. Those of classes gone past go up, that of the sample's own down.
                "vpaddd {u}, {m}, [{k} + 96]",
                "vpaddd {v}, {m}, [{k} + 128]",
                "vpsrlvd {u}, {u}, [{k} + 160]",
                "vpsrlvd {v}, {v}, [{k} + 160]",
                "vpaddd {t}, {u}, {u}",
                "vpaddd {v}, {v}, {v}",
                "vpaddd {u}, {u}, {m}",
                "vpaddd {t}, {t}, {t}",
                "vpsubd {v}, {m}, {v}",
                "vpaddd {u}, {u}, {t}",
                "vpsrldq {t}, {x}, 4",
                "vblendvps {u}, {u}, {v}, {t}",
                "vblendvps {u}, {u}, {m}, {x}",
                // {x}: each sample's part of its class, {max}: the class's highest
                "vmovq {t:x}, qword ptr [{k} + 8 * {a} + {picks}]",
                "mov {a:e}, dword ptr [{k} + 8 * {a} + {picks}]",
                "vpshufd {max}, {max}, 0xa4",
                "vpermd {x}, {t}, {x}",
                "vpermd {max}, {t}, {max}",
                "shr {a:e}, 8",
                concat!($($value, "\n"),*),
                // The word held back, and the first of these. {state} is a multiple of 16 but for here.
                "add {state:e}, {a:e}",
                "movzx {a:e}, byte ptr [{k} + 8 * {state} + {code} + 2]",
                "movzx {b:e}, byte ptr [{k} + 8 * {state} + {code} + 3]",
                "shlx {w}, {body}, {a}",
                "vmovq {body}, {x:x}",
                "or {w:l}, byte ptr [{k} + 8 * {state} + {code}]",
                "add {a:e}, {len:e}",
                "vmovq {len}, {lens:x}",
                "mov {c:e}, {body:e}",
                "shlx {c}, {c}, {b}",
                "or {c:l}, byte ptr [{k} + 8 * {state} + {code} + 1]",
                "add {b:e}, {a:e}",
                "add {b:e}, {len:e}",
                "shlx {c}, {c}, {a}",
                "cmp {b:e}, {most}",
                "ja 5f",
                "or {w}, {c}",
                "shlx {w}, {w}, {used}",
                "or {bits}, {w}",
                "mov qword ptr [{at}], {bits}",
                "add {used:e}, {b:e}",
                "mov {a:e}, {used:e}",
                "shr {a:e}, 3",
                "add {at}, {a}",
                "mov {b:e}, {used:e}",
                "and {b:e}, 56",
                "shrx {bits}, {bits}, {b}",
                "and {used:e}, 7",
                "movzx {state:e}, byte ptr [{k} + 8 * {state} + {code} + 4]",
                "shr {body}, 32",
                "shr {len}, 32",
                "vmovdqa {m}, {u}",
                "vmovdqa {held_body:x}, {x:x}",
                "vmovdqa {held_len:x}, {lens:x}",
                "inc {left}",
                "jnz 2b",
                "5:",
                $(out($mask) _,)*
                m = inout(ymm_reg) medians.0,
                held_body = inout(ymm_reg) held(p.body) => body,
                held_len = inout(ymm_reg) held(p.len) => len,
                x = out(ymm_reg) _,
                max = out(ymm_reg) _,
                sign = out(ymm_reg) _,
                power = out(ymm_reg) _,
                lens = out(ymm_reg) _,
                t = out(ymm_reg) _,
                u = out(ymm_reg) _,
                v = out(ymm_reg) _,
                k = in(reg) &TABLES,
                code = const std::mem::offset_of!(Tables, codes),
                picks = const std::mem::offset_of!(Tables, pick),
                most = const MOST,
                end = in(reg) frames.as_ptr().add(frames.len()),
                left = inout(reg) left,
                state = inout(reg) state,
                at = inout(reg) at,
                bits = inout(reg) p.bits,
                used = inout(reg) used,
                body = inout(reg) p.body as u64 => _,
                len = inout(reg) p.len as u64 => _,
                a = out(reg) _,
                b = out(reg) _,
                c = out(reg) _,
                w = out(reg) _,
                options(nostack),
            );
            p.at = at.offset_from(bytes.as_ptr()) as usize;
            p.used = used as u32;
            p.unary = (state > 15) as u32;
            p.ones = (state as u32 / 16).saturating_sub(1) * 2;
            p.body = _mm256_extract_epi32::<1>(body) as u32;
            p.len = _mm256_extract_epi32::<1>(len) as u32;
            (frames.len() as isize + left) as usize
        }
    };
}
frame_writer! {
    write_frames,
    "avx2,bmi1,bmi2,lzcnt",
    [
        "vpcmpgtd {t:x}, {x:x}, {max:x}"
        "vpcmpgtd {v:x}, {max:x}, [{k} + 224]"
        "vpor {t:x}, {t:x}, {v:x}"
        "vmovq {b}, {t:x}"
        "test {b}, {b}"
        "jnz 5f"
        // {max}: how many values are a bit shorter, {power}: the highest bit of the longest of those
        "vpor {t:x}, {max:x}, [{k} + 192]"
        "vcvtdq2ps {t:x}, {t:x}"
        "vpsrld {v:x}, {t:x}, 23"
        "vpand {t:x}, {t:x}, [{k} + 256]"
        "vcvttps2dq {power:x}, {t:x}"
        "vpaddd {t:x}, {power:x}, {power:x}"
        "vpsubd {max:x}, {t:x}, {max:x}"
        "vpsubd {max:x}, {max:x}, [{k} + 192]"
        // {t}: is it one of them
        "vpcmpgtd {t:x}, {max:x}, {x:x}"
        "vpaddd {lens:x}, {v:x}, [{k} + 288]"
        "vpaddd {lens:x}, {lens:x}, {t:x}"
        // the others' lowest bit goes last
        "vpaddd {max:x}, {max:x}, {x:x}"
        "vpand {v:x}, {max:x}, [{k} + 192]"
        "vpsrld {max:x}, {max:x}, 1"
        "vpcmpeqd {v:x}, {v:x}, [{k} + 192]"
        "vpand {v:x}, {v:x}, {power:x}"
        "vpor {max:x}, {max:x}, {v:x}"
        "vpblendvb {x:x}, {max:x}, {x:x}, {t:x}"
        // and the sign above it all
        "vpandn {t:x}, {t:x}, {power:x}"
        "vpaddd {t:x}, {t:x}, {power:x}"
        "vpand {t:x}, {t:x}, {sign:x}"
        "vpor {x:x}, {x:x}, {t:x}"
    ],
    []
}
frame_writer! {
    write_frames_512,
    "avx2,bmi1,bmi2,lzcnt,avx512f,avx512vl,avx512cd",
    [
        "vpcmpgtd {t:x}, {x:x}, {max:x}"
        "vmovq {b}, {t:x}"
        "test {b}, {b}"
        "jnz 5f"
        "vpord {t:x}, {max:x}, [{k} + 192]"
        "vplzcntd {t:x}, {t:x}"
        "vmovdqa {v:x}, [{k} + 320]"
        "vpsrlvd {power:x}, {v:x}, {t:x}"
        "vmovdqa {v:x}, [{k} + 352]"
        "vpsubd {lens:x}, {v:x}, {t:x}"
        "vpaddd {t:x}, {power:x}, {power:x}"
        "vpsubd {max:x}, {t:x}, {max:x}"
        "vpsubd {max:x}, {max:x}, [{k} + 192]"
        "vpcmpled k1, {max:x}, {x:x}"
        "vpaddd {v:x}, {max:x}, {x:x}"
        "vpaddd {lens:x}{{k1}}, {lens:x}, [{k} + 192]"
        "vpsrld {x:x}{{k1}}, {v:x}, 1"
        "vptestmd k2{{k1}}, {v:x}, [{k} + 192]"
        "vpord {x:x}{{k2}}, {x:x}, {power:x}"
        "vmovdqa32 {power:x}{{k1}}, {t:x}"
        "vpternlogd {x:x}, {power:x}, {sign:x}, 0xf8"
    ],
    ["k1" "k2"]
}
fn avx512() -> bool {
    std::is_x86_feature_detected!("avx512f")
        && std::is_x86_feature_detected!("avx512vl")
        && std::is_x86_feature_detected!("avx512cd")
}

#[cfg(test)]
mod tests {
    /// Both versions, whichever `write_two` takes.
    #[test]
    fn words_as_the_loop_writes_them() {
        if super::avx2() {
            // SAFETY: AVX2 is there, and AVX-512 where it is asked for.
            super::super::words::tests::same_words(|e, frames| unsafe { avx2(e, frames) });
            if super::avx512() {
                super::super::words::tests::same_words(|e, frames| unsafe { super::write_two(e, frames) });
            }
        }
    }
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn avx2(e: &mut super::Entropy, frames: &[[i32; 2]]) -> Vec<u8> {
        e.write::<2, super::Both<false>>(frames)
    }
}
