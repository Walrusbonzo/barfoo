//! `wave`'s vectors for ARM's 64-bit processors with the rounding multiply-add of ARMv8.1, which
//! does in one instruction what a prediction's weighting is. Those without take the loops of
//! `predict`: the longer way round, with vectors, is slower than those (Cortex-A76).
//!
//! It holds for predictions of up to 26 bits and weights of up to 15. An instruction whose result
//! doesn't fit sets the processor's saturation flag; then the work is done again by the loops.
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
/// A sample can't start before the last one's length is known, so what counts is how long that
/// takes: from the bits to the class (w10), its shape (x16) and the shifts of the bits (x12). The
/// medians and what is worked out from them have until the channel's next sample.
macro_rules! word {
    ($c:literal, $m:literal, $first:literal, $out:literal) => {
        concat!(
            // Refill: x12 the bits, w13 how many count, x14 the next byte.
            "ldr x8, [x14]\n eor w9, w13, #63\n lsl x8, x8, x13\n add x14, x14, x9, lsr #3\n orr x12, x12, x8\n orr w13, w13, #56\n",
            // Unary code, unless the last sample said this one has none (w15 is 0, else -1). Not
            // here if it is long, or if both first medians are near the bottom: then zeros may
            // come as runs.
            "mvn x8, x12\n add w7, w20, w21\n rbit x8, x8\n clz x8, x8\n and w8, w8, w15\n",
            "cmp w7, #2\n ccmp w8, #15, #2, ne\n b.hi ", $out, "f\n",
            "sub w9, w8, w15\n lsr w10, w8, #1\n lsr x12, x12, x9\n add w10, w10, w11\n sub w13, w13, w9\n",
            "and w11, w8, #1\n mvn w15, w15\n sub w15, w15, w11\n",
            // The class's shape and lowest value.
            "ldp x16, x17, [x0, #{chan} + ", $c, "*{size}]\n ldr x9, [x0, #{chan} + ", $c, "*{size} + 16]\n",
            "cmp w10, #1\n csel x16, x17, x16, hs\n csel x16, x9, x16, hi\n",
            "cmp w10, #3\n csel w8, w10, w4, lo\n add x9, x0, #{chan} + ", $c, "*{size} + {low}\n sub w10, w10, w8\n",
            "add x7, x0, x8, lsl #5\n ldr w9, [x9, x8, lsl #2]\n ldr w17, [x0, #{chan} + ", $c, "*{size} + {width} + 8]\n",
            "ldp q2, q3, [x7]\n madd w10, w10, w17, w9\n",
            // The value: n - 1 bits (w8), and one more when that isn't enough (w9 not negative).
            "lsl x8, x23, x16\n lsr x9, x16, #32\n bic w8, w12, w8\n add v2.4s, v2.4s, ", $m, ".4s\n lsr x12, x12, x16\n",
            "sub w13, w13, w16\n adds w9, w9, w8\n and w7, w12, #1\n ushl v2.4s, v2.4s, v27.4s\n add w7, w7, w8\n lsr x17, x12, #1\n",
            "add w7, w7, w9\n csel x12, x17, x12, pl\n csel w7, w7, w8, pl\n cinc w9, w22, pl\n",
            // Move the medians, and work out the classes for the next time.
            "mla ", $m, ".4s, v2.4s, v3.4s\n",
            // The sign.
            "sbfx w8, w12, #0, #1\n sub w13, w13, w9\n add w10, w10, w7\n lsr x12, x12, #1\n eor w10, w10, w8\n str w10, [x1, #4*", $c, "]\n",
            "ushr v2.4s, ", $m, ".4s, #4\n add v3.4s, v2.4s, v28.4s\n orr v5.16b, v2.16b, v28.16b\n",
            "ext v4.16b, v31.16b, v3.16b, #12\n clz v5.4s, v5.4s\n fmov ", $first, ", s3\n",
            "ext v6.16b, v31.16b, v4.16b, #12\n sub v5.4s, v30.4s, v5.4s\n ext v7.16b, v31.16b, v4.16b, #8\n",
            "add v4.4s, v4.4s, v6.4s\n ushl v6.4s, v29.4s, v5.4s\n add v4.4s, v4.4s, v7.4s\n sub v6.4s, v3.4s, v6.4s\n",
            "stp q4, q3, [x0, #{chan} + ", $c, "*{size} + {low}]\n",
            "zip1 v7.4s, v5.4s, v6.4s\n zip2 v5.4s, v5.4s, v6.4s\n stp q7, q5, [x0, #{chan} + ", $c, "*{size}]\n",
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
