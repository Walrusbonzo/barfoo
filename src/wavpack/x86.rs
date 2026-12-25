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
        Self(_mm256_srav_epi32(self.0, _mm256_srli_epi32::<31>(mask.0)))
    }
    #[inline(always)]
    unsafe fn swap(self, swapper: Self) -> Self {
        Self(_mm256_shuffle_epi8(self.0, swapper.0))
    }
    #[inline(always)]
    unsafe fn swapper(self) -> Self {
        // For each byte the one it comes from: four further on or back where the mask is set.
        let own = _mm256_set1_epi64x(0x0706_0504_0302_0100);
        let own = _mm256_or_si256(own, _mm256_set_epi64x(0x0808_0808_0808_0808, 0, 0x0808_0808_0808_0808, 0));
        Self(_mm256_xor_si256(own, _mm256_and_si256(self.0, _mm256_set1_epi8(4))))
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
    #[inline(always)]
    unsafe fn total(self) -> Self {
        let x = _mm_add_epi32(_mm256_castsi256_si128(self.0), _mm256_extracti128_si256::<1>(self.0));
        Self(_mm256_castsi128_si256(_mm_add_epi32(x, _mm_srli_si128::<8>(x))))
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

/// What the assembly in `hybrid_frames` works from.
#[repr(C, align(32))]
struct HybridState {
    /// `MOVES`, for each class what to add and then what to multiply by.
    moves: [[[u32; 4]; 2]; 4],
    /// For each channel: the lowest value of classes 0 to 3, and how many values there are in each.
    low: [[u32; 4]; 2],
    width: [[u32; 4]; 2],
    shift: [u32; 4],
    one: [u32; 4],
    /// The levels, those as they count for a frame's limits, and the second channel's limit.
    slow: [u32; 2],
    level: [u32; 2],
    limit: u32,
    /// The second channel's bitrate and 1, the first one's, and 256 less that.
    second: i32,
    bitrate: i32,
    add: i32,
    /// From where on a frame may read too far, in both files, and the frames' end.
    end: [u64; 2],
    frames_end: *mut [i32; 2],
    /// How many bytes the array for what is missing is after that for the frames.
    missing: isize,
    /// `words::exp_part`, and the last eight bits of `words::log` by a number's first nine.
    exp: [u16; 256],
    log: [u8; 512],
}
const HYBRID_TABLES: ([u16; 256], [u8; 512]) = {
    let mut t = ([0; 256], [0; 512]);
    let mut i = 0;
    while i < 256 {
        t.0[i] = super::words::exp_part(i as u32) as u16;
        // The nine bits of a number that isn't 0 begin with a 1.
        t.1[256 + i] = super::words::LOG2[i];
        i += 1;
    }
    t
};

/// Tops up `$bits`: 64 bits of the file from the next one on, with the highest one set. How far that
/// has moved down by the next time says how many were used, of which there may be 56. `$at` is where
/// they are, in bits. Uses rax.
macro_rules! refill {
    ($bits:literal, $at:literal $(, $inverted:literal)?) => {
        concat!(
            "lzcnt rax, ", $bits, "\n add ", $at, ", rax\n mov rax, ", $at, "\n shr rax, 3\n mov ", $bits, ", [rax]\n",
            $($inverted, " ", $bits, "\n",)?
            "mov rax, ", $at, "\n and eax, 7\n shrx ", $bits, ", ", $bits, ", rax\n bts ", $bits, ", 63\n",
        )
    };
}
/// One of ecx values to edx, from `$bits`, whose lower half is `$low`. Uses rax and r9.
macro_rules! coded_value {
    ($bits:literal, $low:literal) => {
        concat!(
            "lea eax, [rcx - 1]\n or eax, 1\n lzcnt eax, eax\n xor eax, 31\n bzhi rdx, ", $bits, ", rax\n",
            "mov r9d, 2\n shlx r9d, r9d, eax\n sub r9d, ecx\n shrx ", $bits, ", ", $bits, ", rax\n",
            "mov eax, ", $low, "\n and eax, 1\n lea eax, [rax + 2*rdx]\n sub eax, r9d\n",
            "cmp edx, r9d\n cmovae edx, eax\n setae al\n movzx eax, al\n shrx ", $bits, ", ", $bits, ", rax\n",
        )
    };
}
/// The next bit says in which half of the ecx values from r8d on it is. Leaves the flags from
/// comparing how many are left with the most that may be.
macro_rules! halve {
    () => {
        "mov eax, ecx\n shr eax, 1\n sub ecx, eax\n lea edx, [r8 + rax]\n shr r10, 1\n cmovnc r8d, edx\n cmovc ecx, eax\n cmp ecx, r9d\n"
    };
}
/// The limit for a size in `$size`, whose lowest byte is `$byte`, to `$to`. Uses rdx.
macro_rules! limit {
    ($size:literal, $size8:literal, $byte:literal, $to:literal) => {
        concat!(
            "xor ", $to, "d, ", $to, "d\n test ", $size, ", ", $size, "\n jle 9f\n",
            "movzx edx, ", $byte, "\n movzx edx, word ptr [rdi + {exp} + 2*rdx]\n shr ", $size, ", 8\n",
            "shlx ", $to, ", rdx, ", $size8, "\n shr ", $to, ", 9\n 9:\n",
        )
    };
}
/// What only one of the two kinds has: `rest` is with the correction file.
macro_rules! only {
    (rest, rest, $code:expr) => { $code };
    (alone, alone, $code:expr) => { $code };
    ($a:ident, $b:ident, $code:expr) => { "" };
}
/// One sample of channel `$c`, whose medians are in `$m`; `$limit` brings its limit to r9d. Leaves
/// by `$out` with nothing of it used.
///
/// The bits decide everything but how many of them a step takes, so what counts is the way from
/// one sample's to the next one's. Medians and level have until the channel's next sample.
macro_rules! hybrid_word {
    ($kind:ident, $c:literal, $m:literal, $limit:literal, $out:literal) => {
        concat!(
            // The unary code, if there is one (r12 is 0 if not, else -1), and the class: edx.
            "tzcnt rax, r10\n and eax, r12d\n cmp eax, 15\n ja ", $out, "f\n",
            "mov ecx, eax\n sub ecx, r12d\n shrx r10, r10, rcx\n mov edx, eax\n shr edx, 1\n add edx, r13d\n",
            "and eax, 1\n mov r13d, eax\n not r12d\n sub r12d, eax\n",
            // Its lowest value and how many there are.
            "cmp edx, 3\n ja 3", $c, "f\n mov r8d, [rdi + {low} + 16*", $c, " + 4*rdx]\n 4", $c, ":\n",
            "mov ecx, [rdi + {width} + 16*", $c, " + 4*rdx]\n",
            // The medians move, and with them the classes for the next time.
            "shl edx, 5\n vpaddd xmm2, ", $m, ", [rdi + rdx + {moves}]\n vpsrlvd xmm2, xmm2, xmm14\n",
            "vpmulld xmm2, xmm2, [rdi + rdx + {moves} + 16]\n vpaddd ", $m, ", ", $m, ", xmm2\n",
            "vpsrld xmm2, ", $m, ", 4\n vpaddd xmm2, xmm2, xmm15\n vpslldq xmm3, xmm2, 4\n vpslldq xmm4, xmm2, 8\n",
            "vpslldq xmm5, xmm2, 12\n vpaddd xmm3, xmm3, xmm4\n vpaddd xmm3, xmm3, xmm5\n vpshufd xmm2, xmm2, 0xa4\n",
            "vmovdqa [rdi + {low} + 16*", $c, "], xmm3\n vmovdqa [rdi + {width} + 16*", $c, "], xmm2\n",
            // Halved until it is close enough. How often can mostly be guessed.
            $limit, "test r9d, r9d\n jz 5", $c, "f\n inc r9d\n cmp ecx, r9d\n jbe 8", $c, "f\n",
            halve!(), "jbe 8", $c, "f\n", halve!(), "jbe 8", $c, "f\n", halve!(), "jbe 8", $c, "f\n",
            halve!(), "jbe 8", $c, "f\n", halve!(), "jbe 8", $c, "f\n", halve!(), "ja 7", $c, "f\n",
            "8", $c, ":\n",
            // eax: the sample without its sign, from the middle of what is left.
            only!($kind, rest, refill!("r15", "rsi")),
            only!($kind, rest, coded_value!("r15", "r15d")),
            "shr ecx, 1\n lea eax, [r8 + rcx]\n",
            only!($kind, rest, "sub edx, ecx\n"),
            "6", $c, ":\n shr r10, 1\n sbb ecx, ecx\n not ecx\n",
            only!($kind, rest, concat!("xor edx, ecx\n sub edx, ecx\n mov r9, [rdi + {missing}]\n mov [r14 + r9 + 4*", $c, "], edx\n")),
            "mov edx, eax\n xor edx, ecx\n mov [r14 + 4*", $c, "], edx\n",
            // The level goes on by a 256th of the sample's logarithm.
            "mov ecx, eax\n shr ecx, 9\n add ecx, eax\n lzcnt r8d, ecx\n shlx ecx, ecx, r8d\n shr ecx, 23\n",
            "movzx ecx, byte ptr [rdi + {log} + rcx]\n shl r8d, 8\n sub ecx, r8d\n add ecx, [rdi + {slow} + 4*", $c, "]\n",
            "sub ecx, [rdi + {level} + 4*", $c, "]\n add ecx, 0x2000\n mov [rdi + {slow} + 4*", $c, "], ecx\n",
        )
    };
}
/// What is seldom needed for a sample, and goes back to it.
macro_rules! hybrid_seldom {
    ($kind:ident, $c:literal) => {
        concat!(
            // A class above 3.
            "3", $c, ":\n lea r8d, [rdx - 3]\n imul r8d, [rdi + {width} + 16*", $c, " + 8]\n mov edx, 3\n",
            "add r8d, [rdi + {low} + 16*", $c, " + 12]\n jmp 4", $c, "b\n",
            // Exactly as it was, and so with nothing missing.
            "5", $c, ":\n", refill!("r10", "r11"), coded_value!("r10", "r10d"), "add r8d, edx\n", refill!("r10", "r11", "not"),
            "mov eax, r8d\n xor edx, edx\n jmp 6", $c, "b\n",
            // Many more steps.
            "7", $c, ":\n", refill!("r10", "r11", "not"), "2:\n", halve!(), "ja 2b\n", refill!("r10", "r11", "not"), "jmp 8", $c, "b\n",
        )
    };
}
/// The limits of a frame of two channels, by how loud each is: the louder one gets more of the bits,
/// but not more than there are. The first one's to r9d.
macro_rules! hybrid_limits {
    (2, $after:literal) => {
        concat!(
            "mov eax, [rdi + {slow}]\n mov ecx, [rdi + {slow} + 4]\n sub eax, -128\n sub ecx, -128\n shr eax, 8\n shr ecx, 8\n",
            "mov [rdi + {level}], eax\n mov [rdi + {level} + 4], ecx\n",
            "mov edx, ecx\n sub edx, eax\n add edx, [rdi + {second}]\n sar edx, 1\n mov r8d, [rdi + {bitrate}]\n",
            "cmp edx, r8d\n cmovg edx, r8d\n neg r8d\n cmp edx, r8d\n cmovl edx, r8d\n",
            "add eax, edx\n sub ecx, edx\n add eax, [rdi + {add}]\n add ecx, [rdi + {add}]\n",
            limit!("ecx", "rcx", "cl", "r8"), "mov [rdi + {limit}", $after, "], r8d\n", limit!("eax", "rax", "al", "r9"),
        )
    };
    (1) => {
        concat!(
            "mov eax, [rdi + {slow}]\n sub eax, -128\n shr eax, 8\n mov [rdi + {level}], eax\n add eax, [rdi + {add}]\n",
            limit!("eax", "rax", "al", "r9"),
        )
    };
}

/// Reads whole frames of a usual hybrid block for as long as nothing unusual comes: silence, very
/// long codes and the last bytes are left to `Reader`. With `REST` also what is missing from them, from
/// the correction file. Returns how many frames it did, and how many samples of the next.
///
/// # Safety
/// Only with `avx2()`, and with `Rate::usual`. `missing` must be as long as `frames`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn hybrid_frames<const N: usize, const REST: bool>(r: &mut super::hybrid::Reader, frames: &mut [[i32; 2]], missing: &mut [[i32; 2]]) -> (usize, usize) {
    use super::words::{Words, MOVES};
    /// More than a frame's refills go on and read, in bytes.
    const FAR: usize = 48;
    if r.w.bytes.len() < r.w.at + FAR || REST && r.more.bytes.len() < r.more.at + FAR || frames.is_empty() {
        return (0, 0);
    }
    debug_assert_eq!(frames.len(), missing.len());
    let start = frames.as_mut_ptr();
    let ([second, most], slow) = r.rate.usual_parts();
    let bit = |w: &Words, byte: usize| (w.bytes.as_ptr() as u64 + byte as u64) * 8;
    let mut s = HybridState {
        moves: MOVES.map(|m| [[m[0].0, m[1].0, m[2].0, 0], [m[0].1, m[1].1, m[2].1, 0]]),
        low: [[0; 4]; 2],
        width: [[0; 4]; 2],
        shift: [7, 6, 5, 0],
        one: [1; 4],
        slow,
        level: [0; 2],
        limit: 0,
        second: second + 1,
        bitrate: most,
        add: 256 - most,
        end: [bit(&r.w, r.w.bytes.len() - FAR), bit(&r.more, r.more.bytes.len().saturating_sub(FAR))],
        frames_end: start.add(frames.len()),
        missing: missing.as_ptr() as isize - start as isize,
        exp: HYBRID_TABLES.0,
        log: HYBRID_TABLES.1,
    };
    for c in 0..2 {
        let [a, b, d] = r.w.medians[c].map(|m| (m >> 4) + 1);
        s.width[c] = [a, b, d, d];
        s.low[c] = [0, a, a.wrapping_add(b), a.wrapping_add(b).wrapping_add(d)];
    }
    let four = |m: [u32; 3]| _mm_setr_epi32(m[0] as i32, m[1] as i32, m[2] as i32, 0);
    let (mut left, mut right) = (four(r.w.medians[0]), four(r.w.medians[1]));
    let mut out = start;
    // Where the next bit is, and nothing loaded yet.
    const NONE: u64 = 1 << 63;
    let (mut bits, mut at) = (NONE, bit(&r.w, r.w.at) - r.w.left as u64);
    let (mut bits2, mut at2) = (NONE, bit(&r.more, r.more.at) - r.more.left as u64);
    let (mut read, mut up, mut samples) = (r.idle.wrapping_sub(1), r.up, 0u32);
    macro_rules! run {
        ($kind:ident, $n:tt $(, $after:literal)?, [$($silent:literal),*], [$($word:expr),*], [$($seldom:expr),*]) => {
            std::arch::asm!(
                // Only a comment, as not each kind uses all of these.
                "# {limit} {second} {bitrate} {missing}",
                "vmovdqa xmm14, [rdi + {shift}]", "vmovdqa xmm15, [rdi + {one}]",
                ".p2align 5",
                "2:",
                "cmp r11, [rdi + {end}]", "ja 3f",
                only!($kind, rest, "cmp rsi, [rdi + {end} + 8]\n ja 3f\n"),
                // Zeros may come in runs once all first medians are under 2, which one step can bring about.
                $($silent,)*
                "cmp eax, 4", "jb 3f",
                refill!("r10", "r11", "not"),
                hybrid_limits!($n $(, $after)?),
                $($word,)*
                "add r14, 8", "cmp r14, [rdi + {frames_end}]", "jb 2b",
                "3:", "xor eax, eax", "jmp 9f",
                "4:", "mov eax, 1", "jmp 9f",
                $($seldom,)*
                "9:",
                moves = const offset_of!(HybridState, moves), low = const offset_of!(HybridState, low), width = const offset_of!(HybridState, width),
                shift = const offset_of!(HybridState, shift), one = const offset_of!(HybridState, one), slow = const offset_of!(HybridState, slow),
                level = const offset_of!(HybridState, level), limit = const offset_of!(HybridState, limit), second = const offset_of!(HybridState, second),
                bitrate = const offset_of!(HybridState, bitrate), add = const offset_of!(HybridState, add), end = const offset_of!(HybridState, end),
                frames_end = const offset_of!(HybridState, frames_end), missing = const offset_of!(HybridState, missing),
                exp = const offset_of!(HybridState, exp), log = const offset_of!(HybridState, log),
                in("rdi") &mut s, inout("r14") out, inout("r10") bits, inout("r11") at, inout("r15") bits2, inout("rsi") at2,
                inout("r12d") read, inout("r13d") up, out("eax") samples,
                out("rcx") _, out("rdx") _, out("r8") _, out("r9") _,
                inout("xmm0") left, inout("xmm1") right,
                out("xmm2") _, out("xmm3") _, out("xmm4") _, out("xmm5") _, out("xmm14") _, out("xmm15") _,
                options(nostack),
            )
        };
    }
    // SAFETY: a frame is begun only where there is one, and where both files have FAR bytes more. Its
    // samples take at most 16 and 33 bits each, after which 8 bytes are read, and no index can be more
    // than its table has.
    match (N, REST) {
        (2, false) => run!(alone, 2, "", ["vmovd eax, xmm0\n vmovd ecx, xmm1\n or eax, ecx"],
            [hybrid_word!(alone, "0", "xmm0", "", "3"), hybrid_word!(alone, "1", "xmm1", "mov r9d, [rdi + {limit}]\n", "4")],
            [hybrid_seldom!(alone, "0"), hybrid_seldom!(alone, "1")]),
        (2, true) => run!(rest, 2, "", ["vmovd eax, xmm0\n vmovd ecx, xmm1\n or eax, ecx"],
            [hybrid_word!(rest, "0", "xmm0", "", "3"), hybrid_word!(rest, "1", "xmm1", "mov r9d, [rdi + {limit}]\n", "4")],
            [hybrid_seldom!(rest, "0"), hybrid_seldom!(rest, "1")]),
        (_, false) => run!(alone, 1, ["vmovd eax, xmm0"], [hybrid_word!(alone, "0", "xmm0", "", "3")], [hybrid_seldom!(alone, "0")]),
        (_, true) => run!(rest, 1, ["vmovd eax, xmm0"], [hybrid_word!(rest, "0", "xmm0", "", "3")], [hybrid_seldom!(rest, "0")]),
    }
    let back = |w: &mut Words, bits: u64, at: u64| {
        let at = at + bits.leading_zeros() as u64 - bit(w, 0);
        (w.at, w.cache, w.left) = (at as usize / 8, 0, 0);
        w.refill();
        w.consume(at as u32 % 8);
    };
    back(&mut r.w, bits, at);
    if REST {
        back(&mut r.more, bits2, at2);
    }
    let three = |v: __m128i| [_mm_extract_epi32::<0>(v) as u32, _mm_extract_epi32::<1>(v) as u32, _mm_extract_epi32::<2>(v) as u32];
    r.w.medians = [three(left), three(right)];
    (r.idle, r.up) = ((read == 0) as u32, up);
    r.rate.set_usual(s.slow, s.limit);
    (out.offset_from(start) as usize, samples as usize)
}

/// What the assembly in `frames_with` works from, and where the writing is.
#[repr(C, align(32))]
struct CodeState {
    /// `Bank`, in vectors of 32 bytes: see there. `least` is `most` below zero, `half` 1 or 0.
    delta: [__m256i; 4],
    most: [__m256i; 4],
    least: [__m256i; 4],
    near: [__m256i; 4],
    other: [__m256i; 4],
    slope: [__m256i; 4],
    half: [__m256i; 4],
    /// `Moving`, between calls.
    weights: [__m256i; 4],
    last: [__m256i; 4],
    /// What the predictors make of the frame at hand: `Expected`.
    seen: [__m256i; 4],
    taken: [__m256i; 4],
    sums: [__m256i; 4],
    delays: [Delay; 7],
    /// `MOVES`, for each class what to add and then what to multiply by.
    moves: [[[u32; 4]; 2]; 4],
    /// Both channels' medians, the lowest value of classes 0 to 3, how many values are in each, and the
    /// lowest value of the class after it.
    medians: [u32; 8],
    low: [u32; 8],
    width: [u32; 8],
    next: [u32; 8],
    shift: [u32; 8],
    one: [u32; 8],
    /// 1023 and 512 for the predictors' products, and 512 in 64 bits.
    part: [u32; 8],
    round: [u32; 8],
    round2: [u64; 2],
    /// The filter for the noise, each channel in the lower part of 64 bits.
    error: [i32; 4],
    at_weight: [i32; 4],
    step: [i32; 4],
    /// All the residuals' bits together.
    all: [u32; 4],
    slow: [u32; 2],
    level: [u32; 2],
    limit: [u32; 2],
    second: i32,
    bitrate: i32,
    add: i32,
    crc: u32,
    joint: u32,
    /// Both samples' words, while they are made.
    len: [u32; 2],
    body: [u64; 2],
    /// Whether these are for `Put` to write, as the codes in the table are not enough: 1 as a long one
    /// is held, 2 as one of the classes is above 3. Those are in `classes` then.
    long: u32,
    waiting: u32,
    classes: [u32; 2],
    /// `Put`: the held word, a state as in `words::CODES` times 16, fewer than eight bits, and where
    /// they go.
    held: u64,
    held_len: u64,
    state: u64,
    bits: u64,
    used: u64,
    at: *mut u8,
    /// The same for the correction file.
    bits2: u64,
    used2: u64,
    at2: *mut u8,
    /// The next frame, their end, where it goes among the rows, and its weight for the filter or null.
    data: *const [i32; 2],
    data_end: *const [i32; 2],
    row: *mut __m256i,
    curve: *const i16,
    count: u64,
    exp: [u16; 256],
    log: [u8; 512],
    codes: [[u8; 8]; 80],
}
/// Predictors that go back the same number of frames: which ones, and how many bytes that is among
/// the rows, below zero.
#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct Delay {
    which: [__m256i; 4],
    back: i64,
}

