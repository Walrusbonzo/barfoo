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
use std::mem::{align_of, offset_of, size_of};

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

/// Add sixteen predictions at a time. The row is aligned, the sums move eight bytes per group.
macro_rules! add {
    ($v:literal, $at:literal) => {
        concat!(
            "vmovdqa ", $v, ", [rsi + ", $at, "]\n",
            "vpaddw ", $v, ", ", $v, ", [rdi + ", $at, "]\n",
            "vmovdqu [rdi + ", $at, "], ", $v, "\n",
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
            // A constant table decouples the probability from the prediction.
            // The sign is still needed as the newest bit.
            ".if {fixed}\n",
            "add si, si\n",
            "adc ", newest!($c), ", ", newest!($c), "\n",
            "xor esi, esi\n",
            ".else\n",
            "mov edi, esi\n",
            "neg di\n",
            "cmovs di, si\n",
            "add si, si\n",
            "adc ", newest!($c), ", ", newest!($c), "\n",
            "mov esi, edi\n",
            "shr esi, 3\n",
            "cmp edi, 504\n",
            ".if {channels} <= 2\n",
            "cmovae esi, r12d\n",
            ".else\n",
            "cmovae esi, dword ptr [r15 + {most}]\n",
            ".endif\n",
            ".endif\n",
            // `Ac::bit`: split the interval, see which side the code is on, renormalise.
            "mov rbp, r8\n",
            "shr rbp, 60\n",
            // The fifth bit is the last one shifted out.
            "setc dil\n",
            "or bpl, dil\n",
            ".if {fixed}\n",
            ".if ", $c, " == 0\n",
            "imul rbp, r12\n",
            ".else\n",
            "imul rbp, r13\n",
            ".endif\n",
            ".else\n",
            "imul rbp, qword ptr [r15 + rsi*8 + ", of!($c, "p"), "]\n",
            ".endif\n",
            "sub r8, rbp\n",
            "mov r11, r9\n",
            "sub r11, r8\n",
            "cmovae r9, r11\n",
            "cmovae r8, rbp\n",
            // The prediction was right if the code is below the split.
            "setc sil\n",
            "xor ", newest_byte!($c), ", sil\n",
            "lzcnt r11, r8\n",
            "shlx r8, r8, r11\n",
            "shlx r9, r9, r11\n",
            "sub r10, r11\n",
        )
    };
    // As in `add_group`: the previous group's four bits, now `$k` places up,
    // select a 256-byte row. Its first sum is due twelve steps from the group's start.
    (sums $c:tt $k:tt) => {
        concat!(
            "mov esi, ", newest!($c), "\n",
            "shl esi, 8 - ", $k, "\n",
            "and esi, 0xf00\n",
            "add rsi, [r15 + {rows} + 8*", $c, "]\n",
            "lea rdi, [r15 + r14*2 + {sums} + ", $c, "*{sums_size} + 24]\n",
            // far is 0, 48 or 112. The vector instructions in add! preserve
            // the comparison flags for the second branch.
            "movzx ebp, byte ptr [r15 + ", of!($c, "far"), "]\n",
            "cmp ebp, 48\n",
            "jb 6f\n",
            add!("ymm0", 0),
            add!("ymm1", 32),
            add!("ymm2", 64),
            "je 6f\n",
            add!("ymm3", 96),
            add!("ymm4", 128),
            add!("ymm5", 160),
            add!("ymm6", 192),
            // The last eight sums have had nothing added yet.
            "6:\n",
            "vmovdqa xmm7, [rsi + rbp*2]\n",
            "vmovdqu [rdi + rbp*2], xmm7\n",
        )
    };
}

