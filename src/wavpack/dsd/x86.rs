//! Both modes' encoders in assembly for x86-64 with AVX2: the arithmetic of `super::write_plain` and
//! `super::write_fast`, step by step.
//!
//! In the high mode, the filters of both channels are in one vector each, and the range coder in the other registers beside
//! them. The two only meet where the filters say which probabilities a pair of bits takes, so
//! neither waits for the other. Shifting bytes out is off the straight line: it comes about once
//! in fifteen bits.

pub(super) mod lanes;

use super::{Coder, Filter, High, Shares, Writer, DOWN, MOST_TABLES, ONE, UP};
use std::arch::asm;

/// What the loop works on.
#[repr(C, align(32))]
struct Work {
    table: [i32; 256],
    /// Where a probability goes after a 0, and after a 1.
    toward: [i32; 2],
    end: *const u8,
    limit: *mut u8,
    _to_a_multiple_of_16: u64,
    /// As `Filter` has them, for both channels.
    filters: [[i32; 4]; 8],
    ones: [[i32; 4]; 3],
}

/// A bit of one channel. `$bits` holds what is left of its byte, inverted, at the top, and `eax` the
/// slot in its second byte.
macro_rules! coder {
    ($bits:literal, $cold:literal, $back:literal) => {
        concat!(
            "movzx ecx, ah\n",
            "add {", $bits, ":e}, {", $bits, ":e}\n",
            "mov {part:e}, {range:e}\n",
            "sbb {zero:r}, {zero:r}\n", // -1 for a 0, 0 for a 1
            "movzx {t:e}, word ptr [{w} + rcx * 4 + 2]\n",
            "shr {part:e}, 8\n",
            "imul {part:e}, {t:e}\n",
            "mov {p:e}, [{w} + rcx * 4]\n",
            "mov {t:e}, [{w} + {zero} * 4 + 1028]\n",
            "sub {t:e}, {p:e}\n",
            "sar {t:e}, 8\n",
            "add {t:e}, {p:e}\n",
            "mov [{w} + rcx * 4], {t:e}\n",
            "lea {t:e}, [{part} + 1]\n",
            "and {t:e}, {zero:e}\n",
            "add {low:e}, {t:e}\n",
            "and {range:e}, {zero:e}\n",
            "xor {part:e}, {zero:e}\n",
            "add {range:e}, {part:e}\n",
            "lea {t:e}, [{low} + {range}]\n",
            "xor {t:e}, {low:e}\n",
            "cmp {t:e}, 0x1000000\n",
            "jb ", $cold, "f\n",
            $back, ":\n",
        )
    };
}
/// `Coder::settle`, where there is something to write. `t` has what is different in the two ends.
macro_rules! settle {
    ($cold:literal, $back:literal) => {
        concat!(
            $cold, ":\n",
            "lzcnt {t:e}, {t:e}\n",
            "and {t:e}, 56\n",
            "mov ecx, {low:e}\n",
            "bswap ecx\n",
            "mov [{out}], ecx\n",
            "shlx {low:r}, {low:r}, {t:r}\n",
            "mov {low:e}, {low:e}\n",
            "not {range:e}\n",
            "shlx {range:r}, {range:r}, {t:r}\n",
            "not {range:e}\n",
            "shr {t:e}, 3\n",
            "add {out}, {t:r}\n",
            "jmp ", $back, "b\n",
        )
    };
}
/// `Filter::update` for both channels, and `Filter::fade` where `$fade` is that.
macro_rules! filters {
    ($($fade:literal)*) => {
        concat!(
            "vpslld xmm9, xmm5, 3\n",
            "vpsrad xmm10, xmm8, 31\n", // the bits
            "vpaddd xmm11, xmm7, xmm9\n",
            "vpsubd xmm9, xmm7, xmm9\n",
            "vpaddd xmm8, xmm8, xmm8\n",
            "vpxor xmm9, xmm9, xmm11\n",
            "vpxor xmm11, xmm11, xmm10\n",
            "vpsrad xmm9, xmm9, 31\n",
            "vpsrad xmm11, xmm11, 31\n",
            "vpor xmm11, xmm11, xmm13\n",
            "vpand xmm11, xmm11, xmm9\n",
            "vpaddd xmm6, xmm6, xmm11\n", // the factor
            $($fade,)*
            "vpand xmm10, xmm10, xmm12\n",
            "vpsubd xmm9, xmm10, xmm0\n",
            "vpsrad xmm9, xmm9, 6\n",
            "vpaddd xmm0, xmm0, xmm9\n",
            "vpsubd xmm9, xmm10, xmm1\n",
            "vpsrad xmm9, xmm9, 4\n",
            "vpaddd xmm1, xmm1, xmm9\n",
            "vpsubd xmm9, xmm1, xmm2\n",
            "vpsrad xmm9, xmm9, 4\n",
            "vpaddd xmm2, xmm2, xmm9\n",
            "vpsubd xmm9, xmm2, xmm3\n",
            "vpsrad xmm9, xmm9, 4\n",
            "vpaddd xmm3, xmm3, xmm9\n",
            "vpsubd xmm9, xmm3, xmm4\n",
            "vpsrad xmm9, xmm9, 4\n",
            "vpaddd xmm4, xmm4, xmm9\n",
            "vpsubd xmm9, xmm9, xmm5\n",
            "vpsrad xmm9, xmm9, 3\n",
            "vpaddd xmm5, xmm5, xmm9\n",
            "vpmulld xmm9, xmm5, xmm6\n",
            "vpsubd xmm7, xmm0, xmm4\n",
            "vpsrad xmm9, xmm9, 2\n",
            "vpaddd xmm7, xmm7, xmm9\n",
        )
    };
}
const _: () = assert!(std::mem::offset_of!(Work, toward) == 1024 && std::mem::offset_of!(Work, end) == 1032 && std::mem::offset_of!(Work, limit) == 1040);
const _: () = assert!(std::mem::offset_of!(Work, filters) == 1056 && ONE == 1 << 20);