/// One sample of channel `$c`, of class `$class`, whose size and 1 is in `$v`: r8d becomes what a
/// decoder will have, rsi its code with the sign and edx the length of that.
///
/// The code is shifted in from the top of rsi, below which a single bit marks where it ends.
macro_rules! code_word {
    ($kind:ident, $c:literal, $class:literal, $v:literal) => {
        concat!(
            "mov r8d, [rdi + {low} + 16*", $c, " + 4*", $class, "]\n mov ecx, [rdi + {width} + 16*", $c, " + 4*", $class, "]\n",
            "mov r9d, [rdi + {limit} + 4*", $c, "]\n mov rsi, 0x4000000000000000\n",
            "test r9d, r9d\n jz 5", $c, "f\n inc r9d\n cmp ecx, r9d\n jbe 8", $c, "f\n",
            code_step!($v), "jbe 8", $c, "f\n", code_step!($v), "jbe 8", $c, "f\n", code_step!($v), "jbe 8", $c, "f\n",
            code_step!($v), "jbe 8", $c, "f\n 7", $c, ":\n", code_step!($v), "ja 7", $c, "b\n",
            "8", $c, ":\n",
            only!($kind, rest, concat!(
                // Which of the ecx values that are left it is, to the correction file.
                "lea eax, [rcx - 1]\n or eax, 1\n lzcnt eax, eax\n xor eax, 31\n mov r9d, 2\n shlx r9d, r9d, eax\n sub r9d, ecx\n",
                "lea edx, [", $v, " - 1]\n sub edx, r8d\n shr ecx, 1\n add r8d, ecx\n",
                // As `long_code`, but which it is can't be guessed.
                "lea r15d, [rdx + r9]\n mov ecx, r15d\n and ecx, 1\n shlx ecx, ecx, eax\n shr r15d, 1\n or r15d, ecx\n",
                "cmp edx, r9d\n cmovae edx, r15d\n sbb eax, -1\n",
                "mov r9, [rdi + {used2}]\n shlx rdx, rdx, r9\n or rdx, [rdi + {bits2}]\n add r9d, eax\n mov rax, [rdi + {at2}]\n mov [rax], rdx\n",
                "mov eax, r9d\n shr eax, 3\n add [rdi + {at2}], rax\n mov eax, r9d\n and eax, 56\n shrx rdx, rdx, rax\n and r9d, 7\n",
                "mov [rdi + {bits2}], rdx\n mov [rdi + {used2}], r9\n",
            )),
            only!($kind, alone, "shr ecx, 1\n add r8d, ecx\n"),
            "bt r14d, ", $c, "\n rcr rsi, 1\n tzcnt rax, rsi\n shrx rsi, rsi, rax\n shr rsi, 2\n mov edx, 62\n sub edx, eax\n",
            "6", $c, ":\n",
            // The level goes on by a 256th of the sample's logarithm.
            "mov eax, r8d\n shr eax, 9\n add eax, r8d\n lzcnt ecx, eax\n shlx eax, eax, ecx\n shr eax, 23\n",
            "movzx eax, byte ptr [rdi + {log} + rax]\n shl ecx, 8\n sub eax, ecx\n add eax, [rdi + {slow} + 4*", $c, "]\n",
            "sub eax, [rdi + {level} + 4*", $c, "]\n add eax, 0x2000\n mov [rdi + {slow} + 4*", $c, "], eax\n",
        )
    };
}
macro_rules! code_step {
    ($v:literal) => {
        concat!(
            "mov eax, ecx\n shr eax, 1\n lea edx, [r8 + rax]\n sub ecx, eax\n cmp edx, ", $v, "\n cmovb r8d, edx\n cmovae ecx, eax\n",
            "rcr rsi, 1\n cmp ecx, r9d\n",
        )
    };
}
/// `hybrid::value`: edx, with eax and r9d prepared, becomes its code and eax the length.
macro_rules! long_code {
    () => {
        "cmp edx, r9d\n jb 9f\n add edx, r9d\n mov r9d, edx\n and r9d, 1\n shr edx, 1\n shlx r9d, r9d, eax\n or edx, r9d\n inc eax\n 9:\n"
    };
}
/// A sample that has to be exact.
macro_rules! code_exactly {
    ($c:literal, $v:literal) => {
        concat!(
            "5", $c, ":\n lea eax, [rcx - 1]\n or eax, 1\n lzcnt eax, eax\n xor eax, 31\n mov r9d, 2\n shlx r9d, r9d, eax\n sub r9d, ecx\n",
            "lea edx, [", $v, " - 1]\n sub edx, r8d\n", long_code!(),
            "mov esi, r14d\n shr esi, ", $c, "\n and esi, 1\n shlx rsi, rsi, rax\n or rsi, rdx\n lea edx, [rax + 1]\n lea r8d, [", $v, " - 1]\n jmp 6", $c, "b\n",
        )
    };
}

