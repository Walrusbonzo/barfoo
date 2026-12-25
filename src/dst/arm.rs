//! The bit loop in assembly for 64-bit ARM CPUs: whole groups of `GROUP` bits. It does what the
//! loop in `stretch` does, and the tests in dst.rs check that.
//!
//! The arithmetic decoder is a chain in which each bit waits for the one before. To give the
//! CPU something else to do meanwhile, three things are woven together, instruction by
//! instruction: the arithmetic for one bit, the prediction of the next bit, which is another
//! channel's and so known already, and a quarter of adding a channel's last group to its sums.
//! CPUs that run instructions in the order given need that as much as the large ones.
//!
//! What is where:
//!   x0, x13                 the `Work`, and it plus two bytes for every step of the window
//!   x9, x10, x11, x12       the arithmetic decoder's interval, code, count of real bits and
//!                           the address of the code's next byte
//!   x14, x17                groups left; where the next finished bytes go
//!   w20 to w25              the newest bits of channels 0 to 5
//!   x26 to x30, x19         their `Tables::near1`
//!   w15, w16                the size of the largest prediction `p` tells apart; 128
//!   w4                      the probability for the bit that comes next
//!   x1 to x3, x5, x6        scratch: the prediction's, the decoder's
//!   x7, x8, v0 to v7        scratch: the sums'

use super::{ChanWork, Work, AC_HISMAX, AC_TOP, GROUP, LAGS, NEAR, SPILL, WINDOW};
use std::arch::naked_asm;
use std::mem::{offset_of, size_of};

/// A channel's `ChanWork::near` and `ChanWork::p`, placed so that one address reaches all
/// three tables: that of `near1`, the table for the older byte. The one for the newest byte is
/// indexed by it less 256, and `p` by its index plus 128; each takes one instruction to make.
/// The probabilities are shifted up by 24 here, for a multiplication of 32-bit numbers.
#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct Tables {
    near0: [i16; 256],
    near1: [i16; 256],
    p: [u32; AC_HISMAX],
}

impl Tables {
    pub fn new() -> Tables {
        Tables { near0: [0; 256], near1: [0; 256], p: [0; AC_HISMAX] }
    }

    pub fn set_near(&mut self, near: &[[i16; 256]; 2]) {
        self.near0 = near[0];
        self.near1 = near[1];
    }

    pub fn set_p(&mut self, p: &[u64; AC_HISMAX]) {
        self.p = p.map(|p| (p >> (AC_TOP - 24)) as u32);
    }
}

/// A channel's newest bits.
macro_rules! newest {
    (0) => { "w20" };
    (1) => { "w21" };
    (2) => { "w22" };
    (3) => { "w23" };
    (4) => { "w24" };
    (5) => { "w25" };
}
/// The address of its tables.
macro_rules! tables {
    (0) => { "x26" };
    (1) => { "x27" };
    (2) => { "x28" };
    (3) => { "x29" };
    (4) => { "x30" };
    (5) => { "x19" };
}

/// Where a channel's bits are at the end of a group.
macro_rules! finished {
    (0) => { "w3" };
    ($c:tt) => { newest!($c) };
}

mod small;

/// Channel `$c`'s sums at x8, and the row to add at x7: that of its last group, `$k` bits back.
macro_rules! row {
    ($c:tt, $k:tt) => {
        concat!(
            "ubfx w7, ", newest!($c), ", #", $k, ", #4\n",
            "ldr x8, [x0, #{rows} + 8*", $c, "]\n",
            "add x7, x8, x7, lsl #8\n",
            "add x8, x13, #(({sums} + ", $c, "*{sums_size} + 24) & 0xfff)\n",
            "add x8, x8, #(({sums} + ", $c, "*{sums_size} + 24) >> 12), lsl #12\n",
        )
    };
}

