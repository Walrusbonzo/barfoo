//! The bit loop in assembly, for x86-64 CPUs with AVX2: whole groups of `GROUP` bits. It does
//! what the loop in `stretch` does, step for step, and the tests in dst.rs check that.
//!
//! Each bit waits for the one before it, about eleven cycles through the arithmetic decoder,
//! and leaves most of the CPU idle meanwhile. The sums for the bits ahead fill that time when
//! they are spread evenly between the bits. Compilers don't keep to the order the source gives
//! and run out of registers, which is why this is written out.
//!
//! What is where:
//!   r8, r9, r10             the arithmetic decoder's interval, code and count of real bits
//!   r14                     the step of the window the group starts at
//!   r15                     the `Work`, which holds everything else
//!   eax ebx ecx edx r12 r13 the newest bits of channels 0 to 5
//!   rsi rdi rbp r11, ymm    scratch

use super::{ChanWork, Work, GROUP, LAGS, NEAR, SPILL, WINDOW};
use std::arch::naked_asm;
use std::mem::{offset_of, size_of};

/// The far parts of the predictions are worked out this many bits ahead of the group being
/// decoded, all of a prediction at once. The rows that the other versions add up (`Rows`) take
/// fewer instructions, but with six channels they are too much for a 32 KB first-level cache,
/// which cost more than they saved (Zen 4: 3.4 ns a bit against 3.05).
const AHEAD: usize = 8;

/// A channel's newest bits, as 32 bits and as the low byte.
macro_rules! newest {
    (0) => { "eax" };
    (1) => { "ebx" };
    (2) => { "ecx" };
    (3) => { "edx" };
    (4) => { "r12d" };
    (5) => { "r13d" };
}
macro_rules! newest_byte {
    (0) => { "al" };
    (1) => { "bl" };
    (2) => { "cl" };
    (3) => { "dl" };
    (4) => { "r12b" };
    (5) => { "r13b" };
}
/// Put the byte above that one in esi.
macro_rules! load_second_byte {
    (0) => { "movzx esi, ah\n" };
    (1) => { "movzx esi, bh\n" };
    (2) => { "movzx esi, ch\n" };
    (3) => { "movzx esi, dh\n" };
    (4) => { "movzx esi, r12w\nshr esi, 8\n" };
    (5) => { "movzx esi, r13w\nshr esi, 8\n" };
}

/// The offset in `Work` of a field of channel `$c`'s block.
macro_rules! of {
    ($c:tt, $field:literal) => { concat!("{ch} + ", $c, "*{size} + {", $field, "}") };
}

/// One of the four predictions `sums` works out: ymm0 to ymm6 hold the coefficients, rsi
/// points at the samples, `$at` is the prediction's distance from there in bytes.
macro_rules! sum {
    ($sum:literal, $at:literal) => {
        concat!(
            "vpmaddwd ", $sum, ", ymm0, ymmword ptr [rsi + ", $at, "]\n",
            "vpmaddwd ymm12, ymm1, ymmword ptr [rsi + 32 + ", $at, "]\n",
            "vpmaddwd ymm13, ymm2, ymmword ptr [rsi + 64 + ", $at, "]\n",
            "vpmaddwd ymm14, ymm3, ymmword ptr [rsi + 96 + ", $at, "]\n",
            "vpaddd ", $sum, ", ", $sum, ", ymm12\n",
            "vpaddd ymm13, ymm13, ymm14\n",
            "vpmaddwd ymm12, ymm4, ymmword ptr [rsi + 128 + ", $at, "]\n",
            "vpmaddwd ymm14, ymm5, ymmword ptr [rsi + 160 + ", $at, "]\n",
            "vpmaddwd ymm15, ymm6, ymmword ptr [rsi + 192 + ", $at, "]\n",
            "vpaddd ", $sum, ", ", $sum, ", ymm13\n",
            "vpaddd ymm12, ymm12, ymm14\n",
            "vpaddd ", $sum, ", ", $sum, ", ymm15\n",
            "vpaddd ", $sum, ", ", $sum, ", ymm12\n",
        )
    };
}