/// `$code` for each of `$n` vectors: its place in the state's arrays and among the rows, the
/// register with its weights, that with its last samples, and one to work in.
macro_rules! each_vector {
    (1, $m:ident) => { $m!("0", "ymm8", "ymm12", "ymm0") };
    (2, $m:ident) => { concat!($m!("0", "ymm8", "ymm12", "ymm0"), $m!("32", "ymm9", "ymm13", "ymm1")) };
    (3, $m:ident) => { concat!($m!("0", "ymm8", "ymm12", "ymm0"), $m!("32", "ymm9", "ymm13", "ymm1"), $m!("64", "ymm10", "ymm14", "ymm2")) };
    (4, $m:ident) => { concat!($m!("0", "ymm8", "ymm12", "ymm0"), $m!("32", "ymm9", "ymm13", "ymm1"), $m!("64", "ymm10", "ymm14", "ymm2"), $m!("96", "ymm11", "ymm15", "ymm3")) };
}
macro_rules! vector_load {
    ($g:literal, $w:literal, $l:literal, $x:literal) => { concat!("vmovdqa ", $w, ", [rdi + {weights} + ", $g, "]\n vmovdqa ", $l, ", [rdi + {last} + ", $g, "]\n") };
}
macro_rules! vector_store {
    ($g:literal, $w:literal, $l:literal, $x:literal) => { concat!("vmovdqa [rdi + {weights} + ", $g, "], ", $w, "\n vmovdqa [rdi + {last} + ", $g, "], ", $l, "\n") };
}
macro_rules! vector_clear {
    ($g:literal, $w:literal, $l:literal, $x:literal) => { concat!("vpxor ", $x, ", ", $x, ", ", $x, "\n") };
}
macro_rules! vector_delay {
    ($g:literal, $w:literal, $l:literal, $x:literal) => {
        concat!("vmovdqa ymm4, [rsi + rax + ", $g, "]\n vpand ymm4, ymm4, [r8 + ", $g, "]\n vpor ", $x, ", ", $x, ", ymm4\n")
    };
}
/// What a vector's predictors look at, and what they take off for it.
macro_rules! vector_expect {
    ($g:literal, $w:literal, $l:literal, $x:literal) => {
        concat!(
            "vpsubd ymm4, ", $l, ", [rsi + {older} + ", $g, "]\n vpand ymm4, ymm4, [rdi + {slope} + ", $g, "]\n vpsravd ymm4, ymm4, [rdi + {half} + ", $g, "]\n",
            "vpshufb ymm5, ", $l, ", [rdi + {other} + ", $g, "]\n vpand ymm5, ymm5, [rdi + {near} + ", $g, "]\n vpaddd ymm4, ymm4, ymm5\n",
            "vpor ", $x, ", ", $x, ", ymm4\n vmovdqa [rdi + {seen} + ", $g, "], ", $x, "\n",
            "vpand ymm4, ", $x, ", [rdi + {part}]\n vpsrad ", $x, ", ", $x, ", 10\n vpmulld ymm4, ymm4, ", $w, "\n vpmulld ", $x, ", ", $x, ", ", $w, "\n",
            "vpaddd ymm4, ymm4, [rdi + {round}]\n vpsrad ymm4, ymm4, 10\n vpaddd ", $x, ", ", $x, ", ymm4\n vmovdqa [rdi + {taken} + ", $g, "], ", $x, "\n",
        )
    };
}
/// All that is taken off, to xmm5.
macro_rules! vectors_added {
    (1) => { "vmovdqa ymm5, ymm0\n" };
    (2) => { "vpaddd ymm5, ymm0, ymm1\n" };
    (3) => { "vpaddd ymm5, ymm0, ymm1\n vpaddd ymm5, ymm5, ymm2\n" };
    (4) => { "vpaddd ymm5, ymm0, ymm1\n vpaddd ymm4, ymm2, ymm3\n vpaddd ymm5, ymm5, ymm4\n" };
}
/// Each pair and all after it added up: `$next` has that for the vector after this one.
macro_rules! vector_sums {
    ($g:literal, $x:literal $(, $next:literal)?) => {
        concat!(
            "vpsrldq ymm4, ", $x, ", 8\n vpaddd ", $x, ", ", $x, ", ymm4\n vperm2i128 ymm4, ", $x, ", ", $x, ", 0x81\n vpunpcklqdq ymm4, ymm4, ymm4\n vpaddd ", $x, ", ", $x, ", ymm4\n",
            $("vpermq ymm4, ", $next, ", 0\n vpaddd ", $x, ", ", $x, ", ymm4\n",)?
            "vmovdqa [rdi + {sums} + ", $g, "], ", $x, "\n",
        )
    };
}
macro_rules! all_sums {
    (1) => { vector_sums!("0", "ymm0") };
    (2) => { concat!(vector_sums!("32", "ymm1"), vector_sums!("0", "ymm0", "ymm1")) };
    (3) => { concat!(vector_sums!("64", "ymm2"), vector_sums!("32", "ymm1", "ymm2"), vector_sums!("0", "ymm0", "ymm1")) };
    (4) => { concat!(vector_sums!("96", "ymm3"), vector_sums!("64", "ymm2", "ymm3"), vector_sums!("32", "ymm1", "ymm2"), vector_sums!("0", "ymm0", "ymm1")) };
}
/// Once ymm1 has what a decoder will have after all predictors, in every pair.
macro_rules! vector_learn {
    ($g:literal, $w:literal, $l:literal, $x:literal) => {
        concat!(
            "vpaddd ", $l, ", ymm1, [rdi + {sums} + ", $g, "]\n vmovdqa ymm3, [rdi + {delta} + ", $g, "]\n vpsubd ymm2, ", $l, ", [rdi + {taken} + ", $g, "]\n",
            "vmovdqa [rsi + ", $g, "], ", $l, "\n vpsignd ymm3, ymm3, [rdi + {seen} + ", $g, "]\n vpsignd ymm3, ymm3, ymm2\n vpaddd ", $w, ", ", $w, ", ymm3\n",
            "vpminsd ", $w, ", ", $w, ", [rdi + {most} + ", $g, "]\n vpmaxsd ", $w, ", ", $w, ", [rdi + {least} + ", $g, "]\n",
        )
    };
}

