//! `vector::read` in assembly for x86-64: with AVX2, and with AVX-512. That one still has eight lanes,
//! but with 32 registers all that it works on stays in them, and masks do most of the choosing.

use super::super::vector::L;
use super::super::lanes::{Work, STRIDE};
use std::arch::asm;

const SLOTS: usize = STRIDE * L;
const _: () = {
    use std::mem::offset_of;
    assert!(SLOTS == 8704 && offset_of!(Work, slots) == 8704 && offset_of!(Work, left) == 8736 && offset_of!(Work, coming) == 8768);
    assert!(offset_of!(Work, next) == 8800 && offset_of!(Work, end) == 8864 && offset_of!(Work, coder) == 8928);
    assert!(offset_of!(Work, filters) == 9024 && offset_of!(Work, down) == 9536 && offset_of!(Work, more) == 9568 && offset_of!(Work, one) == 9600);
    assert!(offset_of!(Work, half) == 9632 && offset_of!(Work, last) == 9664 && offset_of!(Work, sign) == 9696 && offset_of!(Work, four) == 9728);
    assert!(offset_of!(Work, begun) == 9760 && offset_of!(Work, up) == 9824);
};

/// A bit of one channel in every lane. `$f1` to `$value` are its filters, `$byte` its byte so far.
macro_rules! step {
    ($f1:literal $f2:literal $f3:literal $f4:literal $f5:literal $slope:literal $factor:literal $value:literal $byte:literal,
     $start:literal $cold:literal $back:literal, $($fade:literal)*) => {
        concat!(
            "vmovdqa [{w} + 8704], ", $value, "\n",
            "movzx {a:e}, byte ptr [{w} + 8705]\n",
            "movzx {b:e}, byte ptr [{w} + 8709]\n",
            "movzx {c:e}, byte ptr [{w} + 8713]\n",
            "movzx {d:e}, byte ptr [{w} + 8717]\n",
            "movzx {e:e}, byte ptr [{w} + 8721]\n",
            "movzx {f:e}, byte ptr [{w} + 8725]\n",
            "movzx {g:e}, byte ptr [{w} + 8729]\n",
            "movzx {h:e}, byte ptr [{w} + 8733]\n",
            // Meanwhile what of the filters doesn't wait for the bit: where the slope makes a
            // difference to the sign.
            "vpslld ymm30, ", $slope, ", 3\n",
            "vpaddd ymm31, ", $value, ", ymm30\n",
            "vpsubd ymm30, ", $value, ", ymm30\n",
            "vpxord ymm30, ymm30, ymm31\n",
            "vpsrad ymm31, ymm31, 31\n",
            "vpsrad ymm30, ymm30, 31\n",
            "vmovd xmm26, [{w} + {a} * 4]\n",
            "vmovd xmm27, [{w} + {c} * 4 + 2176]\n",
            "vmovd xmm28, [{w} + {e} * 4 + 4352]\n",
            "vmovd xmm29, [{w} + {g} * 4 + 6528]\n",
            "vpinsrd xmm26, xmm26, [{w} + {b} * 4 + 1088], 1\n",
            "vpinsrd xmm27, xmm27, [{w} + {d} * 4 + 3264], 1\n",
            "vpinsrd xmm28, xmm28, [{w} + {f} * 4 + 5440], 1\n",
            "vpinsrd xmm29, xmm29, [{w} + {h} * 4 + 7616], 1\n",
            "vpunpcklqdq xmm26, xmm26, xmm27\n",
            "vpunpcklqdq xmm28, xmm28, xmm29\n",
            "vinserti32x4 ymm26, ymm26, xmm28, 1\n",
            "vpsrld ymm27, ymm17, 8\n",
            "vpsrld ymm28, ymm26, 16\n",
            "vpmulld ymm27, ymm27, ymm28\n", // the part
            "vpcmpleud k1, ymm18, ymm27\n",  // where the bit is a 1
            "vpaddd ymm29, ymm27, ymm24\n",  // what is past it
            "knotb k2, k1\n",
            // The probabilities learn.
            "vpbroadcastd ymm28, [{w} + 9536]\n",
            "vpbroadcastd ymm28{{k1}}, [{w} + 9824]\n",
            "vpsubd ymm28, ymm28, ymm26\n",
            "vpsrad ymm28, ymm28, 8\n",
            "vpaddd ymm26, ymm26, ymm28\n",
            "vextracti32x4 xmm28, ymm26, 1\n",
            "vmovd [{w} + {a} * 4], xmm26\n",
            "vpextrd [{w} + {b} * 4 + 1088], xmm26, 1\n",
            "vpextrd [{w} + {c} * 4 + 2176], xmm26, 2\n",
            "vpextrd [{w} + {d} * 4 + 3264], xmm26, 3\n",
            "vmovd [{w} + {e} * 4 + 4352], xmm28\n",
            "vpextrd [{w} + {f} * 4 + 5440], xmm28, 1\n",
            "vpextrd [{w} + {g} * 4 + 6528], xmm28, 2\n",
            "vpextrd [{w} + {h} * 4 + 7616], xmm28, 3\n",
            // The range is the part, or what is past it.
            "vpaddd ymm16{{k2}}, ymm16, ymm29\n",
            "vpsubd ymm18{{k2}}, ymm18, ymm29\n",
            "vpsubd ymm17, ymm17, ymm29\n",
            "vmovdqa32 ymm17{{k1}}, ymm27\n",
            "vpaddd ", $byte, ", ", $byte, ", ", $byte, "\n",
            "vpord ", $byte, "{{k1}}, ", $byte, ", ymm24\n",
            $start, ":\n",
            // Lanes where both ends of the range have the same first byte shift it out.
            "vpaddd ymm28, ymm16, ymm17\n",
            "vpxord ymm28, ymm28, ymm16\n",
            "vpcmpltud k3, ymm28, ymm25\n",
            "vpshldd ymm18{{k3}}, ymm18, ymm19, 8\n",
            "vpslld ymm16{{k3}}, ymm16, 8\n",
            "vpshldd ymm17{{k3}}, ymm17, ymm23, 8\n",
            "vpslld ymm19{{k3}}, ymm19, 8\n",
            "vpsubd ymm20{{k3}}, ymm20, ymm24\n",
            "vpaddd ymm28, ymm16, ymm17\n",
            "vpxord ymm28, ymm28, ymm16\n",
            "vpcmpltud k3, ymm28, ymm25\n",
            "vptestnmd k4, ymm20, ymm20\n",
            "kortestb k3, k4\n",
            "jnz ", $cold, "f\n",
            $back, ":\n",
            // `Filter::update`.
            "vpternlogd ymm31{{k1}}, ymm31, ymm31, 0x55\n",
            "vpternlogd ymm31, ymm24, ymm30, 0xa8\n",
            "vpaddd ", $factor, ", ", $factor, ", ymm31\n",
            $($fade,)*
            "vpbroadcastd ymm28{{k1}}{{z}}, [{w} + 9600]\n",
            "vpsubd ymm26, ymm28, ", $f1, "\n",
            "vpsubd ymm27, ymm28, ", $f2, "\n",
            "vpsrad ymm26, ymm26, 6\n",
            "vpsrad ymm27, ymm27, 4\n",
            "vpaddd ", $f1, ", ", $f1, ", ymm26\n",
            "vpaddd ", $f2, ", ", $f2, ", ymm27\n",
            "vpsubd ymm27, ", $f2, ", ", $f3, "\n",
            "vpsrad ymm27, ymm27, 4\n",
            "vpaddd ", $f3, ", ", $f3, ", ymm27\n",
            "vpsubd ymm27, ", $f3, ", ", $f4, "\n",
            "vpsrad ymm27, ymm27, 4\n",
            "vpaddd ", $f4, ", ", $f4, ", ymm27\n",
            "vpsubd ymm27, ", $f4, ", ", $f5, "\n",
            "vpsrad ymm27, ymm27, 4\n",
            "vpaddd ", $f5, ", ", $f5, ", ymm27\n",
            "vpsubd ymm27, ymm27, ", $slope, "\n",
            "vpsrad ymm27, ymm27, 3\n",
            "vpaddd ", $slope, ", ", $slope, ", ymm27\n",
            "vpmulld ymm27, ", $slope, ", ", $factor, "\n",
            "vpsubd ", $value, ", ", $f1, ", ", $f5, "\n",
            "vpsrad ymm27, ymm27, 2\n",
            "vpaddd ", $value, ", ", $value, ", ymm27\n",
        )
    };
}
/// The next four bytes of a lane, after those that are gone. The bit is done with the slots.
macro_rules! refill {
    ($left:literal $next:literal $end:literal $coming:literal) => {
        concat!(
            "mov {a}, [{w} + ", $next, "]\n",
            "mov {b:e}, [{w} + ", $left, "]\n",
            "sub {a}, {b}\n",
            "add {a}, 4\n",
            "cmp {a}, [{w} + ", $end, "]\n",
            "cmova {a}, [{w} + ", $end, "]\n",
            "mov [{w} + ", $next, "], {a}\n",
            "mov {b:e}, [{a}]\n",
            "bswap {b:e}\n",
            "mov [{w} + ", $coming, "], {b:e}\n",
        )
    };
}
macro_rules! refills {
    () => {
        concat!(
            refill!("8736" "8800" "8864" "8768"),
            refill!("8740" "8808" "8872" "8772"),
            refill!("8744" "8816" "8880" "8776"),
            refill!("8748" "8824" "8888" "8780"),
            refill!("8752" "8832" "8896" "8784"),
            refill!("8756" "8840" "8904" "8788"),
            refill!("8760" "8848" "8912" "8792"),
            refill!("8764" "8856" "8920" "8796"),
        )
    };
}
/// Where a lane has no bytes left, or another one to shift out.
macro_rules! cold {
    ($start:literal $cold:literal $back:literal) => {
        concat!(
            $cold, ":\n",
            "kortestb k4, k4\n",
            "jz ", $start, "b\n",
            "vmovdqa32 [{w} + 8736], ymm20\n",
            refills!(),
            "vmovdqa32 ymm19, [{w} + 8768]\n",
            "vpslld ymm20, ymm24, 2\n",
            "jmp ", $start, "b\n",
        )
    };
}
macro_rules! first {
    ($start:literal $cold:literal $back:literal $($fade:literal)*) => {
        step!("ymm0" "ymm1" "ymm2" "ymm3" "ymm4" "ymm5" "ymm6" "ymm7" "ymm21", $start $cold $back, $($fade)*)
    };
}
macro_rules! second {
    ($start:literal $cold:literal $back:literal $($fade:literal)*) => {
        step!("ymm8" "ymm9" "ymm10" "ymm11" "ymm12" "ymm13" "ymm14" "ymm15" "ymm22", $start $cold $back, $($fade)*)
    };
}