/// A function that decodes whole groups for the channels `$c`, each group as the parts listed.
macro_rules! groups {
    ($name:ident, $n:literal: ($($c:tt)*) $([$($part:tt)*])*) => {
        #[unsafe(naked)]
        unsafe extern "sysv64" fn $name<const FIXED: bool>(work: *mut Work) {
            naked_asm!(
                concat!(
                    "push rbx\npush rbp\npush r12\npush r13\npush r14\npush r15\n",
                    "mov r15, rdi\n",
                    "mov r8, qword ptr [r15 + {a}]\n",
                    "mov r9, qword ptr [r15 + {v}]\n",
                    "mov r10, qword ptr [r15 + {valid}]\n",
                    "mov r14, qword ptr [r15 + {at}]\n",
                    $("mov ", newest!($c), ", dword ptr [r15 + {newest} + 4*", $c, "]\n",)*
                    // Mono and stereo keep either the constant probabilities
                    // or the last table index in spare registers for the stretch.
                    ".if {fixed}\n",
                    "mov r12, [r15 + ", of!(0, "p"), "]\n",
                    ".if {channels} == 2\n",
                    "mov r13, [r15 + ", of!(1, "p"), "]\n",
                    ".endif\n",
                    ".elseif {channels} <= 2\n",
                    "mov r12d, dword ptr [r15 + {most}]\n",
                    ".endif\n",
                    ".p2align 5\n",
                    "2:\n",
                    $(part!($($part)*),)*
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
                channels = const $n,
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
                rows = const offset_of!(Work, rows),
                ch = const offset_of!(Work, ch),
                size = const size_of::<ChanWork>(),
                near0 = const offset_of!(ChanWork, near),
                near1 = const offset_of!(ChanWork, near) + 512,
                far = const offset_of!(ChanWork, far),
                fixed = const { assert!(!FIXED || $n <= 2); FIXED as u8 },
                p = const offset_of!(ChanWork, p),
                sums = const offset_of!(Work, sums),
                sums_size = const size_of::<[i16; WINDOW + SPILL]>(),
            )
        }
    };
}

// A step of every channel, four times over. Spread the sums between bits
// and refill before more than six bits have been decoded since the last refill.
// The second number in each sums part counts the bits already decoded on that channel.
groups! { groups_1, 1: (0)
    [refill] [bit 0 0] [sums 0 1] [bit 0 1]
             [bit 0 2] [bit 0 3]
}
groups! { groups_2, 2: (0 1)
    [refill] [bit 0 0] [bit 1 0] [sums 0 1] [bit 0 1] [bit 1 1]
    [refill] [sums 1 2] [bit 0 2] [bit 1 2] [bit 0 3] [bit 1 3]
}
groups! { groups_3, 3: (0 1 2)
    [refill] [bit 0 0] [bit 1 0] [sums 0 1] [bit 2 0]
             [bit 0 1] [bit 1 1] [bit 2 1] [sums 1 2]
    [refill] [bit 0 2] [bit 1 2] [bit 2 2]
             [bit 0 3] [sums 2 3] [bit 1 3] [bit 2 3]
}
groups! { groups_4, 4: (0 1 2 3)
    [refill] [bit 0 0] [bit 1 0] [sums 0 1] [bit 2 0] [bit 3 0]
             [bit 0 1] [bit 1 1] [sums 1 2] [refill] [bit 2 1] [bit 3 1]
             [bit 0 2] [bit 1 2] [sums 2 2] [bit 2 2] [bit 3 2]
    [refill] [bit 0 3] [bit 1 3] [sums 3 3] [bit 2 3] [bit 3 3]
}
groups! { groups_5, 5: (0 1 2 3 4)
    [refill] [bit 0 0] [bit 1 0] [sums 0 1] [bit 2 0] [bit 3 0] [bit 4 0] [sums 1 1]
             [bit 0 1] [refill] [bit 1 1] [bit 2 1] [bit 3 1] [bit 4 1] [sums 2 2]
             [bit 0 2] [bit 1 2] [refill] [bit 2 2] [sums 3 2] [bit 3 2] [bit 4 2]
             [bit 0 3] [bit 1 3] [sums 4 3] [bit 2 3] [refill] [bit 3 3] [bit 4 3]
}
groups! { groups_6, 6: (0 1 2 3 4 5)
    [refill] [bit 0 0] [bit 1 0] [bit 2 0] [sums 0 1] [bit 3 0] [bit 4 0] [bit 5 0]
    [refill] [bit 0 1] [sums 1 1] [bit 1 1] [bit 2 1] [bit 3 1] [bit 4 1] [sums 2 2] [bit 5 1]
    [refill] [bit 0 2] [bit 1 2] [bit 2 2] [sums 3 2] [bit 3 2] [bit 4 2] [bit 5 2]
    [refill] [bit 0 3] [sums 4 3] [bit 1 3] [bit 2 3] [bit 3 3] [bit 4 3] [sums 5 3] [bit 5 3]
}

/// Handles every channel count.
pub(super) const MIN_CHANNELS: usize = 1;
/// Reads up to the end of the code: eight bytes at a time.
pub(super) const MARGIN: usize = 8;

/// Decode `work.groups` groups of `N` channels, at least one.
///
/// # Safety
///
/// The CPU has AVX2, BMI2 and LZCNT. `work.at` is a multiple of `GROUP`, and the groups end
/// inside the window. `work.last` points at eight readable bytes, `work.next` at or after the
/// code's first byte in the same buffer, and `work.valid` is below 64. `work.out` has room for
/// `N` bytes for every group that ends a byte. `work.rows` points to the channels' filters.
/// Each active channel's `far` is 0, 48 or 112, so the last load is aligned and in the row.
pub(super) unsafe fn decode_groups<const N: usize>(work: &mut Work) {
    // The numbers written into the code above.
    const {
        assert!(GROUP == 4 && NEAR == 16 && super::FAR == 7 * 16 && super::REACH == 120 && LAGS == 128);
        assert!(super::AC_QSTEP == 3 && super::AC_HISMAX == 64 && align_of::<super::Rows>() >= 32);
    }
    debug_assert!(work.groups > 0 && work.at as usize % GROUP == 0 && work.at as usize + work.groups as usize * GROUP <= super::WINDOW);
    debug_assert!(work.valid < 64);
    debug_assert!(work.ch[..N].iter().all(|ch| matches!(ch.far, 0 | 48 | 112)));
    // Safety: as the caller promises.
    unsafe {
        match N {
            1 if work.ch[0].fixed => groups_1::<true>(work),
            1 => groups_1::<false>(work),
            2 if work.ch[0].fixed && work.ch[1].fixed => groups_2::<true>(work),
            2 => groups_2::<false>(work),
            3 => groups_3::<false>(work),
            4 => groups_4::<false>(work),
            5 => groups_5::<false>(work),
            6 => groups_6::<false>(work),
            _ => unreachable!(),
        }
    }
}