/// `write_plain`.
///
/// # Safety
/// The CPU must have AVX2, BMI2 and LZCNT.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn write<const N: usize>(data: &[u8], state: &mut High, c: &mut Coder, out: &mut [u8], at: usize, limit: usize) -> usize {
    // A pair of bytes writes less than 40, at most, after `limit` was last looked at.
    let limit = limit.min(out.len().saturating_sub(super::MOST_AFTER));
    let len = data.len() / N;
    if len == 0 || at >= limit {
        return at;
    }
    let [a, b] = state.filters;
    let pair = |x: i32, y: i32| [x, y, 0, 0];
    let start = out.as_mut_ptr();
    let mut w = Work {
        table: state.table,
        toward: [DOWN, UP],
        end: data.as_ptr().add(len * N),
        limit: start.add(limit),
        _to_a_multiple_of_16: 0,
        filters: [
            pair(a.f1, b.f1),
            pair(a.f2, b.f2),
            pair(a.f3, b.f3),
            pair(a.f4, b.f4),
            pair(a.f5, b.f5),
            pair(a.slope, b.slope),
            pair(a.factor, b.factor),
            pair(a.value, b.value),
        ],
        ones: [[ONE; 4], [1; 4], [512; 4]],
    };
    let mut to = start.add(at);
    let (mut low, mut range) = (c.low as u64, c.range as u64);
    macro_rules! bits {
        ([$($start:literal)*] $step:literal $($a:literal $b:literal $($c:literal $d:literal)?: $($fade:literal)*;)*) => {
            asm!(
                "vmovdqa xmm0, [{w} + 1056]",
                "vmovdqa xmm1, [{w} + 1072]",
                "vmovdqa xmm2, [{w} + 1088]",
                "vmovdqa xmm3, [{w} + 1104]",
                "vmovdqa xmm4, [{w} + 1120]",
                "vmovdqa xmm5, [{w} + 1136]",
                "vmovdqa xmm6, [{w} + 1152]",
                "vmovdqa xmm7, [{w} + 1168]",
                "vmovdqa xmm12, [{w} + 1184]",
                "vmovdqa xmm13, [{w} + 1200]",
                "vmovdqa xmm14, [{w} + 1216]",
                ".p2align 5",
                "2:",
                "movzx {a:e}, byte ptr [{data}]",
                "vmovd xmm8, {a:e}",
                $($start,)*
                "not {a:e}",
                "vpslld xmm8, xmm8, 24",
                "shl {a:e}, 24",
                $(
                    "vmovq rax, xmm7",
                    filters!($($fade)*),
                    coder!("a", $a, $b),
                    $(
                        "shr rax, 32",
                        coder!("b", $c, $d),
                    )?
                )*
                concat!("add {data}, ", $step),
                "cmp {data}, [{w} + 1032]",
                "jae 3f",
                "cmp {out}, [{w} + 1040]",
                "jb 2b",
                "jmp 3f",
                $(settle!($a, $b), $(settle!($c, $d),)?)*
                "3:",
                "vmovdqa [{w} + 1056], xmm0",
                "vmovdqa [{w} + 1072], xmm1",
                "vmovdqa [{w} + 1088], xmm2",
                "vmovdqa [{w} + 1104], xmm3",
                "vmovdqa [{w} + 1120], xmm4",
                "vmovdqa [{w} + 1136], xmm5",
                "vmovdqa [{w} + 1152], xmm6",
                "vmovdqa [{w} + 1168], xmm7",
                w = in(reg) &raw mut w,
                data = inout(reg) data.as_ptr() => _,
                out = inout(reg) to,
                low = inout(reg) low,
                range = inout(reg) range,
                a = out(reg) _,
                b = out(reg) _,
                zero = out(reg) _,
                part = out(reg) _,
                p = out(reg) _,
                t = out(reg) _,
                out("rax") _,
                out("rcx") _,
                out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _, out("xmm4") _,
                out("xmm5") _, out("xmm6") _, out("xmm7") _, out("xmm8") _, out("xmm9") _,
                out("xmm10") _, out("xmm11") _, out("xmm12") _, out("xmm13") _, out("xmm14") _,
                options(nostack),
            )
        };
    }
    if N == 2 {
        bits! {
            ["movzx {b:e}, byte ptr [{data} + 1]" "vpinsrd xmm8, xmm8, {b:e}, 1" "not {b:e}" "shl {b:e}, 24"] "2"
            "301" "201" "302" "202":;
            "303" "203" "304" "204":;
            "305" "205" "306" "206":;
            "307" "207" "308" "208":;
            "309" "209" "310" "210":;
            "311" "211" "312" "212":;
            "313" "213" "314" "214":;
            "315" "215" "316" "216": "vpaddd xmm11, xmm6, xmm14\n" "vpsrad xmm11, xmm11, 10\n" "vpsubd xmm6, xmm6, xmm11\n";
        }
    } else {
        bits! {
            ["xor {b:e}, {b:e}"] "1"
            "301" "201":;
            "302" "202":;
            "303" "203":;
            "304" "204":;
            "305" "205":;
            "306" "206":;
            "307" "207":;
            "308" "208": "vpaddd xmm11, xmm6, xmm14\n" "vpsrad xmm11, xmm11, 10\n" "vpsubd xmm6, xmm6, xmm11\n";
        }
    }
    (c.low, c.range) = (low as u32, range as u32);
    state.table = w.table;
    let [f1, f2, f3, f4, f5, slope, factor, value] = w.filters;
    for (i, g) in state.filters.iter_mut().enumerate() {
        *g = Filter { f1: f1[i], f2: f2[i], f3: f3[i], f4: f4[i], f5: f5[i], slope: slope[i], factor: factor[i], value: value[i] };
    }
    to.offset_from(start) as usize
}