/// `step` with AVX2 alone: the filters stay in memory. ymm0 to ymm4 have what ymm16 to ymm20 have
/// there; `$s0` to `$s7` are the bytes of the filter's values that are the slots.
macro_rules! step_narrow {
    ($f1:literal $f2:literal $f3:literal $f4:literal $f5:literal $slope:literal $factor:literal $value:literal $s0:literal $s1:literal $s2:literal $s3:literal $s4:literal $s5:literal $s6:literal $s7:literal $byte:literal,
     $start:literal $cold:literal $back:literal, $($fade:literal)*) => {
        concat!(
            "movzx {a:e}, byte ptr [{w} + ", $s0, "]\n",
            "movzx {b:e}, byte ptr [{w} + ", $s1, "]\n",
            "movzx {c:e}, byte ptr [{w} + ", $s2, "]\n",
            "movzx {d:e}, byte ptr [{w} + ", $s3, "]\n",
            "movzx {e:e}, byte ptr [{w} + ", $s4, "]\n",
            "movzx {f:e}, byte ptr [{w} + ", $s5, "]\n",
            "movzx {g:e}, byte ptr [{w} + ", $s6, "]\n",
            "movzx {h:e}, byte ptr [{w} + ", $s7, "]\n",
            "vmovdqa ymm8, [{w} + ", $value, "]\n",
            "vmovdqa ymm7, [{w} + ", $slope, "]\n",
            "vpslld ymm7, ymm7, 3\n",
            "vpsubd ymm15, ymm8, ymm7\n",
            "vpaddd ymm8, ymm8, ymm7\n",
            "vpxor ymm7, ymm15, ymm8\n",
            "vpsrad ymm7, ymm7, 31\n",
            "vmovd xmm9, [{w} + {a} * 4]\n",
            "vmovd xmm10, [{w} + {c} * 4 + 2176]\n",
            "vmovd xmm11, [{w} + {e} * 4 + 4352]\n",
            "vmovd xmm12, [{w} + {g} * 4 + 6528]\n",
            "vpinsrd xmm9, xmm9, [{w} + {b} * 4 + 1088], 1\n",
            "vpinsrd xmm10, xmm10, [{w} + {d} * 4 + 3264], 1\n",
            "vpinsrd xmm11, xmm11, [{w} + {f} * 4 + 5440], 1\n",
            "vpinsrd xmm12, xmm12, [{w} + {h} * 4 + 7616], 1\n",
            "vpunpcklqdq xmm9, xmm9, xmm10\n",
            "vpunpcklqdq xmm11, xmm11, xmm12\n",
            "vinserti128 ymm9, ymm9, xmm11, 1\n",
            "vpsrld ymm10, ymm1, 8\n",
            "vpsrld ymm12, ymm9, 16\n",
            "vpmulld ymm10, ymm10, ymm12\n",
            "vpminud ymm11, ymm10, ymm2\n",
            "vpcmpeqd ymm11, ymm11, ymm2\n",
            "vpand ymm12, ymm11, [{w} + 9568]\n",
            "vpaddd ymm12, ymm12, [{w} + 9536]\n",
            "vpsubd ymm12, ymm12, ymm9\n",
            "vpsrad ymm12, ymm12, 8\n",
            "vpaddd ymm9, ymm9, ymm12\n",
            "vextracti128 xmm12, ymm9, 1\n",
            "vmovd [{w} + {a} * 4], xmm9\n",
            "vpextrd [{w} + {b} * 4 + 1088], xmm9, 1\n",
            "vpextrd [{w} + {c} * 4 + 2176], xmm9, 2\n",
            "vpextrd [{w} + {d} * 4 + 3264], xmm9, 3\n",
            "vmovd [{w} + {e} * 4 + 4352], xmm12\n",
            "vpextrd [{w} + {f} * 4 + 5440], xmm12, 1\n",
            "vpextrd [{w} + {g} * 4 + 6528], xmm12, 2\n",
            "vpextrd [{w} + {h} * 4 + 7616], xmm12, 3\n",
            "vpsubd ymm12, ymm10, ymm5\n",
            "vpsubd ymm1, ymm1, ymm12\n",
            "vpblendvb ymm1, ymm1, ymm10, ymm11\n",
            "vpandn ymm12, ymm11, ymm12\n",
            "vpaddd ymm0, ymm0, ymm12\n",
            "vpsubd ymm2, ymm2, ymm12\n",
            "vmovdqa ymm9, [{w} + ", $byte, "]\n",
            "vpaddd ymm9, ymm9, ymm9\n",
            "vpsubd ymm9, ymm9, ymm11\n",
            "vmovdqa [{w} + ", $byte, "], ymm9\n",
            $start, ":\n",
            "vpaddd ymm12, ymm0, ymm1\n",
            "vpxor ymm12, ymm12, ymm0\n",
            "vpminud ymm13, ymm12, ymm6\n",
            "vpcmpeqd ymm12, ymm12, ymm13\n",
            "vpslld ymm13, ymm2, 8\n",
            "vpsrld ymm14, ymm3, 24\n",
            "vpor ymm13, ymm13, ymm14\n",
            "vpblendvb ymm2, ymm2, ymm13, ymm12\n",
            "vpslld ymm14, ymm0, 8\n",
            "vpblendvb ymm0, ymm0, ymm14, ymm12\n",
            "vpslld ymm13, ymm1, 8\n",
            "vpor ymm13, ymm13, [{w} + 9664]\n",
            "vpblendvb ymm1, ymm1, ymm13, ymm12\n",
            "vpslld ymm14, ymm3, 8\n",
            "vpblendvb ymm3, ymm3, ymm14, ymm12\n",
            "vpaddd ymm4, ymm4, ymm12\n",
            "vpaddd ymm12, ymm0, ymm1\n",
            "vpxor ymm12, ymm12, ymm0\n",
            "vpminud ymm13, ymm12, ymm6\n",
            "vpcmpeqd ymm12, ymm12, ymm13\n",
            "vpxor xmm14, xmm14, xmm14\n",
            "vpcmpeqd ymm14, ymm14, ymm4\n",
            "vpor ymm12, ymm12, ymm14\n",
            "vptest ymm12, ymm12\n",
            "jnz ", $cold, "f\n",
            $back, ":\n",
            "vpxor ymm8, ymm8, ymm11\n",
            "vpsrad ymm8, ymm8, 31\n",
            "vpor ymm8, ymm8, [{w} + 9696]\n",
            "vpand ymm8, ymm8, ymm7\n",
            "vpaddd ymm13, ymm8, [{w} + ", $factor, "]\n",
            $($fade,)*
            "vmovdqa [{w} + ", $factor, "], ymm13\n",
            "vpand ymm11, ymm11, [{w} + 9600]\n",
            "vmovdqa ymm7, [{w} + ", $f1, "]\n",
            "vmovdqa ymm8, [{w} + ", $f2, "]\n",
            "vpsubd ymm9, ymm11, ymm7\n",
            "vpsubd ymm10, ymm11, ymm8\n",
            "vpsrad ymm9, ymm9, 6\n",
            "vpsrad ymm10, ymm10, 4\n",
            "vpaddd ymm7, ymm7, ymm9\n",
            "vpaddd ymm8, ymm8, ymm10\n",
            "vmovdqa [{w} + ", $f1, "], ymm7\n",
            "vmovdqa [{w} + ", $f2, "], ymm8\n",
            "vmovdqa ymm9, [{w} + ", $f3, "]\n",
            "vpsubd ymm10, ymm8, ymm9\n",
            "vpsrad ymm10, ymm10, 4\n",
            "vpaddd ymm9, ymm9, ymm10\n",
            "vmovdqa [{w} + ", $f3, "], ymm9\n",
            "vmovdqa ymm8, [{w} + ", $f4, "]\n",
            "vpsubd ymm10, ymm9, ymm8\n",
            "vpsrad ymm10, ymm10, 4\n",
            "vpaddd ymm8, ymm8, ymm10\n",
            "vmovdqa [{w} + ", $f4, "], ymm8\n",
            "vmovdqa ymm9, [{w} + ", $f5, "]\n",
            "vpsubd ymm10, ymm8, ymm9\n",
            "vpsrad ymm10, ymm10, 4\n",
            "vpaddd ymm9, ymm9, ymm10\n",
            "vmovdqa [{w} + ", $f5, "], ymm9\n",
            "vmovdqa ymm8, [{w} + ", $slope, "]\n",
            "vpsubd ymm10, ymm10, ymm8\n",
            "vpsrad ymm10, ymm10, 3\n",
            "vpaddd ymm8, ymm8, ymm10\n",
            "vmovdqa [{w} + ", $slope, "], ymm8\n",
            "vpmulld ymm8, ymm8, ymm13\n",
            "vpsubd ymm7, ymm7, ymm9\n",
            "vpsrad ymm8, ymm8, 2\n",
            "vpaddd ymm7, ymm7, ymm8\n",
            "vmovdqa [{w} + ", $value, "], ymm7\n",
        )
    };
}
/// As `cold`.
macro_rules! cold_narrow {
    ($start:literal $cold:literal $back:literal) => {
        concat!(
            $cold, ":\n",
            "vptest ymm14, ymm14\n",
            "jz ", $start, "b\n",
            "vmovdqa [{w} + 8736], ymm4\n",
            refills!(),
            "vmovdqa ymm3, [{w} + 8768]\n",
            "vmovdqa ymm4, [{w} + 9728]\n",
            "jmp ", $start, "b\n",
        )
    };
}
macro_rules! first_narrow {
    ($start:literal $cold:literal $back:literal $($fade:literal)*) => {
        step_narrow!("9024" "9056" "9088" "9120" "9152" "9184" "9216" "9248" "9249" "9253" "9257" "9261" "9265" "9269" "9273" "9277" "9760", $start $cold $back, $($fade)*)
    };
}
macro_rules! second_narrow {
    ($start:literal $cold:literal $back:literal $($fade:literal)*) => {
        step_narrow!("9280" "9312" "9344" "9376" "9408" "9440" "9472" "9504" "9505" "9509" "9513" "9517" "9521" "9525" "9529" "9533" "9792", $start $cold $back, $($fade)*)
    };
}

