//! Reading Rice codes in assembly for 64-bit ARM, several from each load.
//!
//! The next bytes are loaded from where a group of codes begins, so that nothing is kept from one group to the
//! next but that place. Two groups are worked on at a time, the second one while the first one's values are put
//! together.
use std::arch::naked_asm;

/// Reads codes with parameter `k`, at most `MOST_K`, from bit `at` of `data` on into `out`, for as long as
/// none is long and the data's end isn't near. Gives how many, and where the next bit is.
pub(crate) fn read(data: &[u8], at: usize, out: &mut [i32], k: u32) -> (usize, usize) {
    assert!(k <= MOST_K);
    // Eight bytes can be loaded where a bit before this is.
    let Some(end) = data.len().checked_sub(7) else { return (0, at) };
    let run = match k {
        0..=8 => fours,
        9..=13 => threes,
        _ => twos,
    };
    // SAFETY: it writes no more than there is room for, and loads only from before `end`.
    let r = unsafe { run(out.as_mut_ptr(), out.len(), data.as_ptr(), at, k, end * 8) };
    (out.len() - r.left, r.at)
}

pub(crate) const MOST_K: u32 = 22;

/// Whether to read with this: the large cores are as fast with the loops in Rust, or a little faster.
#[inline]
pub(crate) fn wanted() -> bool {
    #[cfg(test)]
    if ALWAYS.get() {
        return true;
    }
    super::in_order_lately()
}
#[cfg(test)]
thread_local! {
    /// For the tests, on whatever core they run.
    pub(crate) static ALWAYS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[repr(C)]
struct Read {
    left: usize,
    at: usize,
}

/// A function that reads `$n` codes at a time, two groups of `$group`, and those left over, or among which there is
/// a long one, one by one.
///
/// x0 is where the values go, x1 how many are left, x2 the data, x3 the next bit, w4 the bits of a code after its
/// zeros, w5 how far down these go, w6 what the first of them, which is always set, stands for then, w7 `w4` for
/// a whole group, x8 and x5 the ends for two groups and for one code, w17 how many bits are sure to be there.
macro_rules! reader {
    ($name:ident, $group:literal, $n:literal, $bytes:literal, $kept:literal: $($line:literal)*) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name(out: *mut i32, left: usize, data: *const u8, at: usize, k: u32, end: usize) -> Read {
            naked_asm!(
                // A group's codes, if they are too long, can be taken to have 64 zeros each: so far may the
                // second load be from the first, and still in the data.
                "subs x8, x5, #400",
                "csel x8, x8, xzr, hs",
                "mov x16, x5",
                "mov w17, #57",
                "mov w9, #1",
                "mov w10, #63",
                "lsl w6, w9, w4",
                "sub w5, w10, w4",
                "add w4, w4, #1",
                concat!("mov w7, #", $group),
                "mul w7, w4, w7",
                "str x16, [sp, #-16]!",
                ".p2align 4",
                "2:",
                concat!("subs x1, x1, #", $n),
                "ccmp x3, x8, #2, hs",
                "b.hs 5f",
                $($line,)*
                concat!("add x0, x0, #", $bytes),
                "b 2b",
                "3:",
                concat!("mov x3, ", $kept),
                concat!("add x1, x1, #", $n),
                concat!("mov w13, #", $n),
                "b 6f",
                "5:",
                concat!("add x1, x1, #", $n),
                "mov x13, x1",
                "cbz x1, 9f",
                "6:",
                "mov w7, w4",
                "ldr x14, [sp]",
                "4:",
                "cmp x3, x14",
                "b.hs 9f",
                "lsr x9, x3, #3",
                "and w10, w3, #7",
                "ldr x11, [x2, x9]",
                "rev x11, x11",
                "lsl x11, x11, x10",
                "clz x12, x11",
                "lsl x11, x11, x12",
                "add w9, w7, w12",
                "lsr x10, x11, x5",
                "cmp w9, #57",
                "madd w10, w12, w6, w10",
                "b.hi 9f",
                "add x3, x3, x9",
                "sub w10, w10, w6",
                "sbfx w11, w10, #0, #1",
                "eor w10, w11, w10, lsr #1",
                "str w10, [x0, #0]",
                "add x0, x0, #4",
                "sub x1, x1, #1",
                "subs x13, x13, #1",
                "b.ne 4b",
                concat!("mov w7, #", $group),
                "mul w7, w4, w7",
                "cbnz x1, 2b",
                "9:",
                "add sp, sp, #16",
                "mov x0, x1",
                "mov x1, x3",
                "ret",
            )
        }
    };
}