const _: () = assert!(std::mem::offset_of!(Shares, inverses) == 0 && std::mem::offset_of!(Shares, shares) == 256 && MOST_TABLES == 32);

/// A byte of a block, `$at` from where `$data` is, the one of the same channel before it at `$before`.
macro_rules! byte {
    ($data:literal $tables:literal $low:literal $size:literal $out:literal, $before:literal $at:literal, $cold:literal $back:literal) => {
        concat!(
            "movzx {t:e}, byte ptr [{", $data, "} + ", $before, "]\n",
            "mov rdx, {", $size, "}\n",
            "and {t:e}, 31\n",
            $back, ":\n",
            "mulx {unit}, {unit}, [{", $tables, "} + {t} * 8]\n",
            "test {unit}, {unit}\n",
            "jz ", $cold, "f\n",
            "shl {t:e}, 8\n",
            "movzx edx, byte ptr [{", $data, "} + ", $at, "]\n",
            "or {t:e}, edx\n",
            "imul {unit}, [{", $tables, "} + {t} * 8 + 256]\n",
            // Its high half goes to the start, its low half is the size. That may stay below the start
            // for now: then the size less one is to be added to find the end.
            "lea edx, [{unit} - 1]\n",
            "mov {", $size, ":e}, {unit:e}\n",
            "shl rdx, 32\n",
            "add {", $low, "}, {unit}\n",
            "add rdx, {", $low, "}\n",
            "xor rdx, {", $low, "}\n",
            "lzcnt rdx, rdx\n",
            "sub {", $low, "}, {", $size, "}\n",
            "mov {t}, {", $low, "}\n",
            "bswap {t}\n",
            "mov [{", $out, "}], {t}\n",
            "and edx, 56\n",
            "shlx {", $low, "}, {", $low, "}, rdx\n",
            "shlx {", $size, "}, {", $size, "}, rdx\n",
            "shr edx, 3\n",
            "add {", $out, "}, rdx\n",
        )
    };
}
/// Where the range has become too small for the table: all of it goes out.
macro_rules! all_out {
    ($low:literal $out:literal, $cold:literal $back:literal) => {
        concat!(
            $cold, ":\n",
            "mov rdx, {", $low, "}\n",
            "bswap rdx\n",
            "mov [{", $out, "}], edx\n",
            "add {", $out, "}, 4\n",
            "xor {", $low, ":e}, {", $low, ":e}\n",
            "mov edx, 1\n",
            "shl rdx, 32\n",
            "jmp ", $back, "b\n",
        )
    };
}

