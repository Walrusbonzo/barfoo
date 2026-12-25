//! The fast mode's decoder in assembly for 32-bit ARM: `super::super::read_fast`'s arithmetic, step by step.
//!
//! It divides twice for each byte. Not all CPUs that these builds are for have an instruction for that,
//! and the compiler calls a function instead, so here it is asked for. There are registers for one block.

use super::super::Bin;
use std::mem::{offset_of, size_of};

/// A block on its way through `read_fast`.
#[repr(C)]
pub(in super::super) struct Reader {
    pub bins: *const Bin,
    pub text: *const u8,
    pub at: *const u8,
    pub out: *mut u8,
    pub low: u32,
    pub range: u32,
    pub value: u32,
    pub last: [usize; 2],
}
const _: () = {
    assert!(size_of::<Bin>() == 1088 && offset_of!(Bin, share) == 0 && offset_of!(Bin, total) == 1024);
    assert!(offset_of!(Bin, lookup) == 1028 && size_of::<Reader>() == 36);
};

/// Whether the CPU divides in Thumb code.
pub(in super::super) fn divides() -> bool {
    static DIVIDES: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        extern "C" {
            fn getauxval(kind: std::ffi::c_ulong) -> std::ffi::c_ulong;
        }
        const AT_HWCAP: std::ffi::c_ulong = 16;
        const HWCAP_IDIVT: std::ffi::c_ulong = 1 << 18;
        // SAFETY: it only looks it up.
        unsafe { getauxval(AT_HWCAP) & HWCAP_IDIVT != 0 }
    });
    *DIVIDES
}

extern "C" {
    fn barfoo_dsd_fast_1(r: *mut Reader, n: usize) -> u32;
    fn barfoo_dsd_fast_2(r: *mut Reader, n: usize) -> u32;
}

/// Decodes `n` frames, 1 or more, of `N` channels. False when the block is damaged.
///
/// # Safety
/// `divides()`. There must be 32 tables, room for the frames at `out`, and at `at` eight bytes a byte and
/// four more.
pub(in super::super) unsafe fn read_fast<const N: usize>(r: &mut Reader, n: usize) -> bool {
    (if N == 2 { barfoo_dsd_fast_2(r, n) } else { barfoo_dsd_fast_1(r, n) }) != 0
}

// r0 and r1 are the tables and the bytes they lead to, r2 where the code goes on, r3 where the bytes go,
// r4 to r6 `low`, `range` and `value`, and r7 and r8 the channels' last bytes.
std::arch::global_asm!(
    ".pushsection .text.barfoo_dsd_fast, \"ax\", %progbits",
    ".syntax unified",
    ".thumb",
    ".arch_extension idiv",
    ".macro barfoo_fast_byte last",
    "and r9, \\last, #31",
    "add r9, r9, r9, lsl #4",
    "add r9, r0, r9, lsl #6",
    "ldr r10, [r9, #1024]",
    "ldr r12, [r2]",
    // What a share of one is.
    "udiv r11, r5, r10",
    "rev r12, r12",
    "cmp r11, #0",
    "beq 4f",
    "3:",
    "udiv lr, r6, r11",
    "cmp lr, r10",
    "bhs 8f",
    "ldr r10, [r9, #1028]",
    "add lr, lr, r10",
    "ldrb \\last, [r1, lr]",
    "ldr r9, [r9, \\last, lsl #2]",
    "strb \\last, [r3], #1",
    "lsr r10, r9, #16",
    "uxth r9, r9",
    "mul r10, r10, r11",
    "mul r9, r9, r11",
    "add r4, r4, r10",
    "sub r6, r6, r10",
    "add r10, r4, r9",
    "sub r10, r10, #1",
    "eor r10, r10, r4",
    // The bits to shift out, by whole bytes: up to 32, for which there is nothing left of a register.
    "clz r10, r10",
    "rsb r5, r9, #0",
    "bic r10, r10, #7",
    "rsb r9, r10, #32",
    "lsl r6, r6, r10",
    "lsr r12, r12, r9",
    "lsl r4, r4, r10",
    "orr r6, r6, r12",
    "lsl r5, r5, r10",
    "add r2, r2, r10, lsr #3",
    "mvn r5, r5",
    "b 5f",
    // The range has become too small for the table: from here on the value is whole again.
    "4:",
    "cmp r10, #0",
    "beq 8f",
    "mov r6, r12",
    "ldr r12, [r2, #4]!",
    "mov r4, #0",
    "mov r5, #-1",
    "udiv r11, r5, r10",
    "rev r12, r12",
    "b 3b",
    "5:",
    ".endm",
    ".macro barfoo_fast name, two",
    ".p2align 5",
    ".globl \\name",
    ".hidden \\name",
    ".type \\name, %function",
    ".thumb_func",
    "\\name:",
    "push {{r0, r1, r4-r11, lr}}",
    "ldmia r0, {{r0-r8}}",
    "2:",
    "barfoo_fast_byte r7",
    ".if \\two",
    "barfoo_fast_byte r8",
    ".endif",
    "ldr r9, [sp, #4]",
    "subs r9, r9, #1",
    "str r9, [sp, #4]",
    "bne 2b",
    "mov r9, #1",
    "b 7f",
    "8:",
    "mov r9, #0",
    "7:",
    "ldr r10, [sp]",
    "stmia r10, {{r0-r8}}",
    "mov r0, r9",
    "add sp, sp, #8",
    "pop {{r4-r11, pc}}",
    ".size \\name, . - \\name",
    ".endm",
    "barfoo_fast barfoo_dsd_fast_1, 0",
    "barfoo_fast barfoo_dsd_fast_2, 1",
    ".purgem barfoo_fast",
    ".purgem barfoo_fast_byte",
    ".popsection",
);