/// How many frames are done in one go: so many rows are kept, and eight before them.
const ROWS: usize = 64;

/// Encodes frames of two channels until `data_end`, up to one that is left to `encode_part`, as silence
/// is, or up to and with one whose words are `waiting`.
///
/// A frame can't begin before it is known what a decoder will have for the last one: from there to
/// the next residual there are two ways of about the same length, through the predictors and through
/// the filter for the noise. Everything on these stays in registers; the rest can wait.
///
/// # Safety
/// Only with `avx2()`. The state's pointers must be good for the frames there are, `row` with eight
/// rows before it, and `at` and `at2` for 16 bytes a frame.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
unsafe fn frames_with<const G: usize, const REST: bool>(s: &mut CodeState) {
    macro_rules! run {
        ($n:tt, $kind:ident) => {
            std::arch::asm!(
                "# {bits2} {used2} {at2}",
                "vmovdqa xmm6, [rdi + {error}]",
                each_vector!($n, vector_load),
                ".p2align 5",
                "20:",
                "mov rsi, [rdi + {row}]\n mov ecx, [rdi + {count}]\n lea r8, [rdi + {delays}]",
                each_vector!($n, vector_clear),
                "test ecx, ecx\n jz 22f\n 21:\n mov rax, [r8 + {back}]",
                each_vector!($n, vector_delay),
                "add r8, {delay}\n dec ecx\n jnz 21b\n 22:",
                each_vector!($n, vector_expect),
                vectors_added!($n),
                "vextracti128 xmm4, ymm5, 1\n vpaddd xmm5, xmm5, xmm4\n vpsrldq xmm4, xmm5, 8\n vpaddd xmm5, xmm5, xmm4",
                all_sums!($n),
                // What the filter for the noise adds, to xmm0: as `Shape::moved` has it.
                "mov rax, [rdi + {curve}]\n test rax, rax\n jz 23f\n vpbroadcastw xmm4, word ptr [rax]\n add rax, 2\n mov [rdi + {curve}], rax\n jmp 24f",
                "23:\n vmovdqa xmm4, [rdi + {at_weight}]\n vpaddd xmm4, xmm4, [rdi + {step}]\n vmovdqa [rdi + {at_weight}], xmm4\n 24:",
                "vpsrad xmm4, xmm4, 16\n vpxor xmm3, xmm3, xmm3\n vpmuldq xmm0, xmm4, xmm6\n vpaddq xmm0, xmm0, [rdi + {round2}]\n vpsrlq xmm0, xmm0, 10\n vpsubd xmm0, xmm3, xmm0",
                "vpsrad xmm1, xmm4, 31\n vpcmpeqd xmm2, xmm0, xmm6\n vmovdqa xmm4, [rdi + {one}]\n vpsignd xmm4, xmm4, xmm0\n vpand xmm2, xmm2, xmm1",
                "vpand xmm2, xmm2, xmm4\n vpsubd xmm0, xmm0, xmm2",
                // xmm7: what is to be taken off the outcome, for the next error.
                "mov rdx, [rdi + {data}]\n vpmovsxdq xmm2, qword ptr [rdx]\n vpandn xmm1, xmm1, xmm0\n vpaddd xmm7, xmm2, xmm1\n vpaddd xmm0, xmm0, xmm2\n vpshufd xmm0, xmm0, 8",
                "cmp dword ptr [rdi + {joint}], 0\n je 25f",
                "vpsrlq xmm1, xmm0, 32\n vpsubd xmm0, xmm0, xmm1\n vpsrad xmm1, xmm0, 1\n vpsllq xmm1, xmm1, 32\n vpaddd xmm0, xmm0, xmm1\n 25:",
                "vpsubd xmm0, xmm0, xmm5",
                // The residuals' sizes, and their classes from how many of the next ones' lowest values are
                // larger.
                "vpsrad xmm1, xmm0, 31\n vpxor xmm0, xmm0, xmm1\n vmovmskps r14d, xmm1\n vpshufd xmm2, xmm0, 0\n vpshufd xmm3, xmm0, 0x55",
                "vmovdqa xmm4, [rdi + {next}]\n vpcmpgtd xmm2, xmm4, xmm2\n vmovdqa xmm4, [rdi + {next} + 16]\n vpcmpgtd xmm3, xmm4, xmm3",
                "vmovmskps eax, xmm2\n vmovmskps ecx, xmm3\n vmovq r12, xmm0\n vpor xmm2, xmm0, [rdi + {all}]\n vmovdqa [rdi + {all}], xmm2",
                "mov edx, [rdi + {medians}]\n or edx, [rdi + {medians} + 16]\n cmp edx, 4\n jb 27f",
                "or eax, 16\n or ecx, 16\n tzcnt r10d, eax\n tzcnt r11d, ecx\n mov r13, r12\n shr r13, 32\n mov eax, r10d\n or eax, r11d\n cmp eax, 4\n jae 30f\n 31:",
                "inc r12d\n inc r13d",
                hybrid_limits!(2, " + 4"),
                "mov [rdi + {limit}], r9d",
                code_word!($kind, "0", "r10", "r12d"),
                "mov [rdi + {body}], rsi\n mov [rdi + {len}], edx\n mov r12d, r8d",
                code_word!($kind, "1", "r11", "r13d"),
                // Both with their signs again, and what all learn from it.
                "vmovd xmm0, r12d\n vmovd xmm2, r8d\n vpunpckldq xmm0, xmm0, xmm2\n vpxor xmm0, xmm0, xmm1\n vpbroadcastq ymm1, xmm0\n mov r9, [rdi + {row}]\n xchg r9, rsi",
                each_vector!($n, vector_learn),
                "mov rsi, r9",
                "vpaddd xmm0, xmm0, xmm5\n cmp dword ptr [rdi + {joint}], 0\n je 26f",
                "vpsrad xmm1, xmm0, 1\n vpsllq xmm1, xmm1, 32\n vpsubd xmm0, xmm0, xmm1\n vpsrlq xmm1, xmm0, 32\n vpaddd xmm0, xmm0, xmm1\n 26:",
                "vpmovsxdq xmm6, xmm0\n vpsubd xmm6, xmm6, xmm7",
                "vmovq rax, xmm0\n mov ecx, eax\n shr rax, 32\n lea ecx, [rcx + 2*rcx]\n add ecx, eax\n mov eax, [rdi + {crc}]\n lea eax, [rax + 8*rax]\n add eax, ecx\n mov [rdi + {crc}], eax",
                // The medians move, and with them the classes for the next frame.
                "mov eax, r10d\n shl eax, 5\n mov ecx, r11d\n shl ecx, 5\n vmovdqa ymm1, [rdi + {medians}]",
                "vmovdqa xmm2, [rdi + rax + {moves}]\n vinserti128 ymm2, ymm2, [rdi + rcx + {moves}], 1",
                "vmovdqa xmm3, [rdi + rax + {moves} + 16]\n vinserti128 ymm3, ymm3, [rdi + rcx + {moves} + 16], 1",
                "vpaddd ymm2, ymm2, ymm1\n vpsrlvd ymm2, ymm2, [rdi + {shift}]\n vpmulld ymm2, ymm2, ymm3\n vpaddd ymm1, ymm1, ymm2",
                "vmovdqa [rdi + {medians}], ymm1\n vpsrld ymm2, ymm1, 4\n vpaddd ymm2, ymm2, [rdi + {one}]",
                "vpslldq ymm3, ymm2, 4\n vpslldq ymm4, ymm2, 8\n vpaddd ymm3, ymm3, ymm4\n vpslldq ymm4, ymm2, 12\n vpaddd ymm3, ymm3, ymm4",
                "vpshufd ymm2, ymm2, 0xa4\n vmovdqa [rdi + {low}], ymm3\n vpaddd ymm3, ymm3, ymm2\n vmovdqa [rdi + {width}], ymm2\n vmovdqa [rdi + {next}], ymm3",
                // The held word and the first of these, each after its class's code; the second is held.
                "cmp dword ptr [rdi + {long}], 0\n jne 32f",
                "lea eax, [r11 + 4*r10]\n add rax, [rdi + {state}]\n lea r9, [rdi + 8*rax + {codes}]",
                "mov r8, [rdi + {held}]\n mov ecx, [rdi + {held_len}]\n mov [rdi + {held}], rsi\n mov [rdi + {held_len}], rdx",
                "mov rsi, [rdi + {body}]\n mov r13d, [rdi + {len}]",
                "movzx eax, byte ptr [r9 + 2]\n movzx edx, byte ptr [r9 + 3]\n shlx r8, r8, rax\n shlx rsi, rsi, rdx\n add ecx, eax\n add r13d, edx",
                "movzx eax, byte ptr [r9]\n movzx edx, byte ptr [r9 + 1]\n or r8, rax\n or rsi, rdx\n movzx eax, byte ptr [r9 + 4]\n mov [rdi + {state}], rax",
                "mov r9, [rdi + {used}]\n mov r10, [rdi + {bits}]\n mov r11, [rdi + {at}]",
                "lea edx, [rcx + r13]\n cmp edx, 56\n ja 4f",
                "shlx rsi, rsi, rcx\n or r8, rsi\n 3:",
                "shlx r8, r8, r9\n or r10, r8\n add r9d, edx\n mov [r11], r10\n mov eax, r9d\n shr eax, 3\n add r11, rax",
                "mov eax, r9d\n and eax, 56\n shrx r10, r10, rax\n and r9d, 7",
                "mov [rdi + {used}], r9\n mov [rdi + {bits}], r10\n mov [rdi + {at}], r11",
                "add qword ptr [rdi + {row}], {stride}\n mov rdx, [rdi + {data}]\n add rdx, 8\n mov [rdi + {data}], rdx\n cmp rdx, [rdi + {data_end}]\n jb 20b\n jmp 28f",
                // Too long for one go: the first by itself.
                "4:\n shlx r8, r8, r9\n or r10, r8\n add r9d, ecx\n mov [r11], r10\n mov eax, r9d\n shr eax, 3\n add r11, rax",
                "mov eax, r9d\n and eax, 56\n shrx r10, r10, rax\n and r9d, 7\n mov r8, rsi\n mov edx, r13d\n jmp 3b",
                code_exactly!("0", "r12d"), code_exactly!("1", "r13d"),
                // A class above 3 takes the place of 3: its lowest value is written there. The next frame's
                // are made anew anyway.
                "30:\n mov [rdi + {classes}], r10d\n mov [rdi + {classes} + 4], r11d\n mov dword ptr [rdi + {long}], 2",
                "cmp r10d, 4\n jne 33f",
                "mov eax, r12d\n sub eax, [rdi + {low} + 8]\n xor edx, edx\n div dword ptr [rdi + {width} + 8]\n add eax, 2\n mov [rdi + {classes}], eax",
                "sub eax, 3\n imul eax, [rdi + {width} + 8]\n add [rdi + {low} + 12], eax\n mov r10d, 3",
                "33:\n cmp r11d, 4\n jne 31b",
                "mov eax, r13d\n sub eax, [rdi + {low} + 24]\n xor edx, edx\n div dword ptr [rdi + {width} + 24]\n add eax, 2\n mov [rdi + {classes} + 4], eax",
                "sub eax, 3\n imul eax, [rdi + {width} + 24]\n add [rdi + {low} + 28], eax\n mov r11d, 3\n jmp 31b",
                // The words are left for `Put`, and with them this frame is done.
                "32:\n mov [rdi + {body} + 8], rsi\n mov [rdi + {len} + 4], edx\n mov dword ptr [rdi + {waiting}], 1",
                "cmp dword ptr [rdi + {long}], 2\n je 34f\n mov [rdi + {classes}], r10d\n mov [rdi + {classes} + 4], r11d",
                "34:\n add qword ptr [rdi + {row}], {stride}\n add qword ptr [rdi + {data}], 8\n jmp 28f",
                // Not this one: the filter's weight goes back to where it was.
                "27:\n mov rax, [rdi + {curve}]\n test rax, rax\n jz 29f\n sub rax, 2\n mov [rdi + {curve}], rax\n jmp 28f",
                "29:\n vmovdqa xmm4, [rdi + {at_weight}]\n vpsubd xmm4, xmm4, [rdi + {step}]\n vmovdqa [rdi + {at_weight}], xmm4",
                "28:\n vmovdqa [rdi + {error}], xmm6",
                each_vector!($n, vector_store),
                weights = const offset_of!(CodeState, weights), last = const offset_of!(CodeState, last), delta = const offset_of!(CodeState, delta),
                most = const offset_of!(CodeState, most), least = const offset_of!(CodeState, least), near = const offset_of!(CodeState, near),
                other = const offset_of!(CodeState, other), slope = const offset_of!(CodeState, slope), half = const offset_of!(CodeState, half),
                seen = const offset_of!(CodeState, seen), taken = const offset_of!(CodeState, taken), sums = const offset_of!(CodeState, sums),
                delays = const offset_of!(CodeState, delays), back = const offset_of!(Delay, back), delay = const size_of::<Delay>(),
                moves = const offset_of!(CodeState, moves), medians = const offset_of!(CodeState, medians), low = const offset_of!(CodeState, low),
                width = const offset_of!(CodeState, width), next = const offset_of!(CodeState, next), shift = const offset_of!(CodeState, shift),
                one = const offset_of!(CodeState, one), part = const offset_of!(CodeState, part), round = const offset_of!(CodeState, round),
                round2 = const offset_of!(CodeState, round2), error = const offset_of!(CodeState, error), at_weight = const offset_of!(CodeState, at_weight),
                step = const offset_of!(CodeState, step), all = const offset_of!(CodeState, all),
                slow = const offset_of!(CodeState, slow), level = const offset_of!(CodeState, level), limit = const offset_of!(CodeState, limit),
                second = const offset_of!(CodeState, second), bitrate = const offset_of!(CodeState, bitrate), add = const offset_of!(CodeState, add),
                crc = const offset_of!(CodeState, crc), len = const offset_of!(CodeState, len), long = const offset_of!(CodeState, long), waiting = const offset_of!(CodeState, waiting),
                classes = const offset_of!(CodeState, classes), joint = const offset_of!(CodeState, joint),
                body = const offset_of!(CodeState, body), held = const offset_of!(CodeState, held), held_len = const offset_of!(CodeState, held_len),
                state = const offset_of!(CodeState, state), bits = const offset_of!(CodeState, bits), used = const offset_of!(CodeState, used),
                at = const offset_of!(CodeState, at), bits2 = const offset_of!(CodeState, bits2), used2 = const offset_of!(CodeState, used2),
                at2 = const offset_of!(CodeState, at2), data = const offset_of!(CodeState, data), data_end = const offset_of!(CodeState, data_end),
                row = const offset_of!(CodeState, row), curve = const offset_of!(CodeState, curve), count = const offset_of!(CodeState, count),
                exp = const offset_of!(CodeState, exp), log = const offset_of!(CodeState, log), codes = const offset_of!(CodeState, codes),
                stride = const 32 * $n, older = const -64 * $n,
                in("rdi") s,
                out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("r8") _, out("r9") _, out("r10") _, out("r11") _, out("r12") _, out("r13") _, out("r14") _, out("r15") _,
                out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _, out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
                out("xmm8") _, out("xmm9") _, out("xmm10") _, out("xmm11") _, out("xmm12") _, out("xmm13") _, out("xmm14") _, out("xmm15") _,
                options(nostack),
            )
        };
    }
    // SAFETY: the tables are read within their bounds: classes are up to 3, and there are 80 codes for
    // states up to 4. A word is at most 7 and 32 bits, so two of them and what waits move `at` on by 10
    // bytes, and 8 are stored. Delays go back eight rows at most.
    match (G, REST) {
        (1, false) => run!(1, alone),
        (2, false) => run!(2, alone),
        (3, false) => run!(3, alone),
        (_, false) => run!(4, alone),
        (1, true) => run!(1, rest),
        (2, true) => run!(2, rest),
        (3, true) => run!(3, rest),
        (_, true) => run!(4, rest),
    }
}

