//! NEON for both kinds of ARM: the intrinsics of 64 bits, and in 32 bits those with the same names and
//! others in the place of those it hasn't.
//!
//! In 32 bits they aren't stable yet: `RUSTC_BOOTSTRAP=barfoo` lets the compiler take them.

#[cfg(target_arch = "aarch64")]
pub(crate) use std::arch::aarch64::*;
#[cfg(target_arch = "arm")]
pub(crate) use arm::*;

/// What 64-bit ARM does in one instruction takes one or two here. Multiplying and adding rounds twice, as
/// the plain code does: the instruction that doesn't isn't on every CPU, and would have to be asked for.
#[cfg(target_arch = "arm")]
#[allow(dead_code)]
#[rustfmt::skip]
mod arm {
    pub(crate) use std::arch::arm::*;

    macro_rules! also {
        ($($name:ident $(<$n:ident>)? ($($arg:ident: $type:ty),*) -> $result:ty = $body:expr;)*) => {
            $(#[inline(always)] pub(crate) unsafe fn $name $(<const $n: i32>)? ($($arg: $type),*) -> $result { $body })*
        };
    }
    // The compiler takes these apart, multiplies one number after the other in the general registers, and
    // brings each back: several times slower. So they are assembly, one instruction each.
    macro_rules! multiply {
        ($($name:ident $code:literal ($a:ty) -> $wide:ty;)*) => {
            $(#[inline(always)] pub(crate) unsafe fn $name(a: $a, b: $a) -> $wide {
                let r;
                std::arch::asm!(concat!($code, " {r}, {a}, {b}"), r = lateout(qreg) r, a = in(dreg) a, b = in(dreg) b, options(pure, nomem, nostack, preserves_flags));
                r
            })*
        };
    }
    macro_rules! multiply_add {
        ($($name:ident $code:literal ($a:ty) -> $wide:ty;)*) => {
            $(#[inline(always)] pub(crate) unsafe fn $name(sum: $wide, a: $a, b: $a) -> $wide {
                let mut r = sum;
                std::arch::asm!(concat!($code, " {r}, {a}, {b}"), r = inout(qreg) r, a = in(dreg) a, b = in(dreg) b, options(pure, nomem, nostack, preserves_flags));
                r
            })*
        };
    }
    multiply! {
        vmull_s32 "vmull.s32" (int32x2_t) -> int64x2_t;
        vmull_u32 "vmull.u32" (uint32x2_t) -> uint64x2_t;
    }
    multiply_add! {
        vmlal_s32 "vmlal.s32" (int32x2_t) -> int64x2_t;
        vmlal_u32 "vmlal.u32" (uint32x2_t) -> uint64x2_t;
    }
    /// By number `N` of `b`.
    #[inline(always)]
    pub(crate) unsafe fn vmlal_laneq_s32<const N: i32>(sum: int64x2_t, a: int32x2_t, b: int32x4_t) -> int64x2_t {
        let (mut r, half) = (sum, if N < 2 { vget_low_s32(b) } else { vget_high_s32(b) });
        // Only the lower registers have numbers.
        std::arch::asm!("vmlal.s32 {r}, {a}, {b}[{n}]", r = inout(qreg) r, a = in(dreg) a, b = in(dreg_low16) half, n = const N % 2, options(pure, nomem, nostack, preserves_flags));
        r
    }

    also! {
        vmull_n_s32(a: int32x2_t, b: i32) -> int64x2_t = vmull_s32(a, vdup_n_s32(b));
        vmlal_n_s32(sum: int64x2_t, a: int32x2_t, b: i32) -> int64x2_t = vmlal_s32(sum, a, vdup_n_s32(b));
        vfmaq_f32(sum: float32x4_t, a: float32x4_t, b: float32x4_t) -> float32x4_t = vaddq_f32(sum, vmulq_f32(a, b));
        vfmaq_n_f32(sum: float32x4_t, a: float32x4_t, b: f32) -> float32x4_t = vaddq_f32(sum, vmulq_n_f32(a, b));
        vaddvq_f32(a: float32x4_t) -> f32 = { let s = vadd_f32(vget_low_f32(a), vget_high_f32(a)); vget_lane_f32::<0>(vpadd_f32(s, s)) };
        vmaxvq_s32(a: int32x4_t) -> i32 = { let m = vpmax_s32(vget_low_s32(a), vget_high_s32(a)); vget_lane_s32::<0>(vpmax_s32(m, m)) };
        vmaxvq_u32(a: uint32x4_t) -> u32 = { let m = vpmax_u32(vget_low_u32(a), vget_high_u32(a)); vget_lane_u32::<0>(vpmax_u32(m, m)) };
        // Rounded towards 0, and one less where that is above.
        vrndmq_f32(a: float32x4_t) -> float32x4_t = {
            let whole = vcvtq_f32_s32(vcvtq_s32_f32(a));
            vsubq_f32(whole, vreinterpretq_f32_u32(vandq_u32(vcgtq_f32(whole, a), vreinterpretq_u32_f32(vdupq_n_f32(1.0)))))
        };
        vmull_high_s32(a: int32x4_t, b: int32x4_t) -> int64x2_t = vmull_s32(vget_high_s32(a), vget_high_s32(b));
        vmull_high_n_s32(a: int32x4_t, b: i32) -> int64x2_t = vmull_n_s32(vget_high_s32(a), b);
        vmlal_high_s32(sum: int64x2_t, a: int32x4_t, b: int32x4_t) -> int64x2_t = vmlal_s32(sum, vget_high_s32(a), vget_high_s32(b));
        vmlal_high_n_s32(sum: int64x2_t, a: int32x4_t, b: i32) -> int64x2_t = vmlal_n_s32(sum, vget_high_s32(a), b);
        vmlal_high_laneq_s32<N>(sum: int64x2_t, a: int32x4_t, b: int32x4_t) -> int64x2_t = vmlal_laneq_s32::<N>(sum, vget_high_s32(a), b);
        vqmovn_high_s64(low: int32x2_t, a: int64x2_t) -> int32x4_t = vcombine_s32(low, vqmovn_s64(a));
        vshrn_high_n_s64<N>(low: int32x2_t, a: int64x2_t) -> int32x4_t = vcombine_s32(low, vshrn_n_s64::<N>(a));
        vrshrn_high_n_s64<N>(low: int32x2_t, a: int64x2_t) -> int32x4_t = vcombine_s32(low, vrshrn_n_s64::<N>(a));
        vshll_high_n_s32<N>(a: int32x4_t) -> int64x2_t = vshll_n_s32::<N>(vget_high_s32(a));
        vtrn1q_s32(a: int32x4_t, b: int32x4_t) -> int32x4_t = vtrnq_s32(a, b).0;
        vtrn2q_s32(a: int32x4_t, b: int32x4_t) -> int32x4_t = vtrnq_s32(a, b).1;
        vzip1q_s32(a: int32x4_t, b: int32x4_t) -> int32x4_t = vzipq_s32(a, b).0;
        vzip2q_s32(a: int32x4_t, b: int32x4_t) -> int32x4_t = vzipq_s32(a, b).1;
        vuzp1q_s32(a: int32x4_t, b: int32x4_t) -> int32x4_t = vuzpq_s32(a, b).0;
        vuzp2q_s32(a: int32x4_t, b: int32x4_t) -> int32x4_t = vuzpq_s32(a, b).1;
        vtrn1q_s64(a: int64x2_t, b: int64x2_t) -> int64x2_t = vcombine_s64(vget_low_s64(a), vget_low_s64(b));
        vtrn2q_s64(a: int64x2_t, b: int64x2_t) -> int64x2_t = vcombine_s64(vget_high_s64(a), vget_high_s64(b));
        vzip1q_s64(a: int64x2_t, b: int64x2_t) -> int64x2_t = vtrn1q_s64(a, b);
        vzip2q_s64(a: int64x2_t, b: int64x2_t) -> int64x2_t = vtrn2q_s64(a, b);
    }
}
