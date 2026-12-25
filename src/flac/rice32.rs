//! Reading Rice codes in assembly for 32-bit ARM, four at a time.
//!
//! The next word is loaded from where each code begins. A window that is kept, as elsewhere, would need 64
//! bits, whose shifts are several instructions each.

/// Reads codes with parameter `k`, at most `MOST_K`, from bit `at` of `data` on into `out`, for as long as
/// none is long and the data's end isn't near. Gives how many, and where the next bit is.
pub(crate) fn read(data: &[u8], at: usize, out: &mut [i32], k: u32) -> (usize, usize) {
    assert!(k <= MOST_K);
    let last = data.len().saturating_sub(GROUP);
    let mut s = State { data: data.as_ptr(), at, last: last * 8, k, longer: k + 1, down: 32 - k, zeros: WHOLE - 1 - k };
    // SAFETY: it begins a group only before `last`, and the codes of one take `GROUP` bytes less eight.
    let left = unsafe { barfoo_flac_rice(out.as_mut_ptr(), out.len() / 4, &mut s) };
    ((out.len() / 4 - left) * 4, s.at)
}

/// How many bits are sure to be there wherever a word is loaded.
const WHOLE: u32 = 25;
pub(crate) const MOST_K: u32 = WHOLE - 3;
/// Whether to read with this.
pub(crate) fn wanted() -> bool {
    true
}
/// More bytes than four codes take and are read from.
const GROUP: usize = 4 * WHOLE as usize / 8 + 8;

#[repr(C)]
struct State {
    data: *const u8,
    at: usize,
    last: usize,
    k: u32,
    longer: u32,
    down: u32,
    /// The most zeros a code may begin with.
    zeros: u32,
}

extern "C" {
    /// Gives how many of the `groups` are left.
    fn barfoo_flac_rice(out: *mut i32, groups: usize, s: *mut State) -> usize;
}

// r0 is where the values go, r1 how many groups are left, r2 the data, r3 the next bit, r4 `k`, r5 `longer`,
// r6 `down` and r7 `zeros`. The order of the instructions was found by a program, to leave the least time
// unused on a Cortex-A55, by the times they take.
std::arch::global_asm!(
    ".pushsection .text.barfoo_flac_rice, \"ax\", %progbits",
    ".syntax unified",
    ".arm",
    ".p2align 5",
    ".globl barfoo_flac_rice",
    ".hidden barfoo_flac_rice",
    ".type barfoo_flac_rice, %function",
    "barfoo_flac_rice:",
    "push {{r2, r3, r4-r11, lr}}",
    "ldmia r2, {{r2-r8}}",
    "mov r9, r4",
    "mov r4, r5",
    "mov r5, r6",
    "mov r6, r7",
    "mov r7, r8",
    "cmp r1, #0",
    "beq 4f",
    "2:",
    "cmp r3, r9",
    "bhs 4f",
    // Where the group begins, in case a code in it is too long.
    "str r3, [sp, #4]",
    "and r8, r3, #7",
    "lsr r10, r3, #3",
    "add r3, r3, r5",
    "ldr r10, [r2, r10]",
    "rev r10, r10",
    "lsl r10, r10, r8",
    "clz r8, r10",
    "lsl r10, r10, r8",
    "add r3, r3, r8",
    "lsr r11, r3, #3",
    "and r12, r3, #7",
    "add r3, r3, r5",
    "ldr r11, [r2, r11]",
    "cmp r8, r7",
    "bhi 3f",
    "rev r11, r11",
    "lsl r10, r10, #1",
    "lsr r10, r10, r6",
    "lsl r11, r11, r12",
    "orr r10, r10, r8, lsl r4",
    "clz r12, r11",
    "add r3, r3, r12",
    "lsl r11, r11, r12",
    "lsrs r10, r10, #1",
    "mvncs r10, r10",
    "str r10, [r0, #0]",
    "lsr lr, r3, #3",
    "ldr lr, [r2, lr]",
    "and r8, r3, #7",
    "cmp r12, r7",
    "bhi 3f",
    "add r3, r3, r5",
    "rev lr, lr",
    "lsl r11, r11, #1",
    "lsl lr, lr, r8",
    "lsr r11, r11, r6",
    "clz r8, lr",
    "add r3, r3, r8",
    "orr r11, r11, r12, lsl r4",
    "and r10, r3, #7",
    "lsr r12, r3, #3",
    "lsl lr, lr, r8",
    "ldr r12, [r2, r12]",
    "lsrs r11, r11, #1",
    "mvncs r11, r11",
    "str r11, [r0, #4]",
    "rev r12, r12",
    "lsl r12, r12, r10",
    "lsl lr, lr, #1",
    "lsr lr, lr, r6",
    "clz r10, r12",
    "cmp r8, r7",
    "bhi 3f",
    "orr lr, lr, r8, lsl r4",
    "lsl r12, r12, r10",
    "lsl r12, r12, #1",
    "add r3, r3, r5",
    "lsrs lr, lr, #1",
    "mvncs lr, lr",
    "str lr, [r0, #8]",
    "lsr r12, r12, r6",
    "orr r12, r12, r10, lsl r4",
    "add r3, r3, r10",
    "cmp r10, r7",
    "bhi 3f",
    "lsrs r12, r12, #1",
    "mvncs r12, r12",
    "str r12, [r0, #12]",
    "add r0, r0, #16",
    "subs r1, r1, #1",
    "bne 2b",
    "b 4f",
    "3:",
    "ldr r3, [sp, #4]",
    "4:",
    "ldr r12, [sp]",
    "mov r0, r1",
    "str r3, [r12, #4]",
    "add sp, sp, #8",
    "pop {{r4-r11, pc}}",
    ".size barfoo_flac_rice, . - barfoo_flac_rice",
    ".popsection",
);