/// `n` bytes of each channel, to `Work::bytes`.
#[target_feature(enable = "avx2,avx512f,avx512vl,avx512dq,avx512bw,avx512vbmi2")]
unsafe fn run_wide<const N: usize>(w: &mut Work, n: usize) {
    macro_rules! run {
        ($n:expr, $($step:expr,)*; $($cold:expr,)*) => {
            asm!(
                "vmovdqa ymm0, [{w} + 9024]", "vmovdqa ymm1, [{w} + 9056]", "vmovdqa ymm2, [{w} + 9088]", "vmovdqa ymm3, [{w} + 9120]",
                "vmovdqa ymm4, [{w} + 9152]", "vmovdqa ymm5, [{w} + 9184]", "vmovdqa ymm6, [{w} + 9216]", "vmovdqa ymm7, [{w} + 9248]",
                "vmovdqa ymm8, [{w} + 9280]", "vmovdqa ymm9, [{w} + 9312]", "vmovdqa ymm10, [{w} + 9344]", "vmovdqa ymm11, [{w} + 9376]",
                "vmovdqa ymm12, [{w} + 9408]", "vmovdqa ymm13, [{w} + 9440]", "vmovdqa ymm14, [{w} + 9472]", "vmovdqa ymm15, [{w} + 9504]",
                "vmovdqa32 ymm16, [{w} + 8928]", "vmovdqa32 ymm17, [{w} + 8960]", "vmovdqa32 ymm18, [{w} + 8992]",
                "vmovdqa32 ymm19, [{w} + 8768]", "vmovdqa32 ymm20, [{w} + 8736]",
                "vpternlogd ymm23, ymm23, ymm23, 0xff",
                "vpsrld ymm24, ymm23, 31",
                "vpslld ymm25, ymm24, 24",
                ".p2align 6",
                "2:",
                $($step,)*
                "vpmovdb [{out}], ymm21",
                "vpmovdb [{out} + 8], ymm22",
                "add {out}, 16",
                "dec {n}",
                "jnz 2b",
                "jmp 3f",
                $($cold,)*
                "3:",
                "vmovdqa [{w} + 9024], ymm0", "vmovdqa [{w} + 9056], ymm1", "vmovdqa [{w} + 9088], ymm2", "vmovdqa [{w} + 9120], ymm3",
                "vmovdqa [{w} + 9152], ymm4", "vmovdqa [{w} + 9184], ymm5", "vmovdqa [{w} + 9216], ymm6", "vmovdqa [{w} + 9248], ymm7",
                "vmovdqa [{w} + 9280], ymm8", "vmovdqa [{w} + 9312], ymm9", "vmovdqa [{w} + 9344], ymm10", "vmovdqa [{w} + 9376], ymm11",
                "vmovdqa [{w} + 9408], ymm12", "vmovdqa [{w} + 9440], ymm13", "vmovdqa [{w} + 9472], ymm14", "vmovdqa [{w} + 9504], ymm15",
                "vmovdqa32 [{w} + 8928], ymm16", "vmovdqa32 [{w} + 8960], ymm17", "vmovdqa32 [{w} + 8992], ymm18",
                "vmovdqa32 [{w} + 8768], ymm19", "vmovdqa32 [{w} + 8736], ymm20",
                w = in(reg) &raw mut *w,
                out = inout(reg) (&raw mut w.bytes) => _,
                n = inout(reg) $n => _,
                a = out(reg) _, b = out(reg) _, c = out(reg) _, d = out(reg) _,
                e = out(reg) _, f = out(reg) _, g = out(reg) _, h = out(reg) _,
                out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _, out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
                out("xmm8") _, out("xmm9") _, out("xmm10") _, out("xmm11") _, out("xmm12") _, out("xmm13") _, out("xmm14") _, out("xmm15") _,
                out("xmm16") _, out("xmm17") _, out("xmm18") _, out("xmm19") _, out("xmm20") _, out("xmm21") _, out("xmm22") _, out("xmm23") _,
                out("xmm24") _, out("xmm25") _, out("xmm26") _, out("xmm27") _, out("xmm28") _, out("xmm29") _, out("xmm30") _, out("xmm31") _,
                out("k1") _, out("k2") _, out("k3") _, out("k4") _,
                options(nostack),
            )
        };
    }
    if N == 2 {
        run! { n,
            first!("401" "501" "601"),
            second!("402" "502" "602"),
            first!("403" "503" "603"),
            second!("404" "504" "604"),
            first!("405" "505" "605"),
            second!("406" "506" "606"),
            first!("407" "507" "607"),
            second!("408" "508" "608"),
            first!("409" "509" "609"),
            second!("410" "510" "610"),
            first!("411" "511" "611"),
            second!("412" "512" "612"),
            first!("413" "513" "613"),
            second!("414" "514" "614"),
            first!("415" "515" "615" "vpaddd ymm26, ymm6, dword ptr [{w} + 9632]{{1to8}}\n" "vpsrad ymm26, ymm26, 10\n" "vpsubd ymm6, ymm6, ymm26\n"),
            second!("416" "516" "616" "vpaddd ymm26, ymm14, dword ptr [{w} + 9632]{{1to8}}\n" "vpsrad ymm26, ymm26, 10\n" "vpsubd ymm14, ymm14, ymm26\n"),
            ;
            cold!("401" "501" "601"),
            cold!("402" "502" "602"),
            cold!("403" "503" "603"),
            cold!("404" "504" "604"),
            cold!("405" "505" "605"),
            cold!("406" "506" "606"),
            cold!("407" "507" "607"),
            cold!("408" "508" "608"),
            cold!("409" "509" "609"),
            cold!("410" "510" "610"),
            cold!("411" "511" "611"),
            cold!("412" "512" "612"),
            cold!("413" "513" "613"),
            cold!("414" "514" "614"),
            cold!("415" "515" "615"),
            cold!("416" "516" "616"),
        }
    } else {
        run! { n,
            first!("401" "501" "601"),
            first!("402" "502" "602"),
            first!("403" "503" "603"),
            first!("404" "504" "604"),
            first!("405" "505" "605"),
            first!("406" "506" "606"),
            first!("407" "507" "607"),
            first!("408" "508" "608" "vpaddd ymm26, ymm6, dword ptr [{w} + 9632]{{1to8}}\n" "vpsrad ymm26, ymm26, 10\n" "vpsubd ymm6, ymm6, ymm26\n"),
            ;
            cold!("401" "501" "601"),
            cold!("402" "502" "602"),
            cold!("403" "503" "603"),
            cold!("404" "504" "604"),
            cold!("405" "505" "605"),
            cold!("406" "506" "606"),
            cold!("407" "507" "607"),
            cold!("408" "508" "608"),
        }
    }
}
/// `run_wide` for two channels, with AVX2 alone.
#[target_feature(enable = "avx2")]
unsafe fn run_narrow(w: &mut Work, n: usize) {
    macro_rules! run {
        ($n:expr, $($step:expr,)*; $($cold:expr,)*) => {
            asm!(
                "vmovdqa ymm0, [{w} + 8928]", "vmovdqa ymm1, [{w} + 8960]", "vmovdqa ymm2, [{w} + 8992]",
                "vmovdqa ymm3, [{w} + 8768]", "vmovdqa ymm4, [{w} + 8736]",
                "vpcmpeqd ymm5, ymm5, ymm5",
                "vpsrld ymm6, ymm5, 8",
                ".p2align 6",
                "2:",
                "vpxor xmm7, xmm7, xmm7",
                "vmovdqa [{w} + 9760], ymm7",
                "vmovdqa [{w} + 9792], ymm7",
                $($step,)*
                "vmovdqa ymm7, [{w} + 9760]",
                "vextracti128 xmm8, ymm7, 1",
                "vpackusdw xmm7, xmm7, xmm8",
                "vpackuswb xmm7, xmm7, xmm7",
                "vmovq [{out}], xmm7",
                "vmovdqa ymm7, [{w} + 9792]",
                "vextracti128 xmm8, ymm7, 1",
                "vpackusdw xmm7, xmm7, xmm8",
                "vpackuswb xmm7, xmm7, xmm7",
                "vmovq [{out} + 8], xmm7",
                "add {out}, 16",
                "dec {n}",
                "jnz 2b",
                "jmp 3f",
                $($cold,)*
                "3:",
                "vmovdqa [{w} + 8928], ymm0", "vmovdqa [{w} + 8960], ymm1", "vmovdqa [{w} + 8992], ymm2",
                "vmovdqa [{w} + 8768], ymm3", "vmovdqa [{w} + 8736], ymm4",
                w = in(reg) &raw mut *w,
                out = inout(reg) (&raw mut w.bytes) => _,
                n = inout(reg) $n => _,
                a = out(reg) _, b = out(reg) _, c = out(reg) _, d = out(reg) _,
                e = out(reg) _, f = out(reg) _, g = out(reg) _, h = out(reg) _,
                out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _, out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
                out("xmm8") _, out("xmm9") _, out("xmm10") _, out("xmm11") _, out("xmm12") _, out("xmm13") _, out("xmm14") _, out("xmm15") _,
                options(nostack),
            )
        };
    }
    run! { n,
        first_narrow!("401" "501" "601"),
        second_narrow!("402" "502" "602"),
        first_narrow!("403" "503" "603"),
        second_narrow!("404" "504" "604"),
        first_narrow!("405" "505" "605"),
        second_narrow!("406" "506" "606"),
        first_narrow!("407" "507" "607"),
        second_narrow!("408" "508" "608"),
        first_narrow!("409" "509" "609"),
        second_narrow!("410" "510" "610"),
        first_narrow!("411" "511" "611"),
        second_narrow!("412" "512" "612"),
        first_narrow!("413" "513" "613"),
        second_narrow!("414" "514" "614"),
        first_narrow!("415" "515" "615" "vpaddd ymm14, ymm13, [{w} + 9632]\n" "vpsrad ymm14, ymm14, 10\n" "vpsubd ymm13, ymm13, ymm14\n"),
        second_narrow!("416" "516" "616" "vpaddd ymm14, ymm13, [{w} + 9632]\n" "vpsrad ymm14, ymm14, 10\n" "vpsubd ymm13, ymm13, ymm14\n"),
        ;
        cold_narrow!("401" "501" "601"),
        cold_narrow!("402" "502" "602"),
        cold_narrow!("403" "503" "603"),
        cold_narrow!("404" "504" "604"),
        cold_narrow!("405" "505" "605"),
        cold_narrow!("406" "506" "606"),
        cold_narrow!("407" "507" "607"),
        cold_narrow!("408" "508" "608"),
        cold_narrow!("409" "509" "609"),
        cold_narrow!("410" "510" "610"),
        cold_narrow!("411" "511" "611"),
        cold_narrow!("412" "512" "612"),
        cold_narrow!("413" "513" "613"),
        cold_narrow!("414" "514" "614"),
        cold_narrow!("415" "515" "615"),
        cold_narrow!("416" "516" "616"),
    }
}

#[cfg(test)]
thread_local! {
    /// Has the tests on this thread do as on a CPU without AVX-512.
    pub(crate) static NARROW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether there are 32 registers and masks.
pub(in super::super) fn wide() -> bool {
    #[cfg(test)]
    if NARROW.get() {
        return false;
    }
    is_x86_feature_detected!("avx512vl") && is_x86_feature_detected!("avx512dq") && is_x86_feature_detected!("avx512bw") && is_x86_feature_detected!("avx512vbmi2")
}

/// Where a filter's number is in `Work::filters`, by its place in `Filter`.
pub(in super::super) const fn place(number: usize, lane: usize) -> usize {
    number * L + lane
}

/// Decodes `n` bytes, 1 or more, of each of `N` channels to `Work::bytes`.
///
/// # Safety
/// The CPU must have AVX2, and for one channel what `wide` asks for.
pub(in super::super) unsafe fn run<const N: usize>(w: &mut Work, n: usize) {
    if wide() {
        run_wide::<N>(w, n);
    } else {
        assert!(N == 2);
        run_narrow(w, n);
    }
}
