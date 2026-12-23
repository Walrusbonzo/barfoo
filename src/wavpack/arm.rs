//! `wave`'s vectors for ARM's 64-bit processors, all of which have NEON.
use super::{
    predict::Pass,
    wave::{self, Vector},
};
use std::arch::aarch64::*;

#[derive(Clone, Copy)]
struct Neon(int32x4_t);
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
    #[inline(always)]
    unsafe fn apply(self, w: Self) -> Self {
        let low = vmulq_s32(vandq_s32(self.0, vdupq_n_s32(1023)), w.0);
        Self(vmlaq_s32(vrshrq_n_s32::<10>(low), vshrq_n_s32::<10>(self.0), w.0))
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
        let table = |f: fn((u8, i8)) -> u8, at| vreinterpretq_u32_u8(vqtbl1q_u8(vld1q_u8(wave::CURVE.map(f).as_ptr()), at));
        let x = vreinterpretq_u32_s32(vabsq_s32(self.0));
        let x = vsraq_n_u32::<9>(x, x);
        // Without the bits that could make the conversion round up.
        let x = vbicq_u32(x, vshrq_n_u32::<24>(x));
        let x = vshrq_n_u32::<15>(vreinterpretq_u32_f32(vcvtq_f32_u32(x)));
        // Bytes past the table's end give 0.
        let part = vandq_u32(vshrq_n_u32::<4>(x), vdupq_n_u32(15));
        let part = vreinterpretq_u8_u32(vorrq_u32(part, vdupq_n_u32(0xffffff00)));
        let a = vreinterpretq_s32_u32(table(|c| c.0, part));
        let b = vshrq_n_s32::<24>(vreinterpretq_s32_u32(vshlq_n_u32::<24>(table(|c| c.1 as u8, part))));
        let f = vreinterpretq_s32_u32(vandq_u32(x, vdupq_n_u32(15)));
        let more = vshrq_n_s32::<8>(vmlaq_s32(vmulq_n_s32(a, 25), b, f));
        let x = vaddq_s32(vsubq_s32(vreinterpretq_s32_u32(x), vdupq_n_s32(126 << 8)), more);
        Self(vmaxq_s32(x, vdupq_n_s32(0)))
    }
}

/// # Safety
/// As for `wave::run`.
pub(super) unsafe fn passes<const ENCODE: bool>(passes: &mut [Pass], frames: &mut [[i32; 2]], n: usize) {
    wave::all::<Neon, ENCODE>(passes, frames, n, std::ptr::null_mut())
}

/// # Safety
/// As for `wave::fan`.
pub(super) unsafe fn fan<const COST: bool, const SUM: bool>(passes: &mut [Pass], frames: &[[i32; 2]], n: usize, limit: u32) -> wave::Fan {
    wave::fans::<Neon, COST, SUM>(passes, frames, n, limit)
}