/// A bit of a channel; `$n` and `$k` are the channel and the step of the group of the bit after
/// it. The strings are the additions, in five parts.
macro_rules! bit {
    ($c:tt, $n:tt, $k:tt, $start:expr, $s1:expr, $s2:expr, $s3:expr, $s4:expr) => {
        concat!(
            $start,
            // Split the interval at its top four bits (rounded up by the fifth) times `p`.
            // The multiplier for 64 bits is slow enough on many CPUs to hold everything up.
            "ubfx x6, x9, #59, #1\n",
            "orr w1, ", newest!($n), ", #0xffffff00\n",
            "orr x5, x6, x9, lsr #60\n",
            "ubfx w2, ", newest!($n), ", #8, #8\n",
            "lsl w5, w5, #28\n",
            $s1,
            "umsubl x5, w5, w4, x9\n",
            "ldrsh w3, [x13, #{sums} + ", $n, "*{sums_size} + 2*", $k, "]\n",
            "ldrsh w1, [", tables!($n), ", w1, sxtw #1]\n",
            "ldrsh w2, [", tables!($n), ", w2, uxtw #1]\n",
            $s2,
            // See which side the code is on.
            "subs x6, x10, x5\n",
            "add w3, w3, w1\n",
            "sub x9, x9, x5\n",
            "add w3, w3, w2\n",
            "csel x10, x10, x6, lo\n",
            "csel x9, x5, x9, lo\n",
            // The prediction was right if the code is below the split.
            "cset w6, lo\n",
            "sxth w3, w3\n",
            "eor ", newest!($c), ", ", newest!($c), ", w6\n",
            // Renormalise.
            "clz x6, x9\n",
            // The next prediction's sign becomes the newest bit,
            "cmn w3, w3\n",
            "adc ", newest!($n), ", ", newest!($n), ", ", newest!($n), "\n",
            $s3,
            "lsl x9, x9, x6\n",
            "cneg w3, w3, hs\n",
            "lsl x10, x10, x6\n",
            // and its size gives the probability that it is wrong.
            "cmp w3, w15\n",
            "sub x11, x11, x6\n",
            "csel w3, w3, w15, lo\n",
            "orr w3, w16, w3, lsr #3\n",
            $s4,
            "ldr w4, [", tables!($n), ", w3, uxtw #2]\n",
        )
    };
}

macro_rules! part {
    // Fill the code up to at least 56 real bits. A bit uses up at most eight and looks at
    // twelve, so that lasts for six. Bits past the count are the code's own next ones, which
    // the next refill puts there again.
    (refill) => {
        "ldr x5, [x12]
        eor x6, x11, #63
        add x12, x12, x6, lsr #3
        rev x5, x5
        lsr x5, x5, x11
        orr x11, x11, #56
        orr x10, x10, x5
        "
    };
    (bit $c:tt $n:tt $k:tt {add0 $s:tt $back:tt}) => { part!(add $c $n $k row!($s, $back)) };
    (bit $c:tt $n:tt $k:tt {add1 $s:tt}) => { part!(add $c $n $k "") };
    (bit $c:tt $n:tt $k:tt {add2 $s:tt}) => { part!(add $c $n $k "") };
    (add $c:tt $n:tt $k:tt $start:expr) => {
        bit!($c, $n, $k, $start,
            "ldp q0, q1, [x7], #32\nldp q4, q5, [x8]\n",
            "ldp q2, q3, [x7], #32\nldp q6, q7, [x8, #32]\n",
            "add v0.8h, v0.8h, v4.8h\nadd v1.8h, v1.8h, v5.8h\nadd v2.8h, v2.8h, v6.8h\nadd v3.8h, v3.8h, v7.8h\n",
            "stp q0, q1, [x8], #64\nstp q2, q3, [x8, #-32]\n"
        )
    };
    // Nothing has been added to the last eight sums yet.
    (bit $c:tt $n:tt $k:tt {add3 $s:tt}) => {
        bit!($c, $n, $k, "",
            "ldp q0, q1, [x7]\nldp q4, q5, [x8]\n",
            "ldr q2, [x7, #32]\n",
            "add v0.8h, v0.8h, v4.8h\nadd v1.8h, v1.8h, v5.8h\n",
            "stp q0, q1, [x8]\nstr q2, [x8, #32]\n"
        )
    };
}

