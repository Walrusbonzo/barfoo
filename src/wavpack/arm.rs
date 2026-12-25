//! `wave`'s vectors for ARM's 64-bit processors with the rounding multiply-add of ARMv8.1, which
//! does in one instruction what a prediction's weighting is. Those without take the loops of
//! `predict`: the longer way round, with vectors, is slower than those (Cortex-A76).
//!
//! It holds for predictions of up to 26 bits and weights of up to 15. An instruction whose result
//! doesn't fit sets the processor's saturation flag; then the work is done again by the loops.
mod small;
pub(super) use small::undo;

use super::{
    predict::Pass,
    words::{Entropy, Medians, Put, Words, MOST, MOVES},
    wave::{self, Vector},
};
use crate::flac::{straight, woven_two};
use std::arch::{aarch64::*, asm};

#[derive(Clone, Copy)]
pub(super) struct Neon(int32x4_t);
impl super::hybrid::Lanes for Neon {
    const PAIRS: usize = 2;
    #[inline(always)]
    unsafe fn load(p: *const i32) -> Self {
        Self(vld1q_s32(p))
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut i32) {
        vst1q_s32(p, self.0)
    }
    #[inline(always)]
    unsafe fn pairs(a: i32, b: i32) -> Self {
        Self(vreinterpretq_s32_u64(vdupq_n_u64(a as u32 as u64 | (b as u32 as u64) << 32)))
    }
    #[inline(always)]
    unsafe fn first(self) -> (i32, i32) {
        let x = vgetq_lane_s64::<0>(vreinterpretq_s64_s32(self.0));
        (x as i32, (x >> 32) as i32)
    }
    #[inline(always)]
    unsafe fn add(self, o: Self) -> Self {
        Self(vaddq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn sub(self, o: Self) -> Self {
        Self(vsubq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn and(self, o: Self) -> Self {
        Self(vandq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn or(self, o: Self) -> Self {
        Self(vorrq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn halve(self, mask: Self) -> Self {
        // A shift by the mask: -1 is one to the right.
        Self(vshlq_s32(self.0, mask.0))
    }
    #[inline(always)]
    unsafe fn swap(self, mask: Self) -> Self {
        Self(vbslq_s32(vreinterpretq_u32_s32(mask.0), vrev64q_s32(self.0), self.0))
    }
    #[inline(always)]
    unsafe fn apply(self, weight: Self) -> Self {
        let low = vmulq_s32(vandq_s32(self.0, vdupq_n_s32(1023)), weight.0);
        Self(vmlaq_s32(vrshrq_n_s32::<10>(low), vshrq_n_s32::<10>(self.0), weight.0))
    }
    #[inline(always)]
    unsafe fn signed(self, a: Self, b: Self) -> Self {
        let sign = vshrq_n_s32::<31>(veorq_s32(a.0, b.0));
        let some = vandq_u32(vtstq_s32(a.0, a.0), vtstq_s32(b.0, b.0));
        Self(vandq_s32(vsubq_s32(veorq_s32(self.0, sign), sign), vreinterpretq_s32_u32(some)))
    }
    #[inline(always)]
    unsafe fn clamp(self, most: Self) -> Self {
        Self(vmaxq_s32(vminq_s32(self.0, most.0), vnegq_s32(most.0)))
    }
    #[inline(always)]
    unsafe fn sums(self, after: Self) -> Self {
        let x = vaddq_s32(self.0, vextq_s32::<2>(self.0, vdupq_n_s32(0)));
        Self(vaddq_s32(x, vreinterpretq_s32_s64(vdupq_laneq_s64::<0>(vreinterpretq_s64_s32(after.0)))))
    }
    #[inline(always)]
    unsafe fn total(self) -> Self {
        Self(vaddq_s32(self.0, vextq_s32::<2>(self.0, self.0)))
    }
}
impl Vector for Neon {
    const PAIRS: usize = 2;
    #[inline(always)]
    unsafe fn load(p: *const i32) -> Self {
        Self(vld1q_s32(p))
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut i32) {
        vst1q_s32(p, self.0)
    }
    #[inline(always)]
    unsafe fn add(self, o: Self) -> Self {
        Self(vaddq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn sub(self, o: Self) -> Self {
        Self(vsubq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn and(self, o: Self) -> Self {
        Self(vandq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn or(self, o: Self) -> Self {
        Self(vorrq_s32(self.0, o.0))
    }
    const SCALE: u32 = 21 - ROOM as u32;
    unsafe fn apply(self, _: Self) -> Self {
        unreachable!("see plus and minus")
    }
    #[inline(always)]
    unsafe fn plus(self, pred: Self, w: Self) -> Self {
        Self(vqrdmlahq_s32(self.0, vqshlq_n_s32::<ROOM>(pred.0), w.0))
    }
    #[inline(always)]
    unsafe fn minus(self, pred: Self, w: Self) -> Self {
        // Not the multiply-subtract, which rounds halves the other way.
        self.sub(Self(vqrdmulhq_s32(vqshlq_n_s32::<ROOM>(pred.0), w.0)))
    }
    #[inline(always)]
    unsafe fn moved(self, delta: Self, a: Self, b: Self) -> Self {
        Self(vqaddq_s32(self.0, delta.signed(a, b).0))
    }
    #[inline(always)]
    unsafe fn unscaled(self) -> Self {
        Self(vshrq_n_s32::<{ Self::SCALE as i32 }>(self.0))
    }
    /// Shorter than the usual way, and the same but for samples of 30 bits.
    #[inline(always)]
    unsafe fn near(self, rise: Self, near: Self, slope: Self, half: Self) -> Self {
        self.and(near).add(rise.and(slope).halve(half))
    }
    #[inline(always)]
    unsafe fn double(self, n: Self) -> Self {
        Self(vshlq_s32(self.0, n.0))
    }
    #[inline(always)]
    unsafe fn halve(self, n: Self) -> Self {
        Self(vshlq_s32(self.0, vnegq_s32(n.0)))
    }
    #[inline(always)]
    unsafe fn signed(self, a: Self, b: Self) -> Self {
        let sign = vshrq_n_s32::<31>(veorq_s32(a.0, b.0));
        let some = vandq_u32(vtstq_s32(a.0, a.0), vtstq_s32(b.0, b.0));
        Self(vandq_s32(vsubq_s32(veorq_s32(self.0, sign), sign), vreinterpretq_s32_u32(some)))
    }
    #[inline(always)]
    unsafe fn clamp(self, low: Self, high: Self) -> Self {
        Self(vmaxq_s32(vminq_s32(self.0, high.0), low.0))
    }
    #[inline(always)]
    unsafe fn swap(self) -> Self {
        Self(vrev64q_s32(self.0))
    }
    #[inline(always)]
    unsafe fn blend(self, o: Self, mask: Self) -> Self {
        Self(vbslq_s32(vreinterpretq_u32_s32(mask.0), o.0, self.0))
    }
    #[inline(always)]
    unsafe fn slide(self, below: Self) -> Self {
        Self(vextq_s32::<2>(below.0, self.0))
    }
    #[inline(always)]
    unsafe fn enter(frame: *const [i32; 2]) -> Self {
        Self::all(frame)
    }
    #[inline(always)]
    unsafe fn leave(self, frame: *mut [i32; 2]) {
        vst1_s32(frame.cast(), vget_high_s32(self.0))
    }
    #[inline(always)]
    unsafe fn gather(p: *const [i32; 2], at: &[isize]) -> Self {
        let pair = |i: usize| vld1_s32(p.offset(*at.get_unchecked(i)).cast());
        Self(vcombine_s32(pair(0), pair(1)))
    }
    #[inline(always)]
    unsafe fn all(frame: *const [i32; 2]) -> Self {
        let pair = vld1_s32(frame.cast());
        Self(vcombine_s32(pair, pair))
    }
    #[inline(always)]
    unsafe fn max(self, o: Self) -> Self {
        Self(vmaxq_s32(self.0, o.0))
    }
    #[inline(always)]
    unsafe fn size(self) -> Self {
        let table = |of: &'static [u8; 16], at| vreinterpretq_u32_u8(vqtbl1q_u8(vld1q_u8(of.as_ptr()), at));
        let x = vreinterpretq_u32_s32(vabsq_s32(self.0));
        let x = vsraq_n_u32::<9>(x, x);
        // Without the bits that could make the conversion round up.
        let x = vbicq_u32(x, vshrq_n_u32::<24>(x));
        let x = vshrq_n_u32::<15>(vreinterpretq_u32_f32(vcvtq_f32_u32(x)));
        // Bytes past the table's end give 0.
        let part = vandq_u32(vshrq_n_u32::<4>(x), vdupq_n_u32(15));
        let part = vreinterpretq_u8_u32(vorrq_u32(part, vdupq_n_u32(0xffffff00)));
        let a = vreinterpretq_s32_u32(table(&wave::CURVE_A, part));
        let b = vshrq_n_s32::<24>(vreinterpretq_s32_u32(vshlq_n_u32::<24>(table(&wave::CURVE_B, part))));
        let f = vreinterpretq_s32_u32(vandq_u32(x, vdupq_n_u32(15)));
        let more = vshrq_n_s32::<8>(vmlaq_s32(vmulq_n_s32(a, 25), b, f));
        let x = vaddq_s32(vsubq_s32(vreinterpretq_s32_u32(x), vdupq_n_s32(126 << 8)), more);
        Self(vmaxq_s32(x, vdupq_n_s32(0)))
    }
}

/// How far up predictions go, so that the high half of twice the product is what is wanted.
const ROOM: i32 = 5;

/// Not on the small cores: the vectors keep more in memory than the loops of `predict`, and those
/// cores wait for it. Asked for every block, as threads move between cores.
pub(super) fn available() -> bool {
    std::arch::is_aarch64_feature_detected!("rdm") && neon() && !crate::flac::in_order()
}
/// Whether a result didn't fit since the flag was last cleared, which this does.
#[inline(always)]
fn overflowed() -> bool {
    let flags: u64;
    // SAFETY: reads the flag and clears it. Being taken to touch memory, it stays after what
    // was stored and before what is loaded.
    unsafe { asm!("mrs {f}, fpsr", "msr fpsr, xzr", f = out(reg) flags) };
    flags & 1 << 27 != 0
}
fn light(passes: &[Pass]) -> bool {
    passes.iter().flat_map(|p| p.weights()).all(|w| w.unsigned_abs() < 1 << (31 - Neon::SCALE))
}

/// Runs all the predictors.
///
/// # Safety
/// As for `wave::run`, with `available()`.
pub(super) unsafe fn passes<const ENCODE: bool>(passes: &mut [Pass], frames: &mut [[i32; 2]], n: usize) {
    /// Frames done at once: a multiple of 8, for the predictors' history.
    const PART: usize = 4096;
    let mut before = Vec::with_capacity(PART.min(frames.len()));
    for part in frames.chunks_mut(PART) {
        part.clone_into(&mut before);
        let start = passes.to_vec();
        if part.len() >= 64 && light(passes) && vectors::<ENCODE>(passes, part, n) {
            continue;
        }
        part.copy_from_slice(&before);
        passes.clone_from_slice(&start);
        for p in passes.iter_mut() {
            p.process::<ENCODE>(part, n, 0);
        }
    }
}
#[target_feature(enable = "rdm")]
#[inline(never)]
unsafe fn vectors<const ENCODE: bool>(passes: &mut [Pass], frames: &mut [[i32; 2]], n: usize) -> bool {
    overflowed();
    wave::all::<Neon, ENCODE>(passes, frames, n, std::ptr::null_mut());
    !overflowed()
}

/// `wave::fan`, or none if it can't be done with vectors.
///
/// # Safety
/// As for `wave::fan`, with `available()`.
pub(super) unsafe fn fan<const COST: bool, const SUM: bool>(passes: &mut [Pass], frames: &[[i32; 2]], n: usize, limit: u32) -> Option<wave::Fan> {
    let start = passes.to_vec();
    if light(passes) {
        let fan = fan_vectors::<COST, SUM>(passes, frames, n, limit);
        if fan.is_some() {
            return fan;
        }
        passes.clone_from_slice(&start);
    }
    None
}
#[target_feature(enable = "rdm")]
#[inline(never)]
unsafe fn fan_vectors<const COST: bool, const SUM: bool>(passes: &mut [Pass], frames: &[[i32; 2]], n: usize, limit: u32) -> Option<wave::Fan> {
    overflowed();
    let fan = wave::fans::<Neon, COST, SUM>(passes, frames, n, limit);
    (!overflowed()).then_some(fan)
}

/// `wave::train`: false if it can't be done with vectors.
///
/// # Safety
/// As for `wave::train`, with `available()`.
#[target_feature(enable = "rdm")]
pub(super) unsafe fn train<const BACK: bool>(passes: &mut [Pass], rows: &mut [wave::Abreast], first: usize, count: usize, n: usize) -> bool {
    if !light(passes) {
        return false;
    }
    overflowed();
    wave::trains::<Neon, BACK>(passes, rows, first, count, n);
    !overflowed()
}

/// Whether to use what is below, which every 64-bit ARM processor can run.
/// `BARFOO_WAVPACK=plain` forces the portable code for PCM, for testing.
pub(super) fn neon() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| std::env::var_os("BARFOO_WAVPACK").is_none_or(|v| v != "plain"))
}

/// What the assembly in `words` works from.
#[repr(C, align(32))]
struct WordState {
    /// `MOVES` again, for each class what to add and then what to multiply by.
    moves: [[[u32; 4]; 2]; 4],
    channels: [WordChannel; 2],
}
#[repr(C, align(32))]
#[derive(Default)]
struct WordChannel {
    /// For classes 0, 1 and 2 up: the value's bits less one, and the class's width less the
    /// next power of two but one.
    class: [[u32; 2]; 4],
    /// The lowest value of classes 0 to 3.
    low: [u32; 4],
    /// The classes' widths.
    width: [u32; 4],
}

/// One sample of channel `$c`, its medians in `$m` and its first class's width in `$first`.
/// Leaves by `$out` with nothing of it used.
///
/// What it does, one after the other:
///   - refill: x12 the bits, w13 how many count, x14 the next byte;
///   - the unary code, unless the last sample said this one has none (w15 is 0, else -1). Not here if it is long, or
///     if both first medians are near the bottom: then zeros may come as runs;
///   - the class, its shape and lowest value;
///   - the value: some bits, and one more when that isn't enough; then the sign;
///   - the medians are moved, and the classes worked out for the next time.
///
/// A sample can't start before the last one's length is known, so what counts is how long that takes. The medians and
/// what is worked out from them have until the channel's next sample. The order of the instructions is the best of
/// thousands that a program had run on a Cortex-A55. The large cores don't mind it.
macro_rules! word {
    ($c:literal, $m:literal, $first:literal, $out:literal) => {
        concat!(
            "ldr x6, [x14]\n add w7, w20, w21\n cmp w7, #2\n eor w8, w13, #63\n",
            "ldr x9, [x0, #{chan} + ", $c, "*{size} + 16]\n",
            "ldr x17, [x0, #{chan} + ", $c, "*{size}]\n",
            "lsl x10, x6, x13\n orr w13, w13, #56\n orr x12, x12, x10\n",
            "ldr x6, [x0, #{chan} + ", $c, "*{size} + 8]\n",
            "mvn x16, x12\n rbit x7, x16\n add x14, x14, x8, lsr #3\n clz x10, x7\n and w8, w10, w15\n",
            "ccmp w8, #15, #2, ne\n",
            "b.hi ", $out, "f\n",
            "sub w10, w8, w15\n lsr w16, w8, #1\n lsr x12, x12, x10\n add w7, w16, w11\n and w11, w8, #1\n",
            "cmp w7, #1\n csel x16, x6, x17, hs\n csel x8, x9, x16, hi\n cmp w7, #3\n",
            "add x6, x0, #{chan} + ", $c, "*{size} + {low}\n",
            "csel w17, w7, w4, lo\n sub w16, w7, w17\n ldr w9, [x6, x17, lsl #2]\n add x7, x0, x17, lsl #5\n",
            "mvn w15, w15\n ldr q2, [x7]\n sub w13, w13, w10\n ldr q3, [x7, #16]\n sub w15, w15, w11\n",
            "add v4.4s, v2.4s, ", $m, ".4s\n",
            "lsl x6, x23, x8\n lsr x17, x8, #32\n bic w10, w12, w6\n lsr x12, x12, x8\n adds w7, w17, w10\n",
            "ushl v5.4s, v4.4s, v27.4s\n",
            "ldr w6, [x0, #{chan} + ", $c, "*{size} + {width} + 8]\n",
            "sub w13, w13, w8\n",
            "mla ", $m, ".4s, v5.4s, v3.4s\n",
            "lsr x17, x12, #1\n madd w8, w16, w6, w9\n and w16, w12, #1\n cinc w9, w22, pl\n add w6, w16, w10\n",
            "add w16, w6, w7\n csel x12, x17, x12, pl\n",
            "ushr v6.4s, ", $m, ".4s, #4\n",
            "csel w6, w16, w10, pl\n add w17, w8, w6\n sbfx w7, w12, #0, #1\n add v16.4s, v6.4s, v28.4s\n",
            "eor w10, w17, w7\n orr v7.16b, v6.16b, v28.16b\n clz v17.4s, v7.4s\n",
            "str w10, [x1, #4*", $c, "]\n",
            "ext v18.16b, v31.16b, v16.16b, #12\n sub w13, w13, w9\n sub v19.4s, v30.4s, v17.4s\n",
            "ext v22.16b, v31.16b, v18.16b, #8\n ext v20.16b, v31.16b, v18.16b, #12\n",
            "ushl v21.4s, v29.4s, v19.4s\n lsr x12, x12, #1\n sub v23.4s, v16.4s, v21.4s\n",
            "add v24.4s, v18.4s, v20.4s\n",
            "str q16, [x0, #{chan} + ", $c, "*{size} + {width}]\n",
            "zip2 v25.4s, v19.4s, v23.4s\n zip1 v26.4s, v19.4s, v23.4s\n",
            "str q26, [x0, #{chan} + ", $c, "*{size}]\n",
            "add v2.4s, v24.4s, v22.4s\n",
            "fmov ", $first, ", s16\n",
            "str q25, [x0, #{chan} + ", $c, "*{size} + 16]\n",
            "str q2, [x0, #{chan} + ", $c, "*{size} + {low}]\n",
        )
    };
}

/// Reads whole frames for as long as nothing unusual comes: runs of zeros, very long codes and
/// the last bytes are left to `Words::read_any`. Returns how many it did, and how many samples of
/// the next.
fn words<const N: usize>(w: &mut Words, frames: &mut [[i32; 2]]) -> (usize, usize) {
    if w.at + 24 > w.bytes.len() || frames.is_empty() {
        return (0, 0);
    }
    let mut s = WordState {
        moves: MOVES.map(|m| [[m[0].0, m[1].0, m[2].0, 0], [m[0].1, m[1].1, m[2].1, 0]]),
        channels: Default::default(),
    };
    for (c, m) in s.channels.iter_mut().zip(&w.medians) {
        let width = m.map(|m| (m >> 4) + 1);
        for (class, width) in c.class.iter_mut().zip(width) {
            let short = 31 - ((width - 1) | 1).leading_zeros();
            *class = [short, width.wrapping_sub(2 << short)];
        }
        c.width = [width[0], width[1], width[2], 1];
        c.low = [0, width[0], width[0].wrapping_add(width[1]), width[0].wrapping_add(width[1]).wrapping_add(width[2])];
    }
    let (idle, more) = match w.held {
        None => (0, 0),
        Some(b) => (1 - b, b),
    };
    let four = |m: [u32; 3]| [m[0], m[1], m[2], 0];
    let mut medians = [four(w.medians[0]), four(w.medians[1])];
    // For one channel, the other's median is taken to be at the bottom, as it is there.
    let first = s.channels.each_ref().map(|c| c.width[0]);
    let range = frames.as_mut_ptr_range();
    let bytes = w.bytes.as_ptr();
    let (mut at, mut out) = (unsafe { bytes.add(w.at) }, range.start);
    let (mut read, mut more, mut samples) = (idle.wrapping_sub(1), more, 0u32);
    let shifts = [-7i32, -6, -5, 0];
    let mut left = w.left as u64;
    macro_rules! run {
        ($($code:expr),*) => {
            // SAFETY: a frame is written only below `x3`, the frames' end, and begun only where
            // 24 bytes can still be read, of which its two refills need at most 16.
            unsafe {
                asm!(
                    "ldp q0, q1, [x9]", "ldr q27, [x10]",
                    "movi v28.4s, #1", "movi v29.4s, #2", "movi v30.4s, #31", "movi v31.4s, #0",
                    ".p2align 5",
                    "2:",
                    "cmp x14, x2", "b.hi 3f",
                    $($code,)*
                    "add x1, x1, #8", "cmp x1, x3", "b.lo 2b",
                    "3:", "mov w8, #0", "b 5f",
                    "4:", "mov w8, #1",
                    "5:", "stp q0, q1, [x5]",
                    chan = const std::mem::offset_of!(WordState, channels), size = const size_of::<WordChannel>(),
                    low = const std::mem::offset_of!(WordChannel, low), width = const std::mem::offset_of!(WordChannel, width),
                    in("x0") &mut s, inout("x1") out, inout("x14") at, inout("x12") w.cache, inout("x13") left,
                    in("x2") bytes.add(w.bytes.len() - 24), in("x3") range.end, in("w4") 3, in("x5") &mut medians,
                    inout("w15") read, inout("w11") more, out("w8") samples,
                    inout("x9") &medians => _, inout("x10") &shifts => _, out("x7") _, out("x16") _, out("x17") _,
                    inout("w20") first[0] => _, inout("w21") first[1] => _, in("w22") 1, in("x23") u64::MAX,
                    out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _,
                    out("x6") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _,
                    out("v20") _, out("v21") _, out("v22") _, out("v23") _, out("v24") _, out("v25") _, out("v26") _,
                    out("v27") _, out("v28") _, out("v29") _, out("v30") _, out("v31") _,
                    options(nostack),
                )
            }
        };
    }
    if N == 2 {
        run!(word!("0", "v0", "w20", "3"), word!("1", "v1", "w21", "4"))
    } else {
        run!(word!("0", "v0", "w20", "3"))
    }
    w.left = left as u32;
    w.at = at as usize - bytes as usize;
    w.held = match (read, more) {
        (0, _) => Some(0),
        (_, 1) => Some(1),
        _ => None,
    };
    w.medians = medians.map(|[a, b, c, _]| [a, b, c]);
    ((out as usize - range.start as usize) / size_of::<[i32; 2]>(), samples as usize)
}

/// `Words::read` for this processor.
pub(super) fn read_words<const N: usize>(w: &mut Words, mut frames: &mut [[i32; 2]]) -> anyhow::Result<()> {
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
    /// For each channel and class up to 3 the lowest value and how many there are.
    classes: [[[u32; 2]; 4]; 2],
    medians: [[u32; 4]; 2],
    shifts: [i32; 4],
    /// From where on a frame may read too far in the correction file.
    end: u64,
    /// `words::exp_part`, and the last eight bits of `words::log` by a number's first nine.
    exp: [u16; 256],
    log: [u8; 512],
}
const HYBRID_TABLES: ([u16; 256], [u8; 512]) = {
    let mut t = ([0; 256], [0; 512]);
    let mut i = 0;
    while i < 256 {
        t.0[i] = super::words::exp_part(i as u32) as u16;
        t.1[256 + i] = super::words::LOG2[i];
        i += 1;
    }
    t
};

/// What only one of the two kinds has: `rest` is with the correction file.
macro_rules! only {
    (rest, rest, $code:expr) => { $code };
    (alone, alone, $code:expr) => { $code };
    ($a:ident, $b:ident, $code:expr) => { "" };
}
/// What the classes are for a channel's next sample, from its medians: eleven instructions, which
/// are spread among those that come after it. The first channel's use v4 to v7, the second's v16 to
/// v19.
macro_rules! class {
    ("0", $k:tt) => { class!("0", "v0", "v4", "v5", "v6", "v7", "q5", "q7", $k) };
    ("1", $k:tt) => { class!("1", "v1", "v16", "v17", "v18", "v19", "q17", "q19", $k) };
    // The encoder's: the medians are in v24 and v25 there, and the second channel's use v0 to v3.
    ("A", $k:tt) => { class!("0", "v24", "v4", "v5", "v6", "v7", "q5", "q7", $k) };
    ("B", $k:tt) => { class!("1", "v25", "v0", "v1", "v2", "v3", "q1", "q3", $k) };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 0) => { concat!("ushr ", $w, ".4s, ", $m, ".4s, #4\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 1) => { concat!("add ", $w, ".4s, ", $w, ".4s, v28.4s\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 2) => { concat!("ext ", $a, ".16b, v31.16b, ", $w, ".16b, #12\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 3) => { concat!("ext ", $b, ".16b, v31.16b, ", $w, ".16b, #8\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 4) => { concat!("ext ", $d, ".16b, v31.16b, ", $w, ".16b, #4\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 5) => { concat!("add ", $b, ".4s, ", $b, ".4s, ", $a, ".4s\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 6) => { concat!("ins ", $w, ".s[3], ", $w, ".s[2]\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 7) => { concat!("add ", $b, ".4s, ", $b, ".4s, ", $d, ".4s\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 8) => { concat!("zip1 ", $a, ".4s, ", $b, ".4s, ", $w, ".4s\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 9) => { concat!("zip2 ", $d, ".4s, ", $b, ".4s, ", $w, ".4s\n") };
    ($c:tt, $m:tt, $w:tt, $a:tt, $b:tt, $d:tt, $qa:tt, $qd:tt, 10) => { concat!("stp ", $qa, ", ", $qd, ", [x0, #{classes} + 32*", $c, "]\n") };
}
/// Nothing, where a macro takes one of those and there is none to come.
macro_rules! no_class {
    ($c:tt, $k:tt) => { "" };
}
/// Tops up x5, which has the bits the other way round and inverted: the next one is the highest, and
/// 0 for a 1. The lowest is set, and how far that has moved up says how many were used, of which there
/// may be 56. x6 is where they are, in bits. Uses x21 and x22.
macro_rules! refill {
    () => {
        "rbit x21, x5\n clz x21, x21\n add x6, x6, x21\n lsr x21, x6, #3\n and x22, x6, #7\n ldr x5, [x21]\n mvn x5, x5\n rbit x5, x5\n lsl x5, x5, x22\n orr x5, x5, #1\n"
    };
}
/// Tops up x7, the correction file's bits as they are, with the highest one set, from x8 on.
macro_rules! refill_rest {
    () => {
        "clz x21, x7\n add x8, x8, x21\n lsr x21, x8, #3\n and x22, x8, #7\n ldr x7, [x21]\n lsr x7, x7, x22\n orr x7, x7, #0x8000000000000000\n"
    };
}
/// One of w26 values to w22, from `$bits` as they are. Uses x21, x23 and x24.
macro_rules! coded_value {
    ($bits:literal) => {
        concat!(
            "sub w21, w26, #1\n mov x22, #-1\n orr w21, w21, #1\n mov w23, #2\n clz w21, w21\n eor w21, w21, #31\n",
            "lsl x22, x22, x21\n lsl w23, w23, w21\n bic x22, x", $bits, ", x22\n lsr x", $bits, ", x", $bits, ", x21\n sub w23, w23, w26\n",
            "and w24, w", $bits, ", #1\n cmp w22, w23\n add w24, w24, w22, lsl #1\n cset w21, hs\n sub w24, w24, w23\n",
            "lsr x", $bits, ", x", $bits, ", x21\n csel w22, w24, w22, hs\n",
        )
    };
}
/// The next bit says in which half of the w26 values from w25 on it is.
macro_rules! halve {
    () => {
        "lsr w21, w26, #1\n adds x5, x5, x5\n sub w26, w26, w21\n add w22, w25, w21\n csel w26, w21, w26, cs\n csel w25, w25, w22, cs\n cmp w26, w27\n"
    };
}
/// One sample of channel `$c`, whose medians are in `$m`, level in `$slow` and that as it counts for
/// the frame in `$level`. w27 has its limit. Leaves by `$out` with nothing of it used.
macro_rules! hybrid_word {
    ($kind:ident, $c:literal, $m:literal, $slow:literal, $level:literal, $out:literal, $class:ident) => {
        concat!(
            // The unary code, if there is one (w9 is 0 if not, else -1), and the class: w24. In between is what
            // the last sample has left to do.
            "clz x21, x5\n", $class!("0", 0), "and w21, w21, w9\n cmp w21, #15\n b.hi ", $out, "f\n",
            "sub w22, w21, w9\n lsr w24, w21, #1\n", $class!("0", 1), "lsl x5, x5, x22\n add w24, w24, w10\n and w10, w21, #1\n mvn w9, w9\n",
            $class!("0", 2), "cmp w24, #3\n sub w9, w9, w10\n b.hi 3", $c, "f\n",
            // Its lowest value and how many there are.
            "add x23, x0, x24, lsl #3\n add x21, x0, x24, lsl #5\n ldp w25, w26, [x23, #{classes} + 32*", $c, "]\n 4", $c, ":\n",
            $class!("0", 3),
            // The medians move, and with them the classes for the next time, in between.
            "ldp q2, q3, [x21]\n cbz w27, 5", $c, "f\n add w27, w27, #1\n", $class!("0", 4), $class!("0", 5), "add v2.4s, v2.4s, ", $m, ".4s\n cmp w26, w27\n",
            $class!("0", 6), "ushl v2.4s, v2.4s, v27.4s\n b.ls 8", $c, "f\n",
            halve!(), "b.ls 8", $c, "f\n", halve!(), "b.ls 8", $c, "f\n", halve!(), "b.ls 8", $c, "f\n",
            halve!(), "b.ls 8", $c, "f\n", halve!(), "b.ls 8", $c, "f\n", halve!(), "b.hi 7", $c, "f\n",
            "8", $c, ":\n mla ", $m, ".4s, v2.4s, v3.4s\n",
            only!($kind, rest, refill_rest!()),
            only!($kind, rest, coded_value!("7")),
            "lsr w26, w26, #1\n add w25, w25, w26\n",
            only!($kind, rest, "sub w22, w22, w26\n"),
            // w25: the sample without its sign, which is the next bit, and w22 what is missing.
            "6", $c, ":\n adds x5, x5, x5\n add w23, w25, w25, lsr #9\n csetm w21, cc\n", $class!("0", 7), "clz w26, w23\n eor w24, w25, w21\n",
            "sub w", $slow, ", w", $slow, ", w", $level, "\n lsl w23, w23, w26\n str w24, [x1, #4*", $c, "]\n", $class!("0", 8),
            only!($kind, rest, concat!("eor w22, w22, w21\n sub w22, w22, w21\n str w22, [x2, #4*", $c, "]\n")),
            // The level goes on by a 256th of the sample's logarithm.
            "lsr w23, w23, #23\n sub w", $slow, ", w", $slow, ", w26, lsl #8\n ldrb w23, [x4, w23, uxtw]\n", $class!("0", 9),
            "add w", $slow, ", w", $slow, ", #2, lsl #12\n", $class!("0", 10), "add w", $slow, ", w", $slow, ", w23\n",
        )
    };
}
/// What is seldom needed for a sample, and goes back to it.
macro_rules! hybrid_seldom {
    ($c:literal, $m:literal, $class:ident) => {
        concat!(
            // A class above 3.
            "3", $c, ":\n ldp w25, w26, [x0, #{classes} + 32*", $c, " + 24]\n sub w21, w24, #3\n madd w25, w21, w26, w25\n add x21, x0, #96\n b 4", $c, "b\n",
            // Exactly as it was, and so with nothing missing. What is left of the last sample's work where this
            // is gone to is done here too.
            "5", $c, ":\n", $class!("0", 4), $class!("0", 5), $class!("0", 6), "add v2.4s, v2.4s, ", $m, ".4s\n ushl v2.4s, v2.4s, v27.4s\n mla ", $m, ".4s, v2.4s, v3.4s\n",
            refill!(), "mvn x5, x5\n rbit x5, x5\n orr x5, x5, #0x8000000000000000\n mov x27, x5\n", coded_value!("27"),
            // x27 has moved down by as many as were used: these first, then a refill.
            "clz x21, x27\n add x6, x6, x21\n mov x5, #1\n add w25, w25, w22\n", refill!(), "mov w22, #0\n b 6", $c, "b\n",
            // Many more steps.
            "7", $c, ":\n", refill!(), "2:\n", halve!(), "b.hi 2b\n", refill!(), "b 8", $c, "b\n",
        )
    };
}
/// A frame's refill, as above, its limits, and what the last sample has left to do. The limits go by how
/// loud each channel is: the louder one gets more of the bits, but not more than there are. The first
/// one's to w27, the second's to w15.
macro_rules! hybrid_start {
    (2) => {
        concat!(
            "rbit x25, x5\n add w13, w11, #128\n clz x25, x25\n add w14, w12, #128\n", class!("1", 0), "lsr w13, w13, #8\n add x6, x6, x25\n lsr w14, w14, #8\n",
            class!("1", 1), "sub w21, w14, w13\n lsr x25, x6, #3\n add w21, w21, w16\n and x26, x6, #7\n asr w21, w21, #1\n ldr x5, [x25]\n",
            "cmp w21, w17\n", class!("1", 2), "csel w21, w21, w17, lt\n", class!("1", 3), "mvn x5, x5\n cmn w21, w17\n", class!("1", 4),
            "csneg w21, w21, w17, ge\n rbit x5, x5\n add w22, w13, w21\n sub w24, w14, w21\n lsl x5, x5, x26\n add w22, w22, w20\n",
            class!("1", 5), "add w24, w24, w20\n and w23, w22, #255\n orr x5, x5, #1\n cmp w22, #0\n ldrh w23, [x3, w23, uxtw #1]\n",
            "and w25, w24, #255\n", class!("1", 6), "lsr w22, w22, #8\n ldrh w25, [x3, w25, uxtw #1]\n", class!("1", 7),
            "csel w23, w23, wzr, gt\n cmp w24, #0\n lsr w24, w24, #8\n csel w25, w25, wzr, gt\n lsl x23, x23, x22\n lsl x25, x25, x24\n",
            class!("1", 8), "lsr x27, x23, #9\n", class!("1", 9), "lsr x15, x25, #9\n", class!("1", 10),
        )
    };
    (1) => {
        concat!(
            "rbit x25, x5\n add w13, w11, #128\n clz x25, x25\n", class!("0", 0), "lsr w13, w13, #8\n add x6, x6, x25\n", class!("0", 1),
            "add w22, w13, w20\n lsr x25, x6, #3\n and x26, x6, #7\n", class!("0", 2), "ldr x5, [x25]\n and w23, w22, #255\n", class!("0", 3), "cmp w22, #0\n",
            "ldrh w23, [x3, w23, uxtw #1]\n", class!("0", 4), "mvn x5, x5\n lsr w22, w22, #8\n rbit x5, x5\n", class!("0", 5), "csel w23, w23, wzr, gt\n",
            "lsl x5, x5, x26\n", class!("0", 6), "lsl x23, x23, x22\n orr x5, x5, #1\n", class!("0", 7), class!("0", 8), "lsr x27, x23, #9\n", class!("0", 9), class!("0", 10),
        )
    };
}

/// Reads whole frames of a usual hybrid block for as long as nothing unusual comes: silence, very
/// long codes and the last bytes are left to `Reader`. With `REST` also what is missing from them, from
/// the correction file. Returns how many frames it did, and how many samples of the next.
///
/// Only with `Rate::usual`.
pub(super) fn hybrid_frames<const N: usize, const REST: bool>(r: &mut super::hybrid::Reader, frames: &mut [[i32; 2]], missing: &mut [[i32; 2]]) -> (usize, usize) {
    /// More than a frame's refills go on and read, in bytes.
    const FAR: usize = 48;
    if r.w.bytes.len() < r.w.at + FAR || REST && r.more.bytes.len() < r.more.at + FAR || frames.is_empty() {
        return (0, 0);
    }
    assert_eq!(frames.len(), missing.len());
    let range = frames.as_mut_ptr_range();
    let ([second, most], mut slow) = r.rate.usual_parts();
    let bit = |w: &Words, byte: usize| (w.bytes.as_ptr() as u64 + byte as u64) * 8;
    let mut s = HybridState {
        moves: MOVES.map(|m| [[m[0].0, m[1].0, m[2].0, 0], [m[0].1, m[1].1, m[2].1, 0]]),
        classes: r.w.medians.map(|m| {
            let [a, b, c] = m.map(|m| (m >> 4) + 1);
            [[0, a], [a, b], [a.wrapping_add(b), c], [a.wrapping_add(b).wrapping_add(c), c]]
        }),
        medians: r.w.medians.map(|m| [m[0], m[1], m[2], 0]),
        shifts: [-7, -6, -5, 0],
        end: bit(&r.more, r.more.bytes.len().saturating_sub(FAR)),
        exp: HYBRID_TABLES.0,
        log: HYBRID_TABLES.1,
    };
    // Where the next bit is, and nothing loaded yet.
    let (mut bits, mut at) = (1u64, bit(&r.w, r.w.at) - r.w.left as u64);
    let (mut bits2, mut at2) = (1u64 << 63, bit(&r.more, r.more.at) - r.more.left as u64);
    let (mut out, mut read, mut up, mut samples) = (range.start, r.idle.wrapping_sub(1), r.up, 0u32);
    let mut limit = 0u32;
    macro_rules! run {
        ($kind:ident, $n:tt, $silent:literal, [$($word:expr),*], [$($seldom:expr),*]) => {
            // SAFETY: a frame is begun only where there is one, and where both files have FAR bytes more. Its
            // samples take at most 16 and 33 bits each, after which 8 bytes are read, and no index can be more
            // than its table has.
            unsafe {
                asm!(
                    "ldp q0, q1, [x0, #{medians}]", "ldr q27, [x0, #{shifts}]", "movi v28.4s, #1", "movi v31.4s, #0",
                    ".p2align 5",
                    "2:",
                    "cmp x6, x28", "b.hi 3f",
                    only!($kind, rest, "ldr x21, [x0, #{end}]\n cmp x8, x21\n b.hi 3f"),
                    // Zeros may come in runs once all first medians are under 2, which one step can bring about.
                    $silent,
                    "cmp w21, #4", "b.lo 3f",
                    hybrid_start!($n),
                    $($word,)*
                    "add x1, x1, #8", only!($kind, rest, "add x2, x2, #8"), "cmp x1, x30", "b.lo 2b",
                    "3:", "mov w21, #0", "b 9f",
                    "4:", "mov w21, #1", "b 9f",
                    $($seldom,)*
                    "9:", "stp q0, q1, [x0, #{medians}]",
                    "// {end}",
                    medians = const std::mem::offset_of!(HybridState, medians), shifts = const std::mem::offset_of!(HybridState, shifts),
                    classes = const std::mem::offset_of!(HybridState, classes), end = const std::mem::offset_of!(HybridState, end),
                    in("x0") &mut s, inout("x1") out, inout("x2") missing.as_mut_ptr() => _, in("x3") s.exp.as_ptr(), in("x4") s.log.as_ptr(),
                    inout("x5") bits, inout("x6") at, inout("x7") bits2, inout("x8") at2, inout("w9") read, inout("w10") up,
                    inout("w11") slow[0], inout("w12") slow[1], out("w13") _, out("w14") _, out("w15") limit,
                    in("w16") second + 1, in("w17") most, in("w20") 256 - most,
                    out("w21") samples, out("x22") _, out("x23") _, out("x24") _, out("x25") _, out("x26") _, out("x27") _,
                    in("x28") bit(&r.w, r.w.bytes.len() - FAR), in("x30") range.end,
                    out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _,
                    out("v27") _, out("v28") _, out("v31") _,
                    options(nostack),
                )
            }
        };
    }
    match (N, REST) {
        (2, false) => run!(alone, 2, "fmov w21, s0\n fmov w22, s1\n orr w21, w21, w22",
            [hybrid_word!(alone, "0", "v0", "11", "13", "3", no_class), "mov w27, w15", hybrid_word!(alone, "1", "v1", "12", "14", "4", class)],
            [hybrid_seldom!("0", "v0", no_class), hybrid_seldom!("1", "v1", class)]),
        (2, true) => run!(rest, 2, "fmov w21, s0\n fmov w22, s1\n orr w21, w21, w22",
            [hybrid_word!(rest, "0", "v0", "11", "13", "3", no_class), "mov w27, w15", hybrid_word!(rest, "1", "v1", "12", "14", "4", class)],
            [hybrid_seldom!("0", "v0", no_class), hybrid_seldom!("1", "v1", class)]),
        (_, false) => run!(alone, 1, "fmov w21, s0", [hybrid_word!(alone, "0", "v0", "11", "13", "3", no_class)], [hybrid_seldom!("0", "v0", no_class)]),
        (_, true) => run!(rest, 1, "fmov w21, s0", [hybrid_word!(rest, "0", "v0", "11", "13", "3", no_class)], [hybrid_seldom!("0", "v0", no_class)]),
    }
    let back = |w: &mut Words, used: u32, at: u64| {
        let at = at + used as u64 - bit(w, 0);
        (w.at, w.cache, w.left) = (at as usize / 8, 0, 0);
        w.refill();
        w.consume(at as u32 % 8);
    };
    back(&mut r.w, bits.trailing_zeros(), at);
    if REST {
        back(&mut r.more, bits2.leading_zeros(), at2);
    }
    r.w.medians = s.medians.map(|[a, b, c, _]| [a, b, c]);
    (r.idle, r.up) = ((read == 0) as u32, up);
    r.rate.set_usual(slow, limit);
    ((out as usize - range.start as usize) / size_of::<[i32; 2]>(), samples as usize)
}

/// How many vectors of predictors there can be, and how many frames `frames_with` does in one go: so
/// many rows are kept, and eight before them.
const VECTORS: usize = 8;
const ROWS: usize = 64;
type Row = [i32; 4 * VECTORS];

/// What the assembly in `frames_with` works from, and where the writing is.
#[repr(C, align(32))]
struct CodeState {
    /// `MOVES`, for each class what to add and then what to multiply by.
    moves: [[[u32; 4]; 2]; 4],
    // Pairs can only be loaded from the first 256 bytes: these come first.
    /// The filter for the noise, and what is to be taken off a frame's outcome for its next error.
    error: [i32; 2],
    at_weight: [i32; 2],
    step: [i32; 2],
    less: [i32; 2],
    /// All that the predictors take off it.
    whole: [i32; 2],
    slow: [u32; 2],
    /// The second channel's bitrate and 1, the first one's, and 256 less that.
    second: i32,
    bitrate: i32,
    add: i32,
    joint: u32,
    /// For each channel and class up to 3 the lowest value and how many there are.
    classes: [[[u32; 2]; 4]; 2],
    medians: [[u32; 4]; 2],
    shifts: [i32; 4],
    /// `Put`: the held word and its length, a state as in `words::CODES` times 16, fewer than eight
    /// bits, and where they go.
    held: u64,
    held_len: u64,
    state: u64,
    /// 1 if the held word's code is too long for the table, 2 if one of the frame's classes is.
    long: u64,
    bits: u64,
    used: u64,
    at: *mut u8,
    /// The same for the correction file.
    bits2: u64,
    used2: u64,
    at2: *mut u8,
    /// A frame's words that are left for `Put` if `waiting` is set.
    body: [u64; 2],
    len: [u64; 2],
    class: [u64; 2],
    waiting: u64,
    crc: u32,
    /// All the residuals' bits together.
    all: u32,
    /// The next frame, their end, where it goes among the rows, and its weight for the filter or null.
    data: *const [i32; 2],
    data_end: *const [i32; 2],
    row: *mut i32,
    curve: *const i16,
    /// For each predictor where the sample is that it takes from longer ago, in bytes from `row`: where
    /// there is none it is the column behind all others, which stays 0.
    from: [i64; 2 * VECTORS],
    /// What the last frame counts for the others, doubled, and the one before it.
    last_by: Row,
    older_by: Row,
    /// Which look at the other channel, and the most their weights can be. Only `swap` uses them.
    other: Row,
    most: Row,
    delta: Row,
    weights: Row,
    last: Row,
    /// The frame before the last times `older_by`.
    older: Row,
    /// What the predictors make of the frame at hand: what each takes off, that with all that is taken
    /// off after it, and `delta` with the sign of what it looked at.
    taken: Row,
    sums: Row,
    push: Row,
    codes: [[u8; 8]; 80],
    exp: [u16; 256],
    log: [u8; 512],
}

/// Which half of the `$n` values from `$low` on the sample is in goes to `$code` as its lowest bit.
macro_rules! code_step {
    ($v:literal, $low:literal, $n:literal, $limit:literal, $code:literal) => {
        concat!(
            "lsr w25, ", $n, ", #1\n add w26, ", $low, ", w25\n sub ", $n, ", ", $n, ", w25\n cmp ", $v, ", w26\n",
            "csel ", $low, ", w26, ", $low, ", hs\n csel ", $n, ", ", $n, ", w25, hs\n adc ", $code, ", ", $code, ", ", $code, "\n cmp ", $n, ", ", $limit, "\n",
        )
    };
}
/// One sample, number `$c` of the frame: `$v` is its size and `$s` its sign, `$low` its class's lowest
/// value and `$n` how many there are. `$low` becomes what a decoder will have, `$code` its code with
/// the sign, and `$len` the length of that.
macro_rules! code_word {
    ($kind:ident, $c:literal, $v:literal, $s:literal, $low:literal, $n:literal, $limit:literal, $code:literal, $len:literal, $slow:literal, $level:literal) => {
        concat!(
            "mov ", $code, ", #1\n cbz ", $limit, ", 5", $c, "f\n add ", $limit, ", ", $limit, ", #1\n cmp ", $n, ", ", $limit, "\n b.ls 8", $c, "f\n",
            code_step!($v, $low, $n, $limit, $code), "b.ls 8", $c, "f\n", code_step!($v, $low, $n, $limit, $code), "b.ls 8", $c, "f\n",
            code_step!($v, $low, $n, $limit, $code), "b.ls 8", $c, "f\n", code_step!($v, $low, $n, $limit, $code), "b.ls 8", $c, "f\n",
            "7", $c, ":\n", code_step!($v, $low, $n, $limit, $code), "b.hi 7", $c, "b\n",
            "8", $c, ":\n",
            only!($kind, rest, concat!(
                // Which of those left it is, to the correction file. Those from w26 on take a bit more.
                "sub w25, ", $n, ", #1\n orr w25, w25, #1\n mov w26, #2\n clz w25, w25\n eor w25, w25, #31\n lsl w26, w26, w25\n sub w27, ", $v, ", ", $low, "\n",
                "sub w26, w26, ", $n, "\n add w28, w27, w26\n and w30, w28, #1\n lsr w28, w28, #1\n lsl w30, w30, w25\n cmp w27, w26\n orr w28, w28, w30\n",
                "csel w27, w28, w27, hs\n cinc w25, w25, hs\n",
                "ldp x26, x28, [x0, #{bits2}]\n ldr x30, [x0, #{at2}]\n lsl x27, x27, x28\n add w28, w28, w25\n orr x26, x26, x27\n and w27, w28, #56\n",
                "str x26, [x30]\n add x30, x30, x28, lsr #3\n lsr x26, x26, x27\n and w28, w28, #7\n str x30, [x0, #{at2}]\n stp x26, x28, [x0, #{bits2}]\n",
            )),
            // From the middle of what is left. The code has a 1 above it, and gets the sign.
            "add ", $low, ", ", $low, ", ", $n, ", lsr #1\n add ", $code, ", ", $code, ", ", $code, "\n add w26, ", $low, ", ", $low, ", lsr #9\n sub ", $code, ", ", $code, ", ", $s, ", sxtw\n",
            "clz w27, w26\n clz ", $len, ", ", $code, "\n rbit ", $code, ", ", $code, "\n lsl w26, w26, w27\n lsr ", $code, ", ", $code, ", ", $len, "\n",
            "6", $c, ":\n",
            // The level goes on by a 256th of the sample's logarithm.
            "lsr w26, w26, #23\n sub ", $slow, ", ", $slow, ", ", $level, "\n add x26, x26, x0\n sub ", $slow, ", ", $slow, ", w27, lsl #8\n ldrb w26, [x26, #{log}]\n",
            "eor ", $len, ", ", $len, ", #63\n add ", $slow, ", ", $slow, ", #2, lsl #12\n lsr ", $code, ", ", $code, ", #1\n add ", $slow, ", ", $slow, ", w26\n",
        )
    };
}
/// A sample that has to be exact: as a word it is made to look like the others.
macro_rules! code_exactly {
    ($c:literal, $v:literal, $s:literal, $low:literal, $n:literal, $code:literal, $len:literal) => {
        concat!(
            "5", $c, ":\n sub w25, ", $n, ", #1\n orr w25, w25, #1\n mov w26, #2\n clz w25, w25\n eor w25, w25, #31\n lsl w26, w26, w25\n sub w27, ", $v, ", ", $low, "\n",
            "sub w26, w26, ", $n, "\n add w28, w27, w26\n and w30, w28, #1\n lsr w28, w28, #1\n lsl w30, w30, w25\n cmp w27, w26\n orr w28, w28, w30\n",
            "csel w27, w28, w27, hs\n cinc w25, w25, hs\n and w28, ", $s, ", #1\n lsl x28, x28, x25\n orr x27, x27, x28\n lsl ", $code, ", x27, #1\n",
            "mov w28, #62\n sub ", $len, ", x28, x25\n mov ", $low, ", ", $v, "\n",
            "add w26, ", $low, ", ", $low, ", lsr #9\n clz w27, w26\n lsl w26, w26, w27\n b 6", $c, "b\n",
        )
    };
}

/// `$step` for each vector of a group: its number, and by their numbers the registers with its weights
/// and its last samples, and three to work in. A step is done for all of them before the next one, so
/// that none waits for its own.
macro_rules! each {
    ($step:ident, $kind:tt, 1) => { $step!($kind, "0", "8", "16", "0", "1", "2") };
    ($step:ident, $kind:tt, 3) => { concat!($step!($kind, "0", "8", "16", "0", "1", "2"), $step!($kind, "1", "9", "17", "3", "4", "5"), $step!($kind, "2", "10", "18", "6", "7", "29")) };
    ($step:ident, $kind:tt, 5) => { concat!($step!($kind, "3", "11", "19", "0", "1", "2"), $step!($kind, "4", "12", "20", "3", "4", "5")) };
    ($step:ident, $kind:tt, 6) => { concat!($step!($kind, "3", "11", "19", "0", "1", "2"), $step!($kind, "4", "12", "20", "3", "4", "5"), $step!($kind, "5", "13", "21", "6", "7", "29")) };
    ($step:ident, $kind:tt, 8) => { concat!($step!($kind, "6", "14", "22", "0", "1", "2"), $step!($kind, "7", "15", "23", "3", "4", "5")) };
}
/// `$group` for as many groups as `$n` vectors are.
macro_rules! groups {
    ($group:ident, $kind:tt, 1) => { $group!($kind, 1) };
    ($group:ident, $kind:tt, 3) => { $group!($kind, 3) };
    ($group:ident, $kind:tt, 5) => { concat!($group!($kind, 3), $group!($kind, 5)) };
    ($group:ident, $kind:tt, 8) => { concat!($group!($kind, 3), $group!($kind, 6), $group!($kind, 8)) };
}
macro_rules! group_load {
    ($kind:tt, $g:tt) => { each!(vector_load, $kind, $g) };
}
macro_rules! group_store {
    ($kind:tt, $g:tt) => { each!(vector_store, $kind, $g) };
}
/// What the predictors take off a frame.
macro_rules! group_expect {
    ($kind:tt, $g:tt) => {
        concat!(
            each!(expect_from, $kind, $g), each!(expect_near, $kind, $g), each!(expect_older, $kind, $g), each!(expect_add, $kind, $g), each!(expect_half, $kind, $g), each!(expect_seen, $kind, $g),
            each!(expect_parts, $kind, $g), each!(expect_low, $kind, $g), each!(expect_high, $kind, $g), each!(expect_taken, $kind, $g), each!(expect_whole, $kind, $g),
            each!(expect_signs, $kind, $g), each!(expect_sign, $kind, $g), each!(expect_push, $kind, $g), each!(expect_store, $kind, $g),
        )
    };
}
/// What they learn from it. v30 has what a decoder will have after all of them, in every pair.
macro_rules! group_learn {
    ($kind:tt, $g:tt) => {
        concat!(
            each!(learn_older, $kind, $g), each!(learn_times, $kind, $g), each!(learn_sums, $kind, $g), each!(learn_given, $kind, $g), each!(learn_store, $kind, $g), each!(learn_without, $kind, $g),
            each!(learn_signs, $kind, $g), each!(learn_push, $kind, $g), each!(learn_sign, $kind, $g), each!(learn_moved, $kind, $g), each!(learn_limits, $kind, $g),
        )
    };
}
macro_rules! vector_load {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $w, ", [x0, #{weights} + 16*", $g, "]\n ldr q", $l, ", [x0, #{last} + 16*", $g, "]\n") };
}
macro_rules! vector_store {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("str q", $w, ", [x0, #{weights} + 16*", $g, "]\n str q", $l, ", [x0, #{last} + 16*", $g, "]\n") };
}
macro_rules! expect_from {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr x21, [x0, #{from} + 16*", $g, "]\n ldr x22, [x0, #{from} + 16*", $g, " + 8]\n add x22, x20, x22\n ldr d", $a, ", [x20, x21]\n ld1 {{v", $a, ".d}}[1], [x22]\n") };
}
macro_rules! expect_near {
    (keep, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $b, ", [x0, #{last_by} + 16*", $g, "]\n mul v", $b, ".4s, v", $b, ".4s, v", $l, ".4s\n") };
    (swap, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("rev64 v", $c, ".4s, v", $l, ".4s\n ldr q", $b, ", [x0, #{other} + 16*", $g, "]\n bsl v", $b, ".16b, v", $c, ".16b, v", $l, ".16b\n ldr q", $c, ", [x0, #{last_by} + 16*", $g, "]\n mul v", $b, ".4s, v", $b, ".4s, v", $c, ".4s\n") };
}
macro_rules! expect_older {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $c, ", [x0, #{older} + 16*", $g, "]\n") };
}
macro_rules! expect_add {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("add v", $b, ".4s, v", $b, ".4s, v", $c, ".4s\n") };
}
macro_rules! expect_half {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("sshr v", $b, ".4s, v", $b, ".4s, #1\n") };
}
macro_rules! expect_seen {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("orr v", $a, ".16b, v", $a, ".16b, v", $b, ".16b\n") };
}
macro_rules! expect_parts {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("and v", $c, ".16b, v", $a, ".16b, v27.16b\n sshr v", $b, ".4s, v", $a, ".4s, #10\n") };
}
macro_rules! expect_low {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("mul v", $c, ".4s, v", $c, ".4s, v", $w, ".4s\n") };
}
macro_rules! expect_high {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("mul v", $b, ".4s, v", $b, ".4s, v", $w, ".4s\n") };
}
macro_rules! expect_taken {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("srsra v", $b, ".4s, v", $c, ".4s, #10\n") };
}
macro_rules! expect_whole {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("add v30.4s, v30.4s, v", $b, ".4s\n str q", $b, ", [x0, #{taken} + 16*", $g, "]\n") };
}
macro_rules! expect_signs {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("cmlt v", $b, ".4s, v", $a, ".4s, #0\n cmgt v", $c, ".4s, v", $a, ".4s, #0\n") };
}
macro_rules! expect_sign {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $a, ", [x0, #{delta} + 16*", $g, "]\n sub v", $b, ".4s, v", $b, ".4s, v", $c, ".4s\n") };
}
macro_rules! expect_push {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("mul v", $b, ".4s, v", $b, ".4s, v", $a, ".4s\n") };
}
macro_rules! expect_store {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("str q", $b, ", [x0, #{push} + 16*", $g, "]\n") };
}
macro_rules! learn_older {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $a, ", [x0, #{older_by} + 16*", $g, "]\n") };
}
macro_rules! learn_times {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("mul v", $a, ".4s, v", $a, ".4s, v", $l, ".4s\n") };
}
macro_rules! learn_sums {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $l, ", [x0, #{sums} + 16*", $g, "]\n str q", $a, ", [x0, #{older} + 16*", $g, "]\n") };
}
macro_rules! learn_given {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $b, ", [x0, #{taken} + 16*", $g, "]\n add v", $l, ".4s, v", $l, ".4s, v30.4s\n") };
}
macro_rules! learn_store {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("str q", $l, ", [x20, #16*", $g, "]\n") };
}
macro_rules! learn_without {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("sub v", $b, ".4s, v", $l, ".4s, v", $b, ".4s\n") };
}
macro_rules! learn_signs {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("cmlt v", $a, ".4s, v", $b, ".4s, #0\n cmgt v", $b, ".4s, v", $b, ".4s, #0\n") };
}
macro_rules! learn_push {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $c, ", [x0, #{push} + 16*", $g, "]\n") };
}
macro_rules! learn_sign {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("sub v", $a, ".4s, v", $a, ".4s, v", $b, ".4s\n") };
}
macro_rules! learn_moved {
    ($k:tt, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("mla v", $w, ".4s, v", $c, ".4s, v", $a, ".4s\n") };
}
macro_rules! learn_limits {
    (keep, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { "" };
    (swap, $g:tt, $w:tt, $l:tt, $a:tt, $b:tt, $c:tt) => { concat!("ldr q", $b, ", [x0, #{most} + 16*", $g, "]\n smin v", $w, ".4s, v", $w, ".4s, v", $b, ".4s\n neg v", $b, ".4s, v", $b, ".4s\n smax v", $w, ".4s, v", $w, ".4s, v", $b, ".4s\n") };
}
/// What the filter for the noise adds to a frame, w1 and w2, by its last errors and its weights, as
/// `Shape::moved` has it: ten pieces, to go between vectors' work. w11 and w12 become what is to be
/// taken off the outcome.
macro_rules! filter {
    (0) => { "ldp w1, w2, [x23]\n smaddl x16, w14, w11, x9\n" };
    (1) => { "smaddl x17, w15, w12, x9\n asr w14, w14, #31\n" };
    (2) => { "asr w15, w15, #31\n asr x16, x16, #10\n" };
    (3) => { "asr x17, x17, #10\n neg w16, w16\n" };
    (4) => { "neg w17, w17\n cmp w16, w11\n csel w21, w16, wzr, eq\n cmp w21, #0\n asr w11, w21, #31\n csinc w21, w11, wzr, eq\n" };
    (5) => { "cmp w17, w12\n csel w22, w17, wzr, eq\n cmp w22, #0\n asr w12, w22, #31\n orr w21, w21, w11\n csinc w22, w12, wzr, eq\n" };
    (6) => { "and w21, w21, w14\n orr w22, w22, w12\n" };
    (7) => { "sub w16, w16, w21\n and w22, w22, w15\n" };
    (8) => { "bic w21, w16, w14\n sub w17, w17, w22\n add w11, w1, w21\n" };
    (9) => { "bic w22, w17, w15\n add w1, w1, w16\n add w12, w2, w22\n add w2, w2, w17\n" };
    (none) => { "" };
}
/// Each pair and all after it added up, from the last vector on: `$next` has that for the one after
/// this. The other work in between is `filter`'s.
macro_rules! sums {
    ($g:literal, $x:literal, [$($next:literal)?], $a:tt $b:tt $c:tt $d:tt $e:tt) => {
        concat!(
            "ldr q", $x, ", [x0, #{taken} + 16*", $g, "]\n", filter!($a), "ext v2.16b, v", $x, ".16b, v31.16b, #8\n", filter!($b), "add v", $x, ".4s, v", $x, ".4s, v2.4s\n", filter!($c),
            $("dup v2.2d, v", $next, ".d[0]\n",)? filter!($d), $("add v", $x, ".4s, v", $x, ".4s, v2.4s // and v", $next, "\n",)? filter!($e),
            "str q", $x, ", [x0, #{sums} + 16*", $g, "]\n",
        )
    };
}
macro_rules! all_sums {
    (1) => { concat!(sums!("0", "0", [], 0 1 2 3 4), filter!(5), filter!(6), filter!(7), filter!(8), filter!(9)) };
    (3) => { concat!(sums!("2", "0", [], 0 1 2 3 none), sums!("1", "1", ["0"], 4 none 5 none 6), sums!("0", "0", ["1"], none 7 none 8 9)) };
    (5) => { concat!(sums!("4", "0", [], none none none none none), sums!("3", "1", ["0"], none none none none none), sums!("2", "0", ["1"], 0 1 2 3 none), sums!("1", "1", ["0"], 4 none 5 none 6), sums!("0", "0", ["1"], none 7 none 8 9)) };
    (8) => {
        concat!(
            sums!("7", "0", [], none none none none none), sums!("6", "1", ["0"], none none none none none), sums!("5", "0", ["1"], none none none none none), sums!("4", "1", ["0"], none none none none none),
            sums!("3", "0", ["1"], none none none none none), sums!("2", "1", ["0"], 0 1 2 3 none), sums!("1", "0", ["1"], 4 none 5 none 6), sums!("0", "1", ["0"], none 7 none 8 9),
        )
    };
}

/// Encodes frames of two channels until `data_end`, up to one that is left to `encode_part`, as silence
/// is, or up to and with one whose words are `waiting`.
///
/// # Safety
/// The state's pointers must be good for the frames there are, `row` with eight rows before it, and
/// `at` and `at2` for 16 bytes a frame.
unsafe fn frames_with<const G: usize, const REST: bool, const SWAP: bool>(s: &mut CodeState) {
    macro_rules! run {
        ($n:tt, $kind:ident, $swap:ident) => {
            asm!(
                "// {bits2} {at2} {other} {most}",
                "ldp q24, q25, [x0, #{medians}]\n ldr q26, [x0, #{shifts}]\n movi v27.4s, #3, msl #8\n movi v28.4s, #1\n movi v31.4s, #0",
                groups!(group_load, $swap, $n),
                ".p2align 5",
                "20:\n fmov w21, s24\n fmov w22, s25\n orr w21, w21, w22\n cmp w21, #4\n b.lo 28f",
                "ldr x20, [x0, #{row}]\n movi v30.4s, #0",
                groups!(group_expect, $swap, $n),
                // The filter, meanwhile the sums.
                "ldp w11, w12, [x0, #{error}]\n dup v0.2d, v30.d[1]\n ldr x13, [x0, #{curve}]\n ldr x23, [x0, #{data}]\n mov x9, #512\n add v30.4s, v30.4s, v0.4s\n cbz x13, 23f",
                "ldrsh w14, [x13], #2\n str x13, [x0, #{curve}]\n mov w15, w14\n b 24f",
                "23:\n ldp w14, w15, [x0, #{at_weight}]\n ldp w16, w17, [x0, #{step}]\n add w14, w14, w16\n add w15, w15, w17\n stp w14, w15, [x0, #{at_weight}]\n asr w14, w14, #16\n asr w15, w15, #16",
                "24:\n fmov x24, d30",
                all_sums!($n),
                "ldr w21, [x0, #{joint}]\n stp w11, w12, [x0, #{less}]\n str x24, [x0, #{whole}]\n cbz w21, 25f\n sub w1, w1, w2\n add w2, w2, w1, asr #1\n 25:",
                "sub w1, w1, w24\n lsr x24, x24, #32\n sub w2, w2, w24",
                // Sizes and signs. The classes, from the next ones' lowest values.
                "asr w3, w1, #31\n asr w4, w2, #31\n ldp x20, x21, [x0, #{classes}]\n ldp x7, x8, [x0, #{classes} + 16]",
                "eor w5, w1, w3\n eor w6, w2, w4\n add x9, x8, x8, lsr #32\n cmp w5, w21\n cset w11, hs\n cmp w5, w7\n cinc w11, w11, hs\n cmp w5, w8\n cinc w11, w11, hs\n cmp w5, w9\n cinc w11, w11, hs",
                "ldp x20, x21, [x0, #{classes} + 32]\n ldp x7, x8, [x0, #{classes} + 48]\n ldr w22, [x0, #{all}]\n orr w22, w22, w5\n orr w22, w22, w6\n str w22, [x0, #{all}]",
                "add x9, x8, x8, lsr #32\n cmp w6, w21\n cset w12, hs\n cmp w6, w7\n cinc w12, w12, hs\n cmp w6, w8\n cinc w12, w12, hs\n cmp w6, w9\n cinc w12, w12, hs",
                "orr w22, w11, w12\n tbnz w22, #2, 30f",
                "31:\n add x23, x0, x11, lsl #3\n add x24, x0, x12, lsl #3\n ldp w20, w21, [x23, #{classes}]\n ldp w22, w23, [x24, #{classes} + 32]",
                // The limits, as in `hybrid_start`, to w1 and w2.
                "ldp w13, w14, [x0, #{slow}]\n ldp w10, w17, [x0, #{second}]\n ldr w30, [x0, #{add}]\n add x9, x0, #{exp}\n add w15, w13, #128\n add w16, w14, #128\n lsr w15, w15, #8\n lsr w16, w16, #8",
                "sub w24, w16, w15\n add w24, w24, w10\n asr w24, w24, #1\n cmp w24, w17\n csel w24, w24, w17, lt\n cmn w24, w17\n csneg w24, w24, w17, ge",
                "add x7, x0, x11, lsl #5\n add w25, w15, w24\n add x8, x0, x12, lsl #5\n sub w26, w16, w24\n ldp q2, q3, [x7]\n add w25, w25, w30\n add w26, w26, w30",
                "and w27, w25, #255\n cmp w25, #0\n ldrh w27, [x9, w27, uxtw #1]\n and w28, w26, #255\n lsr w25, w25, #8\n ldrh w28, [x9, w28, uxtw #1]\n csel w27, w27, wzr, gt",
                "add v2.4s, v2.4s, v24.4s\n cmp w26, #0\n lsr w26, w26, #8\n csel w28, w28, wzr, gt\n lsl x27, x27, x25\n ldp q0, q1, [x8]\n lsl x28, x28, x26\n lsr x1, x27, #9\n lsr x2, x28, #9",
                "ushl v2.4s, v2.4s, v26.4s\n add v0.4s, v0.4s, v25.4s",
                code_word!($kind, "0", "w5", "w3", "w20", "w21", "w1", "x7", "x8", "w13", "w15"),
                "mla v24.4s, v2.4s, v3.4s\n ushl v0.4s, v0.4s, v26.4s",
                code_word!($kind, "1", "w6", "w4", "w22", "w23", "w2", "x9", "x10", "w14", "w16"),
                class!("A", 0), "mla v25.4s, v0.4s, v1.4s\n eor w1, w20, w3\n eor w2, w22, w4\n stp w13, w14, [x0, #{slow}]\n mov w21, w1", class!("A", 1),
                "bfi x21, x2, #32, #32\n ldr x20, [x0, #{row}]\n ldp w23, w24, [x0, #{whole}]", class!("A", 2), "dup v30.2d, x21", class!("B", 0),
                // The frame as a decoder will have it, its error, and the checksum.
                "ldr w22, [x0, #{joint}]\n add w1, w1, w23\n add w2, w2, w24", class!("A", 3), "ldp w25, w26, [x0, #{less}]\n cbz w22, 26f\n sub w2, w2, w1, asr #1\n add w1, w1, w2\n 26:",
                class!("A", 4), "ldr w22, [x0, #{crc}]\n sub w25, w1, w25\n sub w26, w2, w26", class!("B", 1), "add w22, w22, w22, lsl #3\n add w1, w1, w1, lsl #1\n stp w25, w26, [x0, #{error}]", class!("A", 5),
                "add w22, w22, w2\n add w22, w22, w1", class!("B", 2), "str w22, [x0, #{crc}]\n ldr x13, [x0, #{long}]", class!("A", 6), "ldp x14, x15, [x0, #{held}]", class!("B", 3),
                "ldr x16, [x0, #{state}]", class!("A", 7), "cbnz x13, 32f",
                // The held word and the first of these, each after its class's code; the second is held.
                "add x13, x12, x11, lsl #2\n stp x9, x10, [x0, #{held}]", class!("B", 4), "add x13, x13, x16\n add x13, x0, x13, lsl #3", class!("A", 8),
                "ldrb w25, [x13, #{codes} + 2]\n ldrb w21, [x13, #{codes} + 3]", class!("B", 5), "ldrb w22, [x13, #{codes}]\n ldrb w23, [x13, #{codes} + 1]", class!("A", 9),
                "lsl x14, x14, x25\n ldrb w24, [x13, #{codes} + 4]\n lsl x7, x7, x21", class!("B", 6), "orr x14, x14, x22\n orr x7, x7, x23\n add w15, w15, w25\n add w8, w8, w21", class!("A", 10),
                "ldp x25, x21, [x0, #{bits}]\n add w9, w15, w8", class!("B", 7), "str x24, [x0, #{state}]\n cmp w9, #56\n ldr x22, [x0, #{at}]\n b.hi 4f",
                "lsl x7, x7, x15\n orr x14, x14, x7\n 3:\n lsl x14, x14, x21\n add w21, w21, w9\n orr x25, x25, x14", class!("B", 8), "and w23, w21, #56\n str x25, [x22]\n add x22, x22, x21, lsr #3",
                "lsr x25, x25, x23\n and w21, w21, #7", class!("B", 9), "str x22, [x0, #{at}]\n stp x25, x21, [x0, #{bits}]", class!("B", 10),
                "36:",
                groups!(group_learn, $swap, $n),
                "ldr x23, [x0, #{data}]\n ldr x24, [x0, #{data_end}]\n add x20, x20, #{stride}\n add x23, x23, #8\n ldr x25, [x0, #{waiting}]\n str x20, [x0, #{row}]\n str x23, [x0, #{data}]\n cbnz x25, 28f\n cmp x23, x24\n b.lo 20b\n b 28f",
                // Too long for one go: the first by itself.
                "4:\n lsl x14, x14, x21\n add w21, w21, w15\n orr x25, x25, x14\n and w23, w21, #56\n str x25, [x22]\n add x22, x22, x21, lsr #3\n lsr x25, x25, x23\n and w21, w21, #7\n mov x14, x7\n mov w9, w8\n b 3b",
                code_exactly!("0", "w5", "w3", "w20", "w21", "x7", "x8"),
                code_exactly!("1", "w6", "w4", "w22", "w23", "x9", "x10"),
                // A class above 3 takes the place of 3: its lowest value is written there. The next frame's
                // are made anew anyway.
                "30:\n stp x11, x12, [x0, #{class}]\n tbz w11, #2, 33f",
                "ldp w20, w21, [x0, #{classes} + 16]\n ldr w23, [x0, #{classes} + 24]\n sub w22, w5, w20\n udiv w22, w22, w21\n add w24, w22, #2\n sub w22, w22, #1\n madd w23, w22, w21, w23\n str x24, [x0, #{class}]\n str w23, [x0, #{classes} + 24]\n mov w11, #3",
                "33:\n tbz w12, #2, 34f",
                "ldp w20, w21, [x0, #{classes} + 48]\n ldr w23, [x0, #{classes} + 56]\n sub w22, w6, w20\n udiv w22, w22, w21\n add w24, w22, #2\n sub w22, w22, #1\n madd w23, w22, w21, w23\n str x24, [x0, #{class} + 8]\n str w23, [x0, #{classes} + 56]\n mov w12, #3",
                "34:\n mov w22, #2\n str x22, [x0, #{long}]\n b 31b",
                // The words are left for `Put`. The classes are there already where one is above 3.
                "32:\n cmp x13, #2\n b.eq 35f\n stp x11, x12, [x0, #{class}]\n 35:\n stp x7, x9, [x0, #{body}]\n stp x8, x10, [x0, #{len}]\n mov x13, #1\n str x13, [x0, #{waiting}]",
                class!("A", 8), class!("A", 9), class!("A", 10), class!("B", 4), class!("B", 5), class!("B", 6), class!("B", 7), class!("B", 8), class!("B", 9), class!("B", 10), "b 36b",
                "28:\n stp q24, q25, [x0, #{medians}]",
                groups!(group_store, $swap, $n),
                classes = const std::mem::offset_of!(CodeState, classes), medians = const std::mem::offset_of!(CodeState, medians), shifts = const std::mem::offset_of!(CodeState, shifts),
                slow = const std::mem::offset_of!(CodeState, slow), second = const std::mem::offset_of!(CodeState, second), add = const std::mem::offset_of!(CodeState, add), joint = const std::mem::offset_of!(CodeState, joint),
                held = const std::mem::offset_of!(CodeState, held), state = const std::mem::offset_of!(CodeState, state), bits = const std::mem::offset_of!(CodeState, bits),
                at = const std::mem::offset_of!(CodeState, at), bits2 = const std::mem::offset_of!(CodeState, bits2), at2 = const std::mem::offset_of!(CodeState, at2),
                body = const std::mem::offset_of!(CodeState, body), len = const std::mem::offset_of!(CodeState, len), class = const std::mem::offset_of!(CodeState, class), waiting = const std::mem::offset_of!(CodeState, waiting),
                error = const std::mem::offset_of!(CodeState, error), at_weight = const std::mem::offset_of!(CodeState, at_weight), step = const std::mem::offset_of!(CodeState, step), less = const std::mem::offset_of!(CodeState, less),
                whole = const std::mem::offset_of!(CodeState, whole), crc = const std::mem::offset_of!(CodeState, crc), all = const std::mem::offset_of!(CodeState, all),
                data = const std::mem::offset_of!(CodeState, data), data_end = const std::mem::offset_of!(CodeState, data_end), row = const std::mem::offset_of!(CodeState, row), curve = const std::mem::offset_of!(CodeState, curve),
                from = const std::mem::offset_of!(CodeState, from), last_by = const std::mem::offset_of!(CodeState, last_by), older_by = const std::mem::offset_of!(CodeState, older_by),
                other = const std::mem::offset_of!(CodeState, other), most = const std::mem::offset_of!(CodeState, most), delta = const std::mem::offset_of!(CodeState, delta),
                weights = const std::mem::offset_of!(CodeState, weights), last = const std::mem::offset_of!(CodeState, last), older = const std::mem::offset_of!(CodeState, older),
                taken = const std::mem::offset_of!(CodeState, taken), sums = const std::mem::offset_of!(CodeState, sums), push = const std::mem::offset_of!(CodeState, push),
                codes = const std::mem::offset_of!(CodeState, codes), long = const std::mem::offset_of!(CodeState, long), exp = const std::mem::offset_of!(CodeState, exp),
                log = const std::mem::offset_of!(CodeState, log), stride = const 16 * $n + 16,
                in("x0") &mut *s, out("x1") _, out("x2") _, out("x3") _, out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _,
                out("x10") _, out("x11") _, out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _,
                out("x20") _, out("x21") _, out("x22") _, out("x23") _, out("x24") _, out("x25") _, out("x26") _, out("x27") _, out("x28") _, out("x30") _,
                out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _,
                out("v12") _, out("v13") _, out("v14") _, out("v15") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _, out("v22") _, out("v23") _,
                out("v24") _, out("v25") _, out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _, out("v31") _,
                options(nostack),
            )
        };
    }
    macro_rules! each_kind {
        ($n:tt) => {
            match (REST, SWAP) {
                (false, false) => run!($n, alone, keep),
                (false, true) => run!($n, alone, swap),
                (true, false) => run!($n, rest, keep),
                (true, true) => run!($n, rest, swap),
            }
        };
    }
    // SAFETY: the tables are read within their bounds: classes are up to 3, and there are 80 codes for
    // states up to 4. A word is at most 7 and 32 bits, so two of them and what waits move `at` on by 10
    // bytes, and 8 are stored. Delays go back eight rows at most.
    match G {
        1 => each_kind!(1),
        3 => each_kind!(3),
        5 => each_kind!(5),
        8 => each_kind!(8),
        _ => unreachable!("see `each_number`"),
    }
}
impl CodeState {
    fn new([second, bitrate]: [i32; 2], joint: bool) -> Self {
        let (none, row) = (std::ptr::null_mut(), [0; 4 * VECTORS]);
        Self {
            moves: MOVES.map(|m| [[m[0].0, m[1].0, m[2].0, 0], [m[0].1, m[1].1, m[2].1, 0]]),
            classes: [[[0; 2]; 4]; 2],
            medians: [[0; 4]; 2],
            shifts: [-7, -6, -5, 0],
            slow: [0; 2],
            second: second + 1, bitrate, add: 256 - bitrate, joint: joint as u32,
            held: 0, held_len: 0, state: 0, long: 0, bits: 0, used: 0, at: none, bits2: 0, used2: 0, at2: none,
            body: [0; 2], len: [0; 2], class: [0; 2], waiting: 0,
            error: [0; 2], at_weight: [0; 2], step: [0; 2], less: [0; 2], whole: [0; 2], crc: 0, all: 0,
            data: std::ptr::null(), data_end: std::ptr::null(), row: std::ptr::null_mut(), curve: std::ptr::null(),
            from: [0; 2 * VECTORS],
            last_by: row, older_by: row, other: row, most: row, delta: row, weights: row, last: row, older: row, taken: row, sums: row, push: row,
            codes: super::words::CODES,
            exp: HYBRID_TABLES.0,
            log: HYBRID_TABLES.1,
        }
    }
    /// The predictors, and into `rows` what they look back at.
    fn passes<const G: usize>(&mut self, passes: &[Pass], rows: &mut [i32]) {
        // The last column of all stays 0.
        let stride = 4 * G + 4;
        for (k, from) in self.from[..2 * G].iter_mut().enumerate() {
            *from = 16 * G as i64;
            for lane in 2 * k..2 * k + 2 {
                (self.last_by[lane], self.older_by[lane], self.other[lane]) = (0, 0, 0);
                (self.weights[lane], self.delta[lane], self.last[lane], self.older[lane]) = (0, 0, 0, 0);
            }
        }
        rows[..8 * stride].fill(0);
        for (k, p) in passes.iter().enumerate() {
            let term = p.term();
            if (2..=8).contains(&term) {
                self.from[k] = 8 * k as i64 - 4 * (term as usize * stride) as i64;
            }
            for (c, lane) in [2 * k, 2 * k + 1].into_iter().enumerate() {
                // Half of these times the last frame and the one before it.
                (self.last_by[lane], self.older_by[lane]) = match term {
                    17 => (4, -2),
                    18 => (3, -1),
                    2..=8 => (0, 0),
                    // 1, and -3 from the other channel.
                    _ => (2, 0),
                };
                (self.other[lane], self.most[lane]) = if term < 0 { (-1, 1024) } else { (0, i32::MAX) };
                (self.weights[lane], self.delta[lane]) = (p.weights()[c], p.delta());
                let reach = super::wave::reach(term);
                for back in 1..=reach {
                    rows[(8 - back) * stride + lane] = p.sample(c, 0, back);
                }
                self.last[lane] = rows[7 * stride + lane];
                self.older[lane] = rows[6 * stride + lane].wrapping_mul(self.older_by[lane]);
            }
        }
    }
    /// The other way round, after some frames, the last of which are at the beginning of `rows`.
    fn give_passes<const G: usize>(&self, passes: &mut [Pass], rows: &[i32], frames: usize) {
        for (k, p) in passes.iter_mut().enumerate() {
            for c in 0..2 {
                p.set_weight(c, self.weights[2 * k + c]);
                for back in 1..=super::wave::reach(p.term()) {
                    p.set_sample(c, frames, back, rows[(8 - back) * (4 * G + 4) + 2 * k + c]);
                }
            }
            p.rotate(frames);
        }
    }
    /// Goes on with the coding from where `s` is. False where that is nothing for here.
    fn take(&mut self, s: &mut super::hybrid::Sender) -> bool {
        if s.zeros != 0 || s.coder.medians[0][0] | s.coder.medians[1][0] < 4 {
            return false;
        }
        for (c, &m) in s.coder.medians.iter().enumerate() {
            let [a, b, d] = m.map(|m| (m >> 4) + 1);
            self.medians[c] = [m[0], m[1], m[2], 0];
            self.classes[c] = [[0, a], [a, b], [a.wrapping_add(b), d], [a.wrapping_add(b).wrapping_add(d), d]];
        }
        self.slow = s.coder.rate.usual_parts().1;
        self.take_put(s);
        (self.bits2, self.used2, self.at2) = (s.rest.bits, s.rest.used as u64, s.rest.bytes[s.rest.at..].as_mut_ptr());
        true
    }
    fn take_put(&mut self, s: &mut super::hybrid::Sender) {
        (self.held, self.held_len) = (s.put.body as u64, s.put.len as u64);
        self.state = if s.put.unary == 0 { 0 } else { 16 + 8 * s.put.ones as u64 };
        self.long = (s.put.ones > 6) as u64;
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
        self.waiting = 0;
        self.give_put(s);
        for c in 0..2 {
            s.put.push(self.class[c] as u32, self.body[c] as u32, self.len[c] as u32, &mut s.out, &mut s.bytes);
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
    /// The other way round than `take`, after `save`.
    fn give(&self, s: &mut super::hybrid::Sender) {
        s.coder.medians = self.medians.map(|[a, b, c, _]| [a, b, c]);
        s.coder.rate.set_usual(self.slow, 0);
        self.give_put(s);
        (s.rest.bits, s.rest.used) = (self.bits2, self.used2 as u32);
    }
}

/// `encode_any` for two channels, with `frames_with` where it can be.
pub(super) fn encode_two<const G: usize, const REST: bool>(task: super::hybrid::Task) -> super::hybrid::Encoded {
    if task.passes.iter().any(|p| p.term() < 0) {
        encode_with::<G, REST, true>(task)
    } else {
        encode_with::<G, REST, false>(task)
    }
}
fn encode_with<const G: usize, const REST: bool, const SWAP: bool>(task: super::hybrid::Task) -> super::hybrid::Encoded {
    use super::hybrid::{encode_part, Done, Encoded, Sender, Task};
    /// How many frames `encode_part` does when it has to: more while that goes on.
    const SLOW: [usize; 2] = [32, 1024];
    let Task { passes, coder, shape, weights, data, joint, exact } = task;
    assert!(passes.len() <= 2 * G && G <= VECTORS && weights.is_none_or(|w| w.len() >= data.len()));
    let mut sender = Sender::new(coder.clone(), exact);
    let mut done = Done::default();
    let mut code = CodeState::new(sender.coder.rate.usual_parts().0, joint);
    let stride = 4 * G + 4;
    let mut rows = [0i32; (4 * VECTORS + 4) * (ROWS + 8)];
    let (mut at, mut slow) = (0, SLOW[0]);
    while at < data.len() {
        if !code.take(&mut sender) {
            let end = data.len().min(at + slow);
            slow = SLOW[1].min(2 * slow);
            // SAFETY: every 64-bit ARM processor has NEON.
            unsafe { encode_part::<Neon, 2, G>(passes, &mut sender, shape, weights.map(|w| &w[at..end]), &data[at..end], joint, &mut done) };
            at = end;
            continue;
        }
        slow = SLOW[0];
        // As far as it goes in one stretch.
        let start = at;
        code.passes::<G>(passes, &mut rows);
        (code.error, code.at_weight, code.step) = (shape.error, shape.at, shape.delta);
        (code.crc, code.all) = (done.crc, done.most);
        loop {
            let end = data.len().min(at + ROWS);
            let range = data[at..end].as_ptr_range();
            (code.data, code.data_end) = (range.start, range.end);
            code.curve = weights.map_or(std::ptr::null(), |w| w[at..end].as_ptr());
            code.row = rows[8 * stride..].as_mut_ptr();
            loop {
                // SAFETY: there are as many rows as frames, eight before them, and the bytes of two parts of
                // `hybrid::PART` frames.
                unsafe { frames_with::<G, REST, SWAP>(&mut code) };
                if code.waiting == 0 {
                    break;
                }
                code.write(&mut sender);
                if code.data == code.data_end {
                    break;
                }
            }
            let went = (code.data as usize - range.start as usize) / size_of::<[i32; 2]>();
            at += went;
            // The last eight rows to the front.
            rows.copy_within(went * stride..(went + 8) * stride, 0);
            code.save(&mut sender);
            if at < end || at == data.len() {
                break;
            }
        }
        code.give_passes::<G>(passes, &rows, at - start);
        code.give(&mut sender);
        (shape.error, shape.at) = (code.error, code.at_weight);
        done = Done { crc: code.crc, most: code.all };
    }
    sender.end();
    *coder = sender.coder;
    Encoded { words: sender.out.finish(), crc: done.crc, most: done.most }
}

/// `Entropy::write` for two channels, whose classes and medians are worked out together.
pub(super) fn write_two(e: &mut Entropy, frames: &[[i32; 2]]) -> Vec<u8> {
    e.write::<2, Both>(frames)
}
/// Each of the three medians, both channels'.
#[derive(Clone, Copy)]
struct Both([uint32x2_t; 3]);
impl Medians for Both {
    #[inline(always)]
    fn new([l, r]: [[u32; 3]; 2]) -> Self {
        // SAFETY: every processor has these vectors.
        Self(unsafe { [vcreate_u32(two(l[0], r[0])), vcreate_u32(two(l[1], r[1])), vcreate_u32(two(l[2], r[2]))] })
    }
    #[inline(always)]
    fn get(self) -> [[u32; 3]; 2] {
        let [a, b, c] = self.0;
        // SAFETY: as above.
        let (a, b, c) = unsafe { (vget_lane_u64::<0>(vreinterpret_u64_u32(a)), vget_lane_u64::<0>(vreinterpret_u64_u32(b)), vget_lane_u64::<0>(vreinterpret_u64_u32(c))) };
        [[a as u32, b as u32, c as u32], [(a >> 32) as u32, (b >> 32) as u32, (c >> 32) as u32]]
    }
    #[inline(always)]
    fn write(&mut self, frames: &[[i32; 2]], p: &mut Put, bytes: &mut [u8]) -> usize {
        write_frames(self, frames, p, bytes)
    }
}
fn two(l: u32, r: u32) -> u64 {
    l as u64 | (r as u64) << 32
}

static CODES: [[u8; 8]; 80] = super::words::CODES;

/// `Medians::write` for two channels. A frame's classes, medians, values and lengths are worked out
/// in vectors of two, which small cores do two of at a time. Meanwhile the frame before it is
/// written, the word held back and the first of its two in one go, with one of its instructions
/// after every two of the others.
fn write_frames(medians: &mut Both, frames: &[[i32; 2]], p: &mut Put, bytes: &mut [u8]) -> usize {
    macro_rules! prepare {
        ($with:ident $($more:tt)*) => {
            $with!([
                "ldr {x:d}, [{frame}], #8"
                "mov {s0:v}.8b, {m0:v}.8b"
                "ushr {a:v}.2s, {m0:v}.2s, #4"
                "ushr {b:v}.2s, {m1:v}.2s, #4"
                "mov {s1:v}.8b, {m1:v}.8b"
                "cmlt {sign:v}.2s, {x:v}.2s, #0"
                "ushr {c:v}.2s, {m2:v}.2s, #4"
                "mov {s2:v}.8b, {m2:v}.8b"
                "mvn {a:v}.8b, {a:v}.8b"
                "mvn {b:v}.8b, {b:v}.8b"
                "eor {x:v}.8b, {x:v}.8b, {sign:v}.8b"
                "mvn {c:v}.8b, {c:v}.8b"
                // {x}, {o1} to {o3}: the samples less each class's lowest value
                "add {o1:v}.2s, {x:v}.2s, {a:v}.2s"
                "cmhi {z:v}.2s, {few:v}.2s, {m0:v}.2s"
                "add {t0:v}.2s, {m0:v}.2s, {k0:v}.2s"
                "add {o2:v}.2s, {o1:v}.2s, {b:v}.2s"
                "cmge {r1:v}.2s, {o1:v}.2s, #0"
                "add {t1:v}.2s, {m1:v}.2s, {k1:v}.2s"
                "add {o3:v}.2s, {o2:v}.2s, {c:v}.2s"
                "cmge {r2:v}.2s, {o2:v}.2s, #0"
                "add {t2:v}.2s, {m2:v}.2s, {k2:v}.2s"
                "umin {x:v}.2s, {x:v}.2s, {o1:v}.2s"
                "cmge {r3:v}.2s, {o3:v}.2s, #0"
                "umin {o2:v}.2s, {o2:v}.2s, {o3:v}.2s"
                "bit {a:v}.8b, {b:v}.8b, {r1:v}.8b"
                "add {n:v}.2s, {r1:v}.2s, {r2:v}.2s"
                "sub {t0:v}.2s, {t0:v}.2s, {r1:v}.2s"
                "umin {x:v}.2s, {x:v}.2s, {o2:v}.2s"
                "bit {a:v}.8b, {c:v}.8b, {r2:v}.8b"
                "sub {t1:v}.2s, {t1:v}.2s, {r2:v}.2s"
                "sub {t2:v}.2s, {t2:v}.2s, {r3:v}.2s"
                "sub {t0:v}.2s, {t0:v}.2s, {r1:v}.2s"
                "add {n:v}.2s, {n:v}.2s, {r3:v}.2s"
                "mvn {b:v}.8b, {a:v}.8b"
                "sub {t1:v}.2s, {t1:v}.2s, {r2:v}.2s"
                "sub {t2:v}.2s, {t2:v}.2s, {r3:v}.2s"
                // {x}: each sample's part of its class, {b}: the class's highest, {a}: its opposite
                "uminp {z:v}.2s, {z:v}.2s, {z:v}.2s"
                "cmhi {c:v}.2s, {x:v}.2s, {b:v}.2s"
                "orr {b:v}.8b, {b:v}.8b, {one:v}.8b"
                "and {o1:v}.8b, {r1:v}.8b, {seven:v}.8b"
                "and {o2:v}.8b, {r2:v}.8b, {seven:v}.8b"
                "clz {b:v}.2s, {b:v}.2s"
                "and {o3:v}.8b, {r3:v}.8b, {seven:v}.8b"
                "orr {z:v}.8b, {z:v}.8b, {c:v}.8b"
                "sub {o1:v}.2s, {o1:v}.2s, {two:v}.2s"
                "sub {o2:v}.2s, {o2:v}.2s, {two:v}.2s"
                "sub {b:v}.2s, {top:v}.2s, {b:v}.2s"
                "sub {o3:v}.2s, {o3:v}.2s, {two:v}.2s"
                "ushr {t0:v}.2s, {t0:v}.2s, #7"
                "and {o2:v}.8b, {o2:v}.8b, {r1:v}.8b"
                "ushl {c:v}.2s, {one:v}.2s, {b:v}.2s"
                "and {o3:v}.8b, {o3:v}.8b, {r2:v}.8b"
                "ushr {t1:v}.2s, {t1:v}.2s, #6"
                "mla {m0:v}.2s, {t0:v}.2s, {o1:v}.2s"
                "add {t0:v}.2s, {c:v}.2s, {c:v}.2s"
                "ushr {t2:v}.2s, {t2:v}.2s, #5"
                "mla {m1:v}.2s, {t1:v}.2s, {o2:v}.2s"
                // {a}: how many values are a bit shorter, {c}: the highest bit of the longest of those
                "add {a:v}.2s, {a:v}.2s, {t0:v}.2s"
                "mla {m2:v}.2s, {t2:v}.2s, {o3:v}.2s"
                "add {t1:v}.2s, {a:v}.2s, {x:v}.2s"
                "cmhs {t0:v}.2s, {x:v}.2s, {a:v}.2s"
                "ushr {sign:v}.2s, {sign:v}.2s, #31"
                // the others' lowest bit goes last, and the sign above it all
                "cmtst {t2:v}.2s, {t1:v}.2s, {one:v}.2s"
                "ushr {t1:v}.2s, {t1:v}.2s, #1"
                "sub {b:v}.2s, {b:v}.2s, {t0:v}.2s"
                "and {t2:v}.8b, {t2:v}.8b, {c:v}.8b"
                "ushl {sign:v}.2s, {sign:v}.2s, {b:v}.2s"
                "orr {t1:v}.8b, {t1:v}.8b, {t2:v}.8b"
                "add {b:v}.2s, {b:v}.2s, {one:v}.2s"
                "bit {x:v}.8b, {t1:v}.8b, {t0:v}.8b"
                "orr {x:v}.8b, {x:v}.8b, {sign:v}.8b"
            ] $($more)*)
        };
    }
    /// Leaves where a run of zeros could begin (which needs both first medians under 2, but the
    /// first sample can take 2 off its own before the second's turn) or a class is above 3.
    macro_rules! check {
        () => {
            straight!([
                "fmov {t}, {z:d}"
                "cbnz {t}, 5f"
                "fmov {classes}, {n:d}"
                "fmov {new_body}, {x:d}"
                "fmov {new_len}, {b:d}"
            ])
        };
    }
    macro_rules! append {
        ($with:ident $($before:tt)*) => {
            $with!($($before)* [
                // {classes}: both, below zero. {at_codes}: the codes for the state and these
                "asr {t}, {classes}, #32"
                "add {t:w}, {t:w}, {classes:w}, lsl #2"
                "sub {at_codes}, {state}, {t:w}, sxtw #3"
                "ldrb {la:w}, [{at_codes}, #2]"
                "mov {second:w}, {new_body:w}"
                "ldrb {lb:w}, [{at_codes}, #3]"
                "lsl {first}, {body}, {la}"
                "ldrb {pa:w}, [{at_codes}]"
                "add {la:w}, {la:w}, {len:w}"
                "ldrb {pb:w}, [{at_codes}, #1]"
                "lsl {second}, {second}, {lb}"
                "ldrb {state:w}, [{at_codes}, #4]"
                "orr {first}, {first}, {pa}"
                "add {lb:w}, {lb:w}, {new_len:w}"
                "orr {second}, {second}, {pb}"
                "add {state}, {codes}, {state}, lsl #3"
                "add {t:w}, {la:w}, {lb:w}"
                "lsr {body}, {new_body}, #32"
                "lsr {len}, {new_len}, #32"
                "cmp {t:w}, #{most}"
                "b.hi 7f\n 8:"
                "lsl {second}, {second}, {la}"
                "orr {first}, {first}, {second}"
                "lsl {first}, {first}, {used}"
                "add {used:w}, {used:w}, {t:w}"
                "orr {bits}, {bits}, {first}"
                "and {t:w}, {used:w}, #56"
                "str {bits}, [{at}]"
                "add {at}, {at}, {used}, lsr #3"
                "lsr {bits}, {bits}, {t}"
                "and {used:w}, {used:w}, #7"
            ])
        };
    }
    /// Two words too long for one go, one after the other.
    macro_rules! long {
        () => {
            straight!([
                "7:"
                "lsl {first}, {first}, {used}"
                "add {used:w}, {used:w}, {la:w}"
                "orr {bits}, {bits}, {first}"
                "and {t:w}, {used:w}, #56"
                "str {bits}, [{at}]"
                "add {at}, {at}, {used}, lsr #3"
                "lsr {bits}, {bits}, {t}"
                "and {used:w}, {used:w}, #7"
                "mov {first}, {second}"
                "mov {second}, xzr"
                "mov {t:w}, {lb:w}"
                "b 8b"
            ])
        };
    }
    macro_rules! weave_append {
        ($prepare:tt) => { append!(woven_two $prepare) };
    }
    if frames.is_empty() || p.ones > 6 {
        return 0;
    }
    assert!(bytes.len() - p.at >= 14 * frames.len() + 8 && p.used < 8);
    let mut left = frames.len();
    let state = if p.unary == 0 { 0 } else { 1 + p.ones as usize / 2 };
    let codes = CODES.as_ptr().cast::<u8>();
    let mut state_codes = CODES[16 * state..].as_ptr().cast::<u8>();
    let mut at = bytes[p.at..].as_mut_ptr();
    let (mut used, mut body, mut len) = (p.used as u64, p.body as u64, p.len as u64);
    // SAFETY: reads the frames there are and a row of `CODES`, as no class above 3 gets to it. A word
    // is at most 40 bits, and a frame's writing moves `at` on by at most 14 bytes and stores 8.
    unsafe {
        asm!(
            prepare!(straight),
            check!(),
            ".p2align 4",
            "2:",
            "subs {left}, {left}, #1",
            "b.eq 4f",
            prepare!(weave_append),
            check!(),
            "b 2b",
            long!(),
            "4:",
            append!(straight),
            "b 6f",
            long!(),
            "5:",
            "mov {m0:v}.8b, {s0:v}.8b",
            "mov {m1:v}.8b, {s1:v}.8b",
            "mov {m2:v}.8b, {s2:v}.8b",
            "6:",
            m0 = inout(vreg) medians.0[0],
            m1 = inout(vreg) medians.0[1],
            m2 = inout(vreg) medians.0[2],
            few = in(vreg) vcreate_u32(two(4, 2)),
            one = in(vreg) vdup_n_u32(1),
            two = in(vreg) vdup_n_u32(2),
            seven = in(vreg) vdup_n_u32(7),
            top = in(vreg) vdup_n_u32(31),
            k0 = in(vreg) vdup_n_u32(126),
            k1 = in(vreg) vdup_n_u32(62),
            k2 = in(vreg) vdup_n_u32(30),
            s0 = out(vreg) _,
            s1 = out(vreg) _,
            s2 = out(vreg) _,
            a = out(vreg) _,
            b = out(vreg) _,
            c = out(vreg) _,
            x = out(vreg) _,
            sign = out(vreg) _,
            o1 = out(vreg) _,
            o2 = out(vreg) _,
            o3 = out(vreg) _,
            z = out(vreg) _,
            r1 = out(vreg) _,
            r2 = out(vreg) _,
            r3 = out(vreg) _,
            t0 = out(vreg) _,
            t1 = out(vreg) _,
            t2 = out(vreg) _,
            n = out(vreg) _,
            most = const MOST,
            left = inout(reg) left,
            frame = inout(reg) frames.as_ptr() => _,
            codes = in(reg) codes,
            state = inout(reg) state_codes,
            at = inout(reg) at,
            bits = inout(reg) p.bits,
            used = inout(reg) used,
            body = inout(reg) body,
            len = inout(reg) len,
            t = out(reg) _,
            classes = out(reg) _,
            new_body = out(reg) _,
            new_len = out(reg) _,
            at_codes = out(reg) _,
            first = out(reg) _,
            second = out(reg) _,
            la = out(reg) _,
            lb = out(reg) _,
            pa = out(reg) _,
            pb = out(reg) _,
            options(nostack),
        );
    }
    let state = (state_codes as usize - codes as usize) / 128;
    p.at = at as usize - bytes.as_ptr() as usize;
    p.used = used as u32;
    p.unary = (state != 0) as u32;
    p.ones = state.saturating_sub(1) as u32 * 2;
    (p.body, p.len) = (body as u32, len as u32);
    frames.len() - left
}

#[cfg(test)]
mod tests {
    #[test]
    fn words_as_the_loop_writes_them() {
        super::super::words::tests::same_words(super::write_two);
    }
}