/// `encode_any` for two channels, with `frames_with` where it can be.
///
/// # Safety
/// Only with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn encode_two<const G: usize, const REST: bool>(task: super::hybrid::Task) -> super::hybrid::Encoded {
    use super::hybrid::{encode_part, Bank, Done, Encoded, Sender, Task};
    /// How many frames `encode_part` does when it has to: more while that goes on.
    const SLOW: [usize; 2] = [32, 1024];
    let Task { passes, coder, shape, weights, data, joint, exact } = task;
    let mut sender = Sender::new(coder.clone(), exact);
    let mut done = Done::default();
    let mut code = CodeState::new(&sender, joint);
    let mut rows = [_mm256_setzero_si256(); 4 * (ROWS + 8)];
    let (mut at, mut slow) = (0, SLOW[0]);
    while at < data.len() {
        if !code.take(&mut sender) {
            let end = data.len().min(at + slow);
            slow = SLOW[1].min(2 * slow);
            encode_part::<Avx2, 2, G>(passes, &mut sender, shape, weights.map(|w| &w[at..end]), &data[at..end], joint, &mut done);
            at = end;
            continue;
        }
        // As far as it goes in one stretch.
        let start = at;
        let (mut bank, mut moving) = Bank::<Avx2, G>::new(passes, 2);
        code.bank(&bank, &moving);
        code.filter(shape);
        for (row, from) in rows.chunks_exact_mut(G).zip(&bank.rows) {
            row.iter_mut().zip(from).for_each(|(to, from)| *to = from.0);
        }
        (code.crc, code.all) = (done.crc, [done.most, 0, 0, 0]);
        loop {
            let end = data.len().min(at + ROWS);
            code.data = data.as_ptr().add(at);
            code.data_end = data.as_ptr().add(end);
            code.curve = weights.map_or(std::ptr::null(), |w| w[at..end].as_ptr());
            code.row = rows.as_mut_ptr().add(8 * G);
            loop {
                frames_with::<G, REST>(&mut code);
                if std::mem::take(&mut code.waiting) == 0 {
                    break;
                }
                code.write(&mut sender);
                if code.data == code.data_end {
                    break;
                }
            }
            let went = code.data.offset_from(data.as_ptr()) as usize - at;
            at += went;
            // The last eight rows to the front.
            rows.copy_within(went * G..(went + 8) * G, 0);
            code.save(&mut sender);
            if at < end || at == data.len() {
                break;
            }
        }
        for g in 0..G {
            (moving.weights[g], moving.last[g]) = (Avx2(code.weights[g]), Avx2(code.last[g]));
            for back in 1..=8 {
                bank.rows[(at - start + 8 - back) & 7][g] = Avx2(rows[(8 - back) * G + g]);
            }
        }
        bank.store(&moving, passes, 2, at - start);
        passes.iter_mut().for_each(|p| p.rotate(at - start));
        code.give(&mut sender, shape, &mut done);
        slow = SLOW[0];
    }
    sender.end();
    *coder = sender.coder;
    Encoded { words: sender.out.finish(), crc: done.crc, most: done.most }
}
impl CodeState {
    fn new(sender: &super::hybrid::Sender, joint: bool) -> Self {
        use super::words::MOVES;
        let ([second, most], _) = sender.coder.rate.usual_parts();
        // SAFETY: only used where there is AVX2.
        let none = [unsafe { _mm256_setzero_si256() }; 4];
        Self {
            delta: none, most: none, least: none, near: none, other: none, slope: none, half: none, weights: none, last: none, seen: none, taken: none, sums: none,
            delays: [Delay { which: none, back: 0 }; 7],
            moves: MOVES.map(|m| [[m[0].0, m[1].0, m[2].0, 0], [m[0].1, m[1].1, m[2].1, 0]]),
            medians: [0; 8],
            low: [0; 8],
            width: [0; 8],
            next: [0; 8],
            shift: [7, 6, 5, 0, 7, 6, 5, 0],
            one: [1; 8],
            part: [1023; 8],
            round: [512; 8],
            round2: [512; 2],
            error: [0; 4],
            at_weight: [0; 4],
            step: [0; 4],
            all: [0; 4],
            slow: [0; 2],
            level: [0; 2],
            limit: [0; 2],
            second: second + 1,
            bitrate: most,
            add: 256 - most,
            crc: 0,
            joint: joint as u32,
            len: [0; 2],
            body: [0; 2],
            long: 0,
            waiting: 0,
            classes: [0; 2],
            held: 0,
            held_len: 0,
            state: 0,
            bits: 0,
            used: 0,
            at: std::ptr::null_mut(),
            bits2: 0,
            used2: 0,
            at2: std::ptr::null_mut(),
            data: std::ptr::null(),
            data_end: std::ptr::null(),
            row: std::ptr::null_mut(),
            curve: std::ptr::null(),
            count: 0,
            exp: HYBRID_TABLES.0,
            log: HYBRID_TABLES.1,
            codes: super::words::CODES,
        }
    }
    #[target_feature(enable = "avx2")]
    unsafe fn bank<const G: usize>(&mut self, b: &super::hybrid::Bank<Avx2, G>, m: &super::hybrid::Moving<Avx2, G>) {
        for g in 0..G {
            (self.delta[g], self.most[g]) = (b.delta[g].0, b.most[g].0);
            self.least[g] = _mm256_sub_epi32(_mm256_setzero_si256(), b.most[g].0);
            (self.near[g], self.other[g], self.slope[g]) = (b.near[g].0, b.other[g].0, b.slope[g].0);
            self.half[g] = _mm256_srli_epi32::<31>(b.half[g].0);
            (self.weights[g], self.last[g]) = (m.weights[g].0, m.last[g].0);
            for (to, from) in self.delays.iter_mut().zip(&b.delays[..b.count]) {
                to.which[g] = from.0[g].0;
                to.back = -((from.1 * G * size_of::<__m256i>()) as i64);
            }
        }
        self.count = b.count as u64;
    }
    fn filter(&mut self, s: &super::hybrid::Shape) {
        let two = |x: [i32; 2]| [x[0], 0, x[1], 0];
        (self.error, self.at_weight, self.step) = (two(s.error), two(s.at), two(s.delta));
    }
    /// Goes on with the coding from where `s` is. False where that is nothing for here.
    fn take(&mut self, s: &mut super::hybrid::Sender) -> bool {
        if s.zeros != 0 || s.coder.medians[0][0] | s.coder.medians[1][0] < 4 {
            return false;
        }
        for (c, m) in s.coder.medians.iter().enumerate() {
            let [a, b, d] = m.map(|m| (m >> 4) + 1);
            self.medians[4 * c..][..3].copy_from_slice(m);
            self.width[4 * c..][..4].copy_from_slice(&[a, b, d, d]);
            self.low[4 * c..][..4].copy_from_slice(&[0, a, a.wrapping_add(b), a.wrapping_add(b).wrapping_add(d)]);
        }
        self.next = std::array::from_fn(|i| self.low[i].wrapping_add(self.width[i]));
        self.slow = s.coder.rate.usual_parts().1;
        self.take_put(s);
        (self.bits2, self.used2, self.at2) = (s.rest.bits, s.rest.used as u64, s.rest.bytes[s.rest.at..].as_mut_ptr());
        true
    }
    fn take_put(&mut self, s: &mut super::hybrid::Sender) {
        (self.held, self.held_len) = (s.put.body as u64, s.put.len as u64);
        self.state = if s.put.unary == 0 { 0 } else { 16 + 8 * s.put.ones as u64 };
        self.long = (s.put.ones > 6) as u32;
        (self.bits, self.used, self.at) = (s.put.bits, s.put.used as u64, s.bytes[s.put.at..].as_mut_ptr());
    }
    fn give_put(&self, s: &mut super::hybrid::Sender) {
        (s.put.body, s.put.len) = (self.held as u32, self.held_len as u32);
        s.put.unary = (self.state != 0) as u32;
        s.put.ones = (self.state as u32 / 8).saturating_sub(2);
        (s.put.bits, s.put.used, s.put.at) = (self.bits, self.used as u32, self.at as usize - s.bytes.as_ptr() as usize);
    }
    /// The words of the last frame.
    #[inline(never)]
    fn write(&mut self, s: &mut super::hybrid::Sender) {
        self.give_put(s);
        for c in 0..2 {
            s.put.push(self.classes[c], self.body[c] as u32, self.len[c], &mut s.out, &mut s.bytes);
        }
        self.take_put(s);
    }
    /// The bytes so far to `s`, which has its memory for them again.
    fn save(&mut self, s: &mut super::hybrid::Sender) {
        s.put.at = self.at as usize - s.bytes.as_ptr() as usize;
        s.rest.at = self.at2 as usize - s.rest.bytes.as_ptr() as usize;
        s.save();
        (self.at, self.at2) = (s.bytes.as_mut_ptr(), s.rest.bytes.as_mut_ptr());
    }
    /// Where the coding and the filter are, after `save`.
    fn give(&self, s: &mut super::hybrid::Sender, shape: &mut super::hybrid::Shape, done: &mut super::hybrid::Done) {
        let m = &self.medians;
        s.coder.medians = [[m[0], m[1], m[2]], [m[4], m[5], m[6]]];
        s.coder.rate.set_usual(self.slow, self.limit[1]);
        self.give_put(s);
        (s.rest.bits, s.rest.used) = (self.bits2, self.used2 as u32);
        shape.error = [self.error[0], self.error[2]];
        shape.at = [self.at_weight[0], self.at_weight[2]];
        (done.crc, done.most) = (self.crc, self.all[0] | self.all[1]);
    }
}