/// A function that decodes whole groups for the channels `$c`, each group as the parts listed.
macro_rules! groups {
    ($name:ident, $n:literal: ($($c:tt)*) $([$($part:tt)*])*) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name(work: *mut Work) {
            naked_asm!(
                concat!(
                    "stp x29, x30, [sp, #-96]!\n",
                    "stp x19, x20, [sp, #16]\n",
                    "stp x21, x22, [sp, #32]\n",
                    "stp x23, x24, [sp, #48]\n",
                    "stp x25, x26, [sp, #64]\n",
                    "stp x27, x28, [sp, #80]\n",
                    "ldp x9, x10, [x0, #{a}]\n",
                    "ldr x11, [x0, #{valid}]\n",
                    "ldr x12, [x0, #{next}]\n",
                    "ldr x17, [x0, #{out}]\n",
                    "ldr x13, [x0, #{at}]\n",
                    "ldr x14, [x0, #{groups}]\n",
                    "add x13, x0, x13, lsl #1\n",
                    "mov w15, #504\n",
                    "mov w16, #128\n",
                    "mov w2, #{size}\n",
                    "add x26, x0, #({tables} & 0xfff)\n",
                    "add x26, x26, #({tables} >> 12), lsl #12\n",
                    "add x27, x26, x2\n",
                    "add x28, x27, x2\n",
                    "add x29, x28, x2\n",
                    "add x30, x29, x2\n",
                    "add x19, x30, x2\n",
                    $("ldr ", newest!($c), ", [x0, #{newest} + 4*", $c, "]\n",)*
                    // The first bit's prediction. Those of the other groups' first bits are
                    // made during the last bit of the group before.
                    "orr w1, w20, #0xffffff00\n",
                    "ubfx w2, w20, #8, #8\n",
                    "ldrsh w3, [x13, #{sums}]\n",
                    "ldrsh w1, [x26, w1, sxtw #1]\n",
                    "ldrsh w2, [x26, w2, uxtw #1]\n",
                    "add w3, w3, w1\n",
                    "add w3, w3, w2\n",
                    "sxth w3, w3\n",
                    "cmn w3, w3\n",
                    "adc w20, w20, w20\n",
                    "cneg w3, w3, hs\n",
                    "cmp w3, w15\n",
                    "csel w3, w3, w15, lo\n",
                    "orr w3, w16, w3, lsr #3\n",
                    "ldr w4, [x26, w3, uxtw #2]\n",
                    ".p2align 5\n",
                    "2:\n",
                    $(part!($($part)*),)*
                    // The group's bits as samples, and every second group the finished bytes.
                    // Channel 0 has had the prediction of its next bit put in, so its bits
                    // are one place up.
                    "lsr w3, w20, #1\n",
                    $("ubfx w1, ", finished!($c), ", #0, #4\n",
                      "ldr x2, [x0, x1, lsl #3]\n",
                      "str x2, [x13, #{new_samples} + ", $c, "*{samples_size}]\n",)*
                    "tbz x13, #3, 5f\n",
                    $("strb ", finished!($c), ", [x17], #1\n",)*
                    "5:\n",
                    "ldr x1, [x0, #{last}]\n",
                    "add x13, x13, #8\n",
                    // On if there are groups left and the code for one.
                    "subs x14, x14, #1\n",
                    "ccmp x12, x1, #2, ne\n",
                    "b.ls 2b\n",
                    "lsr w20, w20, #1\n",
                    "sub x13, x13, x0\n",
                    "lsr x13, x13, #1\n",
                    "stp x9, x10, [x0, #{a}]\n",
                    "str x11, [x0, #{valid}]\n",
                    "str x12, [x0, #{next}]\n",
                    "str x17, [x0, #{out}]\n",
                    "str x13, [x0, #{at}]\n",
                    "str x14, [x0, #{groups}]\n",
                    $("str ", newest!($c), ", [x0, #{newest} + 4*", $c, "]\n",)*
                    "ldp x19, x20, [sp, #16]\n",
                    "ldp x21, x22, [sp, #32]\n",
                    "ldp x23, x24, [sp, #48]\n",
                    "ldp x25, x26, [sp, #64]\n",
                    "ldp x27, x28, [sp, #80]\n",
                    "ldp x29, x30, [sp], #96\n",
                    "ret\n",
                ),
                a = const offset_of!(Work, a),
                valid = const offset_of!(Work, valid),
                next = const offset_of!(Work, next),
                last = const offset_of!(Work, last),
                out = const offset_of!(Work, out),
                at = const offset_of!(Work, at),
                groups = const offset_of!(Work, groups),
                newest = const offset_of!(Work, near),
                rows = const offset_of!(Work, rows),
                size = const size_of::<ChanWork>(),
                tables = const TABLES,
                sums = const offset_of!(Work, sums),
                sums_size = const size_of::<[i16; WINDOW + SPILL]>(),
                new_samples = const offset_of!(Work, samples) + 2 * LAGS,
                samples_size = const size_of::<[i16; LAGS + WINDOW]>(),
            )
        }
    };
}