macro_rules! part {
    // Fill the code up to at least 56 real bits. A bit uses up at most eight and looks at
    // twelve, so that lasts for six. Bits past the count are the code's own next ones, which
    // the next refill puts there again. Past the end, the zeros after the code are read.
    (refill) => {
        "mov rsi, qword ptr [r15 + {next}]
        cmp rsi, qword ptr [r15 + {last}]
        cmova rsi, qword ptr [r15 + {last}]
        mov rdi, qword ptr [rsi]
        bswap rdi
        shrx rdi, rdi, r10
        or r9, rdi
        mov edi, 63
        sub edi, r10d
        shr edi, 3
        add rsi, rdi
        mov qword ptr [r15 + {next}], rsi
        or r10, 56
        "
    };
    // Channel `$c`'s bit at step `$k` of the group.
    (bit $c:tt $k:tt) => {
        concat!(
            // The prediction, in si,
            load_second_byte!($c),
            "movzx edi, ", newest_byte!($c), "\n",
            "movzx esi, word ptr [r15 + rsi*2 + ", of!($c, "near1"), "]\n",
            "add si, word ptr [r15 + rdi*2 + ", of!($c, "near0"), "]\n",
            "add si, word ptr [r15 + r14*2 + {sums} + ", $c, "*{sums_size} + 2*", $k, "]\n",
            // its size, in edi, and its sign as the newest bit,
            "mov edi, esi\n",
            "neg di\n",
            "cmovs di, si\n",
            "add si, si\n",
            "adc ", newest!($c), ", ", newest!($c), "\n",
            // and the index of the probability that it is wrong.
            "mov esi, edi\n",
            "shr esi, 3\n",
            "cmp edi, 504\n",
            "cmovae esi, dword ptr [r15 + {most}]\n",
            // `Ac::bit`: split the interval, see which side the code is on, renormalise.
            "mov rdi, r8\n",
            "shr rdi, 60\n",
            "mov rbp, r8\n",
            "shr rbp, 59\n",
            "and ebp, 1\n",
            "or rbp, rdi\n",
            "imul rbp, qword ptr [r15 + rsi*8 + ", of!($c, "p"), "]\n",
            "sub r8, rbp\n",
            "mov r11, r9\n",
            "sub r11, r8\n",
            "cmovae r9, r11\n",
            "cmovae r8, rbp\n",
            // The prediction was wrong if the code is below the split.
            "setc sil\n",
            "xor ", newest_byte!($c), ", sil\n",
            "lzcnt r11, r8\n",
            "shlx r8, r8, r11\n",
            "shlx r9, r9, r11\n",
            "sub r10, r11\n",
        )
    };
    // The far parts of channel `$c`'s predictions for the group `AHEAD` on. They read
    // bits decoded before the group in progress, which are among the samples by then.
    (sums $c:tt) => {
        concat!(
            "lea rsi, [r15 + r14*2 + {ahead_samples} + ", $c, "*{samples_size}]\n",
            "vmovdqu ymm0, ymmword ptr [r15 + ", of!($c, "far"), "]\n",
            "vmovdqu ymm1, ymmword ptr [r15 + ", of!($c, "far"), " + 32]\n",
            "vmovdqu ymm2, ymmword ptr [r15 + ", of!($c, "far"), " + 64]\n",
            "vmovdqu ymm3, ymmword ptr [r15 + ", of!($c, "far"), " + 96]\n",
            "vmovdqu ymm4, ymmword ptr [r15 + ", of!($c, "far"), " + 128]\n",
            "vmovdqu ymm5, ymmword ptr [r15 + ", of!($c, "far"), " + 160]\n",
            "vmovdqu ymm6, ymmword ptr [r15 + ", of!($c, "far"), " + 192]\n",
            sum!("ymm8", 0),
            sum!("ymm9", 2),
            sum!("ymm10", 4),
            sum!("ymm11", 6),
            "vphaddd ymm8, ymm8, ymm9\n",
            "vphaddd ymm10, ymm10, ymm11\n",
            "vphaddd ymm8, ymm8, ymm10\n",
            "vextracti128 xmm9, ymm8, 1\n",
            "vpaddd xmm8, xmm8, xmm9\n",
            "vpackssdw xmm8, xmm8, xmm8\n",
            "vmovq qword ptr [r15 + r14*2 + {ahead_sums} + ", $c, "*{sums_size}], xmm8\n",
        )
    };
}