/// `Shape::undo` for two channels, of the usual kind.
///
/// # Safety
/// Only with `avx2()`.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn unshape(s: &mut super::hybrid::Shape, frames: &[[i32; 2]], exact: &mut [[i32; 2]]) {
    // A channel in the lower part of each half.
    let two = |x: [i32; 2]| _mm_setr_epi32(x[0], 0, x[1], 0);
    let load = |p: &[i32; 2]| _mm_cvtepi32_epi64(_mm_loadl_epi64(p.as_ptr().cast()));
    let (mut error, mut at, delta) = (two(s.error), two(s.at), two(s.delta));
    let (round, one, none) = (_mm_set1_epi64x(512), _mm_set1_epi32(1), _mm_setzero_si128());
    for (v, x) in frames.iter().zip(exact) {
        at = _mm_add_epi32(at, delta);
        let weight = _mm_srai_epi32::<16>(at);
        let moved = _mm_sub_epi32(none, _mm_srli_epi64::<10>(_mm_add_epi64(_mm_mul_epi32(weight, error), round)));
        // As `Shape::moved` has it.
        let whole = _mm_srai_epi32::<31>(weight);
        let same = _mm_and_si128(_mm_cmpeq_epi32(moved, error), whole);
        let moved = _mm_sub_epi32(moved, _mm_and_si128(_mm_sign_epi32(one, moved), same));
        let (v, given) = (load(v), load(x));
        error = _mm_sub_epi32(_mm_and_si128(moved, whole), _mm_sub_epi32(given, v));
        _mm_storel_epi64(x.as_mut_ptr().cast(), _mm_shuffle_epi32::<0b1000>(_mm_sub_epi32(given, moved)));
    }
    let two = |x: __m128i| [_mm_extract_epi32::<0>(x), _mm_extract_epi32::<2>(x)];
    (s.error, s.at) = (two(error), two(at));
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