/// Channel 0's `Tables::near1` in `Work`.
const TABLES: usize = offset_of!(Work, ch) + offset_of!(ChanWork, arm) + offset_of!(Tables, near1);

// The parts: `[bit c n k {..}]` is channel c's bit, with the prediction for channel n's step k,
// and in the braces a quarter of adding a channel's last group to its sums, with, in the
// first quarter, how many of its bits have come after that group.
groups! { groups_2, 2: (0 1)
    [refill] [bit 0 1 0 {add0 0 1}] [bit 1 0 1 {add1 0}] [bit 0 1 1 {add2 0}]
             [bit 1 0 2 {add3 0}] [bit 0 1 2 {add0 1 2}] [bit 1 0 3 {add1 1}]
    [refill] [bit 0 1 3 {add2 1}] [bit 1 0 4 {add3 1}]
}
groups! { groups_3, 3: (0 1 2)
    [refill] [bit 0 1 0 {add0 0 1}] [bit 1 2 0 {add1 0}] [bit 2 0 1 {add2 0}]
             [bit 0 1 1 {add3 0}] [bit 1 2 1 {add0 1 2}] [bit 2 0 2 {add1 1}]
    [refill] [bit 0 1 2 {add2 1}] [bit 1 2 2 {add3 1}] [bit 2 0 3 {add0 2 3}]
             [bit 0 1 3 {add1 2}] [bit 1 2 3 {add2 2}] [bit 2 0 4 {add3 2}]
}
groups! { groups_4, 4: (0 1 2 3)
    [refill] [bit 0 1 0 {add0 0 1}] [bit 1 2 0 {add1 0}] [bit 2 3 0 {add2 0}]
             [bit 3 0 1 {add3 0}] [bit 0 1 1 {add0 1 1}] [bit 1 2 1 {add1 1}]
    [refill] [bit 2 3 1 {add2 1}] [bit 3 0 2 {add3 1}] [bit 0 1 2 {add0 2 2}]
             [bit 1 2 2 {add1 2}] [bit 2 3 2 {add2 2}] [bit 3 0 3 {add3 2}]
    [refill] [bit 0 1 3 {add0 3 3}] [bit 1 2 3 {add1 3}] [bit 2 3 3 {add2 3}]
             [bit 3 0 4 {add3 3}]
}
groups! { groups_5, 5: (0 1 2 3 4)
    [refill] [bit 0 1 0 {add0 0 1}] [bit 1 2 0 {add1 0}] [bit 2 3 0 {add2 0}]
             [bit 3 4 0 {add3 0}] [bit 4 0 1 {add0 1 1}] [bit 0 1 1 {add1 1}]
    [refill] [bit 1 2 1 {add2 1}] [bit 2 3 1 {add3 1}] [bit 3 4 1 {add0 2 2}]
             [bit 4 0 2 {add1 2}] [bit 0 1 2 {add2 2}] [bit 1 2 2 {add3 2}]
    [refill] [bit 2 3 2 {add0 3 2}] [bit 3 4 2 {add1 3}] [bit 4 0 3 {add2 3}]
             [bit 0 1 3 {add3 3}] [bit 1 2 3 {add0 4 3}] [bit 2 3 3 {add1 4}]
    [refill] [bit 3 4 3 {add2 4}] [bit 4 0 4 {add3 4}]
}
groups! { groups_6, 6: (0 1 2 3 4 5)
    [refill] [bit 0 1 0 {add0 0 1}] [bit 1 2 0 {add1 0}] [bit 2 3 0 {add2 0}]
             [bit 3 4 0 {add3 0}] [bit 4 5 0 {add0 1 1}] [bit 5 0 1 {add1 1}]
    [refill] [bit 0 1 1 {add2 1}] [bit 1 2 1 {add3 1}] [bit 2 3 1 {add0 2 2}]
             [bit 3 4 1 {add1 2}] [bit 4 5 1 {add2 2}] [bit 5 0 2 {add3 2}]
    [refill] [bit 0 1 2 {add0 3 2}] [bit 1 2 2 {add1 3}] [bit 2 3 2 {add2 3}]
             [bit 3 4 2 {add3 3}] [bit 4 5 2 {add0 4 3}] [bit 5 0 3 {add1 4}]
    [refill] [bit 0 1 3 {add2 4}] [bit 1 2 3 {add3 4}] [bit 2 3 3 {add0 5 3}]
             [bit 3 4 3 {add1 5}] [bit 4 5 3 {add2 5}] [bit 5 0 4 {add3 5}]
}