/// A function that decodes whole groups for the channels `$c`, each group as the parts listed.
macro_rules! groups {
    ($name:ident, $n:literal: ($($c:tt)*) $([$($part:tt)*])*) => {
        #[unsafe(naked)]
        unsafe extern "sysv64" fn $name(work: *mut Work) {
            naked_asm!(
                concat!(
                    "push rbx\npush rbp\npush r12\npush r13\npush r14\npush r15\n",
                    "mov r15, rdi\n",
                    "mov r8, qword ptr [r15 + {a}]\n",
                    "mov r9, qword ptr [r15 + {v}]\n",
                    "mov r10, qword ptr [r15 + {valid}]\n",
                    "mov r14, qword ptr [r15 + {at}]\n",
                    $("mov ", newest!($c), ", dword ptr [r15 + {newest} + 4*", $c, "]\n",)*
                    ".p2align 5\n",
                    "2:\n",
                    $(part!($($part)*),)*
                    // The group's bits as samples, and every second group the finished bytes.
                    $(
                        "mov esi, ", newest!($c), "\n",
                        "and esi, 15\n",
                        "mov rsi, qword ptr [r15 + rsi*8 + {table}]\n",
                        "mov qword ptr [r15 + r14*2 + {new_samples} + ", $c, "*{samples_size}], rsi\n",
                    )*
                    "test r14b, 4\n",
                    "jz 5f\n",
                    "mov rsi, qword ptr [r15 + {out}]\n",
                    $("mov byte ptr [rsi + ", $c, "], ", newest_byte!($c), "\n",)*
                    "add rsi, ", $n, "\n",
                    "mov qword ptr [r15 + {out}], rsi\n",
                    "5:\n",
                    "add r14, 4\n",
                    "dec qword ptr [r15 + {groups}]\n",
                    "jnz 2b\n",
                    "mov qword ptr [r15 + {a}], r8\n",
                    "mov qword ptr [r15 + {v}], r9\n",
                    "mov qword ptr [r15 + {valid}], r10\n",
                    "mov qword ptr [r15 + {at}], r14\n",
                    $("mov dword ptr [r15 + {newest} + 4*", $c, "], ", newest!($c), "\n",)*
                    "vzeroupper\n",
                    "pop r15\npop r14\npop r13\npop r12\npop rbp\npop rbx\n",
                    "ret\n",
                ),
                a = const offset_of!(Work, a),
                v = const offset_of!(Work, v),
                valid = const offset_of!(Work, valid),
                next = const offset_of!(Work, next),
                last = const offset_of!(Work, last),
                out = const offset_of!(Work, out),
                at = const offset_of!(Work, at),
                groups = const offset_of!(Work, groups),
                newest = const offset_of!(Work, near),
                most = const offset_of!(Work, most),
                table = const offset_of!(Work, table),
                ch = const offset_of!(Work, ch),
                size = const size_of::<ChanWork>(),
                near0 = const offset_of!(ChanWork, near),
                near1 = const offset_of!(ChanWork, near) + 512,
                p = const offset_of!(ChanWork, p),
                far = const offset_of!(ChanWork, far),
                sums = const offset_of!(Work, sums),
                sums_size = const size_of::<[i16; WINDOW + SPILL]>(),
                ahead_sums = const offset_of!(Work, sums) + 2 * AHEAD,
                ahead_samples = const offset_of!(Work, samples) + 2 * AHEAD,
                new_samples = const offset_of!(Work, samples) + 2 * LAGS,
                samples_size = const size_of::<[i16; LAGS + WINDOW]>(),
            )
        }
    };
}