/// Whether the CPU can run `write_fast`.
pub(super) fn fast_encoding() -> bool {
    super::vector::can()
}

/// `n` frames of `N` channels, of two blocks by turns.
///
/// # Safety
/// The CPU must have AVX2, BMI2 and LZCNT. There must be `n` frames at each `data` and one before it,
/// and room at each `out` for eight bytes a byte, and eight more. The tables must all be in use.
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
pub(super) unsafe fn write_fast<const N: usize>(b: &mut [Writer; 2], n: usize) {
    let [p, q] = b;
    // There is no register for it.
    let mut left = n;
    macro_rules! frames {
        ([$($code:expr),*] [$($cold:expr),*] $step:literal) => {
            asm!(
                ".p2align 6",
                "2:",
                $($code,)*
                concat!("add {d}, ", $step),
                concat!("add {e}, ", $step),
                "dec qword ptr [{left}]",
                "jnz 2b",
                "jmp 3f",
                $($cold,)*
                "3:",
                left = in(reg) &raw mut left,
                d = inout(reg) p.data => _,
                e = inout(reg) q.data => _,
                x = in(reg) p.tables,
                y = in(reg) q.tables,
                low = inout(reg) p.low,
                size = inout(reg) p.size,
                out = inout(reg) p.out,
                lov = inout(reg) q.low,
                sizf = inout(reg) q.size,
                ouu = inout(reg) q.out,
                t = out(reg) _,
                unit = out(reg) _,
                out("rdx") _,
                options(nostack),
            )
        };
    }
    if N == 2 {
        frames! {
            [byte!("d" "x" "low" "size" "out", "-2" "0", "301" "201"), byte!("e" "y" "lov" "sizf" "ouu", "-2" "0", "302" "202"),
             byte!("d" "x" "low" "size" "out", "-1" "1", "303" "203"), byte!("e" "y" "lov" "sizf" "ouu", "-1" "1", "304" "204")]
            [all_out!("low" "out", "301" "201"), all_out!("lov" "ouu", "302" "202"), all_out!("low" "out", "303" "203"), all_out!("lov" "ouu", "304" "204")]
            "2"
        }
    } else {
        frames! {
            [byte!("d" "x" "low" "size" "out", "-1" "0", "301" "201"), byte!("e" "y" "lov" "sizf" "ouu", "-1" "0", "302" "202")]
            [all_out!("low" "out", "301" "201"), all_out!("lov" "ouu", "302" "202")]
            "1"
        }
    }
}