/// It leaves `Work::sums` as the version in Rust does.
pub(super) const KEEPS_SUMS: bool = true;
/// One channel alone would have nothing to weave in: its next prediction waits for its bit.
pub(super) const MIN_CHANNELS: usize = 2;
/// A group takes at most a byte of code for each of its bits, and eight are read at a time.
pub(super) const MARGIN: usize = 32;

/// Decode `work.groups` groups of `N` channels, or fewer if the code ends, but at least one.
///
/// # Safety
///
/// `work.groups` is not 0, `work.at` is a multiple of `GROUP`, and the groups end inside the
/// window. `work.next` is at or before `work.last`, both are in one buffer, and that has
/// `MARGIN` bytes from `last` on. `work.valid` is below 64. `work.out` has room for `N` bytes
/// for every group that ends a byte. `work.rows` are those of the channels' filters.
pub(super) unsafe fn decode_groups<const N: usize>(work: &mut Work) {
    // The numbers written into the code above.
    const {
        assert!(GROUP == 4 && NEAR == 16 && super::REACH == 7 * 16 + 8 && LAGS == 128 && super::AC_QSTEP == 3 && AC_HISMAX == 64);
        assert!(offset_of!(Work, table) == 0 && offset_of!(Work, v) == offset_of!(Work, a) + 8);
        assert!(offset_of!(Tables, near1) == 2 * 256 && offset_of!(Tables, p) == 4 * 256 && TABLES < 1 << 24);
        assert!(4 * super::MAX_CHANNELS + 8 <= MARGIN);
    };
    debug_assert!(work.groups > 0 && work.at as usize % GROUP == 0 && work.at as usize + work.groups as usize * GROUP <= WINDOW);
    debug_assert!(work.valid < 64 && work.next <= work.last);
    // Safety: as the caller promises.
    unsafe {
        match N {
            2 => groups_2(work),
            3 if work.small => small::groups_3(work),
            4 if work.small => small::groups_4(work),
            5 if work.small => small::groups_5(work),
            6 if work.small => small::groups_6(work),
            3 => groups_3(work),
            4 => groups_4(work),
            5 => groups_5(work),
            6 => groups_6(work),
            _ => unreachable!(),
        }
    }
}