// The order: a step of every channel, four times over, with one channel's sums after every
// fourth bit, and refills as often as `refill` needs.
groups! { groups_1, 1: (0)
    [refill] [bit 0 0] [sums 0] [bit 0 1]
    [refill] [bit 0 2] [bit 0 3]
}
groups! { groups_2, 2: (0 1)
    [refill] [bit 0 0] [bit 1 0] [sums 0] [bit 0 1] [bit 1 1]
    [refill] [bit 0 2] [bit 1 2] [sums 1] [bit 0 3] [bit 1 3]
}
groups! { groups_3, 3: (0 1 2)
    [refill] [bit 0 0] [bit 1 0] [sums 0] [bit 2 0]
             [bit 0 1] [bit 1 1] [bit 2 1] [sums 1]
    [refill] [bit 0 2] [bit 1 2] [bit 2 2]
             [bit 0 3] [sums 2] [bit 1 3] [bit 2 3]
}
groups! { groups_4, 4: (0 1 2 3)
    [refill] [bit 0 0] [bit 1 0] [sums 0] [bit 2 0] [bit 3 0]
    [refill] [bit 0 1] [bit 1 1] [sums 1] [bit 2 1] [bit 3 1]
    [refill] [bit 0 2] [bit 1 2] [sums 2] [bit 2 2] [bit 3 2]
    [refill] [bit 0 3] [bit 1 3] [sums 3] [bit 2 3] [bit 3 3]
}
groups! { groups_5, 5: (0 1 2 3 4)
    [refill] [bit 0 0] [bit 1 0] [sums 0] [bit 2 0] [bit 3 0] [bit 4 0]
    [refill] [bit 0 1] [sums 1] [bit 1 1] [bit 2 1] [bit 3 1] [bit 4 1] [sums 2]
    [refill] [bit 0 2] [bit 1 2] [bit 2 2] [bit 3 2] [sums 3] [bit 4 2]
    [refill] [bit 0 3] [bit 1 3] [bit 2 3] [sums 4] [bit 3 3] [bit 4 3]
}
groups! { groups_6, 6: (0 1 2 3 4 5)
    [refill] [bit 0 0] [bit 1 0] [sums 0] [bit 2 0] [bit 3 0] [bit 4 0] [bit 5 0] [sums 1]
    [refill] [bit 0 1] [bit 1 1] [bit 2 1] [bit 3 1] [sums 2] [bit 4 1] [bit 5 1]
    [refill] [bit 0 2] [bit 1 2] [sums 3] [bit 2 2] [bit 3 2] [bit 4 2] [bit 5 2] [sums 4]
    [refill] [bit 0 3] [bit 1 3] [bit 2 3] [bit 3 3] [sums 5] [bit 4 3] [bit 5 3]
}

/// It leaves `Work::sums` right only for the next `AHEAD` steps,
pub(super) const KEEPS_SUMS: bool = false;
/// does any number of channels,
pub(super) const MIN_CHANNELS: usize = 1;
/// and reads up to the end of the code: eight bytes at a time.
pub(super) const MARGIN: usize = 8;

/// Decode `work.groups` groups of `N` channels, at least one.
///
/// # Safety
///
/// The CPU has AVX2, BMI2 and LZCNT. `work.at` is a multiple of `GROUP`, and the groups end
/// inside the window. `work.last` points at eight readable bytes, `work.next` at or after the
/// code's first byte in the same buffer, and `work.valid` is below 64. `work.out` has room for
/// `N` bytes for every group that ends a byte.
pub(super) unsafe fn decode_groups<const N: usize>(work: &mut Work) {
    // The numbers written into the code above.
    const { assert!(GROUP == 4 && NEAR == 16 && super::FAR == 7 * 16 && AHEAD + GROUP <= NEAR && super::AC_QSTEP == 3 && super::AC_HISMAX == 64) };
    debug_assert!(work.groups > 0 && work.at as usize % GROUP == 0 && work.at as usize + work.groups as usize * GROUP <= super::WINDOW);
    debug_assert!(work.valid < 64);
    // Safety: as the caller promises.
    unsafe {
        match N {
            1 => groups_1(work),
            2 => groups_2(work),
            3 => groups_3(work),
            4 => groups_4(work),
            5 => groups_5(work),
            6 => groups_6(work),
            _ => unreachable!(),
        }
    }
}