// The order of the instructions was found by a program, which had the best of several hundred run on a Cortex-A55.
reader! { fours, 4, 8, 32, "x11":
    "lsr x9, x3, #3"
    "and w10, w3, #7"
    "ldr x12, [x2, x9]"
    "rev x12, x12"
    "lsl x12, x12, x10"
    "clz x13, x12"
    "lsl x12, x12, x13"
    "add w14, w7, w13"
    "lsr x15, x12, x5"
    "lsl x12, x12, x4"
    "clz x16, x12"
    "mov x11, x3"
    "madd w15, w13, w6, w15"
    "add w14, w14, w16"
    "lsl x12, x12, x16"
    "lsr x9, x12, x5"
    "lsl x12, x12, x4"
    "clz x10, x12"
    "sub w15, w15, w6"
    "madd w9, w16, w6, w9"
    "lsl x12, x12, x10"
    "add w14, w14, w10"
    "lsr x13, x12, x5"
    "lsl x12, x12, x4"
    "clz x16, x12"
    "madd w13, w10, w6, w13"
    "add w14, w14, w16"
    "lsl x12, x12, x16"
    "add x3, x3, x14"
    "cmp w14, #57"
    "lsr x10, x12, x5"
    "sub w13, w13, w6"
    "lsr x12, x3, #3"
    "sub w9, w9, w6"
    "madd w10, w16, w6, w10"
    "ldr x16, [x2, x12]"
    "sbfx w14, w9, #0, #1"
    "eor w9, w14, w9, lsr #1"
    "sbfx w12, w15, #0, #1"
    "sub w10, w10, w6"
    "rev x16, x16"
    "eor w15, w12, w15, lsr #1"
    "and w14, w3, #7"
    "lsl x16, x16, x14"
    "clz x14, x16"
    "sbfx w12, w13, #0, #1"
    "stp w15, w9, [x0, #0]"
    "lsl x16, x16, x14"
    "sbfx w9, w10, #0, #1"
    "eor w13, w12, w13, lsr #1"
    "lsr x15, x16, x5"
    "lsl x16, x16, x4"
    "eor w10, w9, w10, lsr #1"
    "madd w15, w14, w6, w15"
    "clz x12, x16"
    "stp w13, w10, [x0, #8]"
    "add w9, w7, w14"
    "lsl x16, x16, x12"
    "add w9, w9, w12"
    "sub w15, w15, w6"
    "lsr x13, x16, x5"
    "lsl x16, x16, x4"
    "clz x14, x16"
    "sbfx w10, w15, #0, #1"
    "madd w13, w12, w6, w13"
    "lsl x16, x16, x14"
    "add w9, w9, w14"
    "lsr x12, x16, x5"
    "eor w15, w10, w15, lsr #1"
    "lsl x16, x16, x4"
    "clz x10, x16"
    "madd w12, w14, w6, w12"
    "lsl x16, x16, x10"
    "add w9, w9, w10"
    "lsr x14, x16, x5"
    "add x3, x3, x9"
    "sub w13, w13, w6"
    "madd w14, w10, w6, w14"
    "sbfx w16, w13, #0, #1"
    "sub w12, w12, w6"
    "ccmp w9, w17, #2, ls"
    "eor w13, w16, w13, lsr #1"
    "b.hi 3f"
    "sub w14, w14, w6"
    "stp w15, w13, [x0, #16]"
    "sbfx w10, w14, #0, #1"
    "sbfx w9, w12, #0, #1"
    "eor w14, w10, w14, lsr #1"
    "eor w12, w9, w12, lsr #1"
    "stp w12, w14, [x0, #24]"
}
reader! { threes, 3, 6, 24, "x10":
    "lsr x9, x3, #3"
    "mov x10, x3"
    "and w11, w3, #7"
    "ldr x12, [x2, x9]"
    "rev x12, x12"
    "lsl x12, x12, x11"
    "clz x13, x12"
    "lsl x12, x12, x13"
    "add w14, w7, w13"
    "lsr x15, x12, x5"
    "lsl x12, x12, x4"
    "clz x16, x12"
    "madd w15, w13, w6, w15"
    "add w14, w14, w16"
    "lsl x12, x12, x16"
    "lsr x9, x12, x5"
    "sub w15, w15, w6"
    "lsl x12, x12, x4"
    "clz x11, x12"
    "add w14, w14, w11"
    "madd w9, w16, w6, w9"
    "lsl x12, x12, x11"
    "add x3, x3, x14"
    "lsr x13, x12, x5"
    "lsr x16, x3, #3"
    "madd w13, w11, w6, w13"
    "sbfx w12, w15, #0, #1"
    "sub w9, w9, w6"
    "ldr x16, [x2, x16]"
    "sub w13, w13, w6"
    "sbfx w11, w9, #0, #1"
    "cmp w14, #57"
    "and w14, w3, #7"
    "eor w9, w11, w9, lsr #1"
    "rev x16, x16"
    "eor w15, w12, w15, lsr #1"
    "lsl x16, x16, x14"
    "clz x12, x16"
    "sbfx w11, w13, #0, #1"
    "stp w15, w9, [x0, #0]"
    "lsl x16, x16, x12"
    "eor w13, w11, w13, lsr #1"
    "lsr x14, x16, x5"
    "add w9, w7, w12"
    "lsl x16, x16, x4"
    "clz x15, x16"
    "madd w14, w12, w6, w14"
    "add w9, w9, w15"
    "lsl x16, x16, x15"
    "lsr x11, x16, x5"
    "sub w14, w14, w6"
    "lsl x16, x16, x4"
    "clz x12, x16"
    "madd w11, w15, w6, w11"
    "add w9, w9, w12"
    "lsl x16, x16, x12"
    "ccmp w9, w17, #2, ls"
    "lsr x15, x16, x5"
    "sub w11, w11, w6"
    "madd w15, w12, w6, w15"
    "add x3, x3, x9"
    "sbfx w16, w14, #0, #1"
    "b.hi 3f"
    "sbfx w12, w11, #0, #1"
    "eor w14, w16, w14, lsr #1"
    "sub w15, w15, w6"
    "stp w13, w14, [x0, #8]"
    "sbfx w9, w15, #0, #1"
    "eor w11, w12, w11, lsr #1"
    "eor w15, w9, w15, lsr #1"
    "stp w11, w15, [x0, #16]"
}
reader! { twos, 2, 4, 16, "x11":
    "lsr x9, x3, #3"
    "mov x11, x3"
    "ldr x12, [x2, x9]"
    "and w10, w3, #7"
    "rev x12, x12"
    "lsl x12, x12, x10"
    "clz x13, x12"
    "lsl x12, x12, x13"
    "add w14, w7, w13"
    "lsr x15, x12, x5"
    "lsl x12, x12, x4"
    "clz x16, x12"
    "madd w15, w13, w6, w15"
    "lsl x12, x12, x16"
    "add w14, w14, w16"
    "add x3, x3, x14"
    "lsr x9, x12, x5"
    "lsr x10, x3, #3"
    "and w13, w3, #7"
    "madd w9, w16, w6, w9"
    "sub w15, w15, w6"
    "ldr x12, [x2, x10]"
    "sbfx w16, w15, #0, #1"
    "cmp w14, #57"
    "sub w9, w9, w6"
    "eor w15, w16, w15, lsr #1"
    "rev x12, x12"
    "sbfx w10, w9, #0, #1"
    "lsl x12, x12, x13"
    "clz x14, x12"
    "eor w9, w10, w9, lsr #1"
    "add w16, w7, w14"
    "lsl x12, x12, x14"
    "lsr x13, x12, x5"
    "lsl x12, x12, x4"
    "clz x10, x12"
    "madd w13, w14, w6, w13"
    "add w16, w16, w10"
    "lsl x12, x12, x10"
    "lsr x14, x12, x5"
    "sub w13, w13, w6"
    "madd w14, w10, w6, w14"
    "sbfx w12, w13, #0, #1"
    "stp w15, w9, [x0, #0]"
    "eor w13, w12, w13, lsr #1"
    "sub w14, w14, w6"
    "ccmp w16, w17, #2, ls"
    "add x3, x3, x16"
    "b.hi 3f"
    "sbfx w10, w14, #0, #1"
    "eor w14, w10, w14, lsr #1"
    "stp w13, w14, [x0, #8]"
}
