// The arithmetic is that of the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd), as
// in mod.rs; this way of doing it is barfoo's own.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! Blocks on 64-bit ARM.
//!
//! As in `x86`, a large core reads a row of residuals and meanwhile predicts one read `BEHIND` rows
//! earlier, all channels in vectors. A small core, which runs instructions in the order given,
//! reads a block first and then predicts it, two channels at a time.

use super::fast::{group, power, Fast, Part, WideMatrix, COLUMN, WIDE_TERMS};
use super::*;
use std::arch::aarch64::*;
use std::mem::offset_of;

/// Rows between reading and predicting on large cores.
const BEHIND: usize = 1;
/// Channels of a substream that the loops take at most.
pub const CHANNELS: usize = 8;

/// Whether to use what is here. `BARFOO_MLP=plain` forces the portable code, for testing.
pub fn usable() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| std::env::var_os("BARFOO_MLP").is_none_or(|v| v != "plain"))
}

/// Whether to do as is best on large cores.
pub fn wide() -> bool {
    !crate::flac::in_order()
}

/// `bits::table` for residuals with a certain number of low bits, by the next nine bits. The six
/// lowest bits of an entry are how many the residual takes, low ones included, and the rest is
/// what those read as a number lack to be the residual. Four bytes are enough for that up to
/// `SMALL` low bits where there is a code, and with eight the tables of six channels don't leave a small core's cache
/// room for much else.
type Codes<T> = [std::sync::OnceLock<Box<[T; 512]>>; 32];
const SMALL: u32 = 18;

/// The table for a kind and a number of low bits, up to 31. Made when first needed, as only a few
/// ever are. With entries of eight bytes if they are to be `big`.
fn codes(kind: usize, low: u32, big: bool) -> *const u8 {
    static ALL: [Codes<i32>; 4] = [const { [const { std::sync::OnceLock::new() }; 32] }; 4];
    static BIG: [Codes<i64>; 4] = [const { [const { std::sync::OnceLock::new() }; 32] }; 4];
    let entry = |i: usize| {
        let entry = bits::table(kind)[i];
        let len = entry as u32 & 63;
        ((entry as i64 >> 8) - (i as i64 >> (9 - len))) << (low + 6) | (len + low) as i64
    };
    if big {
        BIG[kind & 3][low as usize].get_or_init(|| Box::new(std::array::from_fn(entry))).as_ptr().cast()
    } else {
        // Without a code there is only the length.
        assert!(low <= SMALL || kind == 0);
        ALL[kind & 3][low as usize].get_or_init(|| Box::new(std::array::from_fn(|i| entry(i) as i32))).as_ptr().cast()
    }
}

/// What a substream's headers say, as the loops want it. `[_; 8]` is a number for each channel,
/// the substream's first one first, and with five or six the fifth and sixth again at the end.
#[repr(C, align(16))]
pub struct Plan {
    // These come first, as a load of two of them doesn't reach far.
    codes: [*const u8; CHANNELS],
    orders: [u64; 2],
    second_orders: [u64; 2],
    /// The number of bypassed bits at the start of a row, and nothing: what follows wants whole vectors.
    bypass: [u64; 2],
    mask: [i32; 8],
    quantiser: [i32; 8],
    /// Already shifted by the quantiser.
    add: [i32; 8],
    /// The coefficients, so that all sums are to be shifted by 16.
    a: [[i32; 4]; 8],
    b: [[i32; 4]; 4],
    /// Those of the fifth and sixth channels, two taps together.
    third_a: [[i32; 4]; 4],
    third_b: [[i32; 4]; 2],
    /// With seven or eight channels, those of the last four, and their orders.
    second_a: [[i32; 4]; 8],
    second_b: [[i32; 4]; 4],
    /// For large cores and for small ones.
    runs: Option<[Run; 2]>,
    /// The highest orders of each pair of channels.
    pairs: [[u8; 2]; CHANNELS / 2],
    /// What `predict_pair` wants. Only this is made for small cores, and only the coefficients
    /// above for large ones.
    small: [[[i32; 2]; 15]; CHANNELS / 2],
    wide: bool,
}

/// Rows of a pair of channels, the block before's last ones first. A multiple of 64 bytes.
const PAIR: usize = MAX_UNIT + 16;

/// What the loops read and predict. Until a row is predicted `outputs` holds its residuals. For
/// large cores a row's channels are side by side, `row` bytes of them, but seven or eight have two
/// places, for four each; for small ones each pair of channels has its own, `PAIR` rows of eight
/// bytes. Eight rows of the block before come first in all.
#[repr(C, align(64))]
pub struct Work {
    outputs: [[i32; 8]; PAIR],
    errors: [[i32; 8]; PAIR],
    /// The window with the row's bypassed bits on top.
    aside: [[u64; 4]; MAX_UNIT + 2],
}

/// Bytes of a row in `Work`'s arrays, by the number of channels.
const fn row(n: usize) -> usize {
    match n {
        1 | 2 => 8,
        3 | 4 | 7 | 8 => 16,
        _ => 32,
    }
}

/// How many channels are predicted at once.
const fn at_once(n: usize) -> usize {
    if n > 6 { 4 } else { n }
}

/// The last eight rows of `Work::outputs` and `Work::errors` of a substream's last block, as large
/// cores have them or as small ones do.
pub struct Past {
    rows: [[i32; 8]; 16],
    wide: bool,
}

const READ: usize = 1;
const PREDICT: usize = 2;
const BOTH: usize = READ | PREDICT;

/// Where reading is.
struct Place {
    /// The next byte to load.
    data: *const u8,
    /// Bits to come, left-aligned: `left` of them, and those after are right too, or zero.
    window: u64,
    left: u64,
}

/// Read channel `$c`, whose entry of the table is in `$entry`. `$w` is the window and `$next` where
/// the next one goes, x4 the number of bits in it, x5 the next nine bits and x7 the next bytes.
/// Shifts take their count modulo 64, so the negative of a length moves that many bits down, and
/// only the lowest bits of x4 count.
///
/// The next entry is loaded, into `$then`, before the rest of this residual's work, which fills
/// the time until it is there.
macro_rules! read {
    ($c:literal, $entry:literal, $w:literal, $next:literal, $codes:literal, $then:literal) => {
        concat!("
            .if ", $c, " < {N}
            .set LAST, (", $c, " + 1 == {N})
            lsl ", $next, ", ", $w, ", ", $entry, "
            neg x8, ", $entry, "
            .if LAST && {BYPASS}
            lsl x5, ", $next, ", x24
            lsr x5, x5, #55
            .else
            lsr x5, ", $next, ", #55
            .endif
            sub x4, x4, ", $entry, "
            .if LAST || ((", $c, " + 1) % {GROUP} == 0)
            rev x7, x7
            ubfx x9, x4, #3, #3
            .if ({LOOK} == 0) && (LAST == 0)
            ldrsw ", $then, ", [", $codes, ", x5, lsl #2]
            .elseif ({LOOK} == 0) && ({N} % 2 == 0)
            ldrsw x6, [x10, x5, lsl #2]
            .endif
            sub x2, x2, x9
            lsr x9, x7, x4
            lsr x8, ", $w, ", x8
            ldr x7, [x2], #7
            add x8, x8, ", $entry, ", asr #6
            .if ({LOOK} == 0) && LAST && ({N} % 2 == 1)
            ldrsw x6, [x10, x5, lsl #2]
            .endif
            .if LAST
            orr x3, ", $next, ", x9
            .else
            orr ", $next, ", ", $next, ", x9
            .endif
            str w8, [x0, #{OUTPUTS} + {CHANNEL", $c, "}]
            .if {LOOK} && (LAST == 0)
            lsr x5, ", $next, ", #55
            .endif
            orr x4, x4, #56
            .if {LOOK} && (LAST == 0)
            ldr ", $then, ", [", $codes, ", x5, lsl #3]
            .endif
            .else
            lsr x8, ", $w, ", x8
            ldrsw ", $then, ", [", $codes, ", x5, lsl #2]
            add x8, x8, ", $entry, ", asr #6
            str w8, [x0, #{OUTPUTS} + {CHANNEL", $c, "}]
            .endif
            .endif
        ")
    };
}

/// Read a row, and what is needed for it before the first one.
macro_rules! read_row {
    () => {
        concat!(
            read!("0", "x6", "x3", "x27", "x11", "x16"),
            read!("1", "x16", "x27", "x3", "x12", "x6"),
            read!("2", "x6", "x3", "x27", "x13", "x16"),
            read!("3", "x16", "x27", "x3", "x14", "x6"),
            read!("4", "x6", "x3", "x27", "x15", "x16"),
            read!("5", "x16", "x27", "x3", "x17", "x6"),
            read!("6", "x6", "x3", "x27", "x20", "x16"),
            read!("7", "x16", "x27", "x3", "x10", "x6"),
            "
            .if {BYPASS}
            str x3, [x0, #{ASIDE} + {ROW}]
            sub x4, x4, x24
            lsl x3, x3, x24
            .endif
            .if {LOOK}
            lsr x5, x3, #55
            ldr x6, [x10, x5, lsl #3]
            .endif
            "
        )
    };
}
macro_rules! read_first {
    () => {
        "
            ldp x10, x11, [x9, #{CODES}]
            ldp x12, x13, [x9, #{CODES} + 16]
            ldp x14, x15, [x9, #{CODES} + 32]
            .if {N} > 6
            ldp x17, x20, [x9, #{CODES} + 48]
            .endif
            ldr x24, [x9, #{BYPASSED}]
            lsr x5, x3, #55
            ldr x7, [x2], #7
            .if {LOOK}
            ldr x6, [x10, x5, lsl #3]
            .else
            ldrsw x6, [x10, x5, lsl #2]
            .endif
        "
    };
}

/// Add a tap to the sums in v0 to v2: `$past` rows `$back` before, times `$coeff` and for the
/// fifth and sixth channels `$third`, whose lower or upper half it is.
macro_rules! tap {
    ($past:literal, $back:literal, $coeff:literal, $third:literal, $half:literal, $lanes:literal) => {
        concat!("
            .if {P} <= 2
            ldr d7, [x0, #{", $past, "} - {BACK} - {ROW}*", $back, "]
            .else
            ldr q7, [x0, #{", $past, "} - {BACK} - {ROW}*", $back, "]
            .endif
            smlal v0.2d, v7.2s, ", $coeff, ".2s
            .if {P} > 2
            smlal2 v1.2d, v7.4s, ", $coeff, ".4s
            .endif
            .if {P} > 4
            ldr q7, [x0, #{", $past, "} - {BACK} - {ROW}*", $back, " + 16]
            smlal", $half, " v2.2d, v7.", $lanes, ", ", $third, ".", $lanes, "
            .endif
        ")
    };
}

/// The same for the newest row, which is in registers: `$v` and `$w` for the fifth and sixth
/// channels.
macro_rules! newest {
    ($v:literal, $w:literal, $coeff:literal, $third:literal) => {
        concat!("
            smlal v0.2d, ", $v, ".2s, ", $coeff, ".2s
            .if {P} > 2
            smlal2 v1.2d, ", $v, ".4s, ", $coeff, ".4s
            .endif
            .if {P} > 4
            smlal v2.2d, ", $w, ".2s, ", $third, ".2s
            .endif
        ")
    };
}

/// For large cores: go through the rows `from` to `to`, not none, of a substream of `N` channels.
///
/// Of seven or eight channels only four are predicted, the `SECOND` four or the first.
///
/// The newest outputs are multiplied last, as a row can't end before that, and by then the sums
/// of the others are there.
///
/// # Safety
/// `plan` made for `N`, `GROUP` and `BYPASS`, and readable bytes for all residuals.
unsafe fn rows<const N: usize, const GROUP: usize, const BYPASS: bool, const WHAT: usize, const SECOND: bool>(plan: &Plan, work: *mut Work, from: usize, to: usize, at: &mut Place) {
    let work = work.cast::<u8>();
    std::arch::asm!(
        concat!("
            .if {WHAT} & 2
            adr x6, 90f
            ldp x25, x26, [x9, #{ORDERS}]
            ldrsw x7, [x6, x25, lsl #2]
            add x25, x6, x7
            add x8, x6, #36
            ldrsw x7, [x8, x26, lsl #2]
            cmp x26, #0
            add x26, x6, x7
            csel x26, x25, x26, eq
            b 91f
            .p2align 2
            90:
            .long 71f - 90b, 71f - 90b, 72f - 90b, 73f - 90b, 74f - 90b, 75f - 90b, 76f - 90b, 77f - 90b, 78f - 90b
            .long 61f - 90b, 61f - 90b, 62f - 90b, 63f - 90b, 64f - 90b
            91:
            ldp q8, q9, [x9, #{MASK}]
            ldp q10, q11, [x9, #{QUANTISER}]
            ldp q12, q13, [x9, #{ADD}]
            ldp q16, q17, [x9, #{A}]
            ldp q18, q19, [x9, #{A} + 32]
            ldp q20, q21, [x9, #{A} + 64]
            ldp q22, q23, [x9, #{A} + 96]
            ldp q24, q25, [x9, #{B}]
            ldp q26, q27, [x9, #{B} + 32]
            ldp q28, q29, [x9, #{THIRD_A}]
            ldp q30, q31, [x9, #{THIRD_A} + 32]
            ldp q14, q15, [x9, #{THIRD_B}]
            .if {P} <= 2
            ldr d3, [x0, #{OUTPUTS} - {BACK} - {ROW}]
            ldr d5, [x0, #{ERRORS} - {BACK} - {ROW}]
            .else
            ldr q3, [x0, #{OUTPUTS} - {BACK} - {ROW}]
            ldr q5, [x0, #{ERRORS} - {BACK} - {ROW}]
            .endif
            .if {P} > 4
            ldr q4, [x0, #{OUTPUTS} - {BACK} - {ROW} + 16]
            ldr q6, [x0, #{ERRORS} - {BACK} - {ROW} + 16]
            .endif
            .endif
            .if {WHAT} & 1
            ", read_first!(), "
            .endif
            .p2align 4
            2:
            .if {WHAT} & 1
            ", read_row!(), "
            .endif
            .if {WHAT} & 2
            movi v0.2d, #0
            .if {P} > 2
            movi v1.2d, #0
            .endif
            .if {P} > 4
            movi v2.2d, #0
            .endif
            br x26
            64:
            ", tap!("ERRORS", "4", "v27", "v15", "2", "4s"), "
            63:
            ", tap!("ERRORS", "3", "v26", "v15", "", "2s"), "
            62:
            ", tap!("ERRORS", "2", "v25", "v14", "2", "4s"), "
            61:
            ", newest!("v5", "v6", "v24", "v14"), "
            br x25
            78:
            ", tap!("OUTPUTS", "8", "v23", "v31", "2", "4s"), "
            77:
            ", tap!("OUTPUTS", "7", "v22", "v31", "", "2s"), "
            76:
            ", tap!("OUTPUTS", "6", "v21", "v30", "2", "4s"), "
            75:
            ", tap!("OUTPUTS", "5", "v20", "v30", "", "2s"), "
            74:
            ", tap!("OUTPUTS", "4", "v19", "v29", "2", "4s"), "
            73:
            ", tap!("OUTPUTS", "3", "v18", "v29", "", "2s"), "
            72:
            ", tap!("OUTPUTS", "2", "v17", "v28", "2", "4s"), "
            71:
            ", newest!("v3", "v4", "v16", "v28"), "
            shrn v0.2s, v0.2d, #16
            .if {P} > 2
            shrn2 v0.4s, v1.2d, #16
            ldr q3, [x0, #{OUTPUTS} - {BACK}]
            .else
            ldr d3, [x0, #{OUTPUTS} - {BACK}]
            .endif
            ushl v3.4s, v3.4s, v10.4s
            and v7.16b, v0.16b, v8.16b
            add v3.4s, v3.4s, v12.4s
            add v3.4s, v3.4s, v7.4s
            sub v5.4s, v3.4s, v0.4s
            .if {P} > 2
            str q3, [x0, #{OUTPUTS} - {BACK}]
            str q5, [x0, #{ERRORS} - {BACK}]
            .else
            str d3, [x0, #{OUTPUTS} - {BACK}]
            str d5, [x0, #{ERRORS} - {BACK}]
            .endif
            .if {P} > 4
            shrn v2.2s, v2.2d, #16
            ldr d4, [x0, #{OUTPUTS} - {BACK} + 16]
            ushl v4.2s, v4.2s, v11.2s
            and v7.8b, v2.8b, v9.8b
            add v4.2s, v4.2s, v13.2s
            add v4.2s, v4.2s, v7.2s
            sub v6.2s, v4.2s, v2.2s
            dup v4.2d, v4.d[0]
            dup v6.2d, v6.d[0]
            str q4, [x0, #{OUTPUTS} - {BACK} + 16]
            str q6, [x0, #{ERRORS} - {BACK} + 16]
            .endif
            .endif
            add x0, x0, #{ROW}
            cmp x0, x1
            b.ne 2b
        "),
        N = const N,
        P = const at_once(N),
        GROUP = const if GROUP == 0 { 1 } else { GROUP },
        // Then the tables have large entries too.
        LOOK = const (GROUP == 0) as usize,
        BYPASS = const BYPASS as usize,
        WHAT = const WHAT,
        ROW = const row(N),
        BACK = const if WHAT == BOTH { BEHIND * row(N) } else { 0 },
        CHANNEL0 = const 0,
        CHANNEL1 = const 4,
        CHANNEL2 = const 8,
        CHANNEL3 = const 12,
        CHANNEL4 = const if N > 6 { 16 * PAIR } else { 16 },
        CHANNEL5 = const if N > 6 { 16 * PAIR } else { 16 } + 4,
        CHANNEL6 = const 16 * PAIR + 8,
        CHANNEL7 = const 16 * PAIR + 12,
        CODES = const offset_of!(Plan, codes),
        BYPASSED = const offset_of!(Plan, bypass),
        ORDERS = const if SECOND { offset_of!(Plan, second_orders) } else { offset_of!(Plan, orders) },
        MASK = const offset_of!(Plan, mask) + if SECOND { 16 } else { 0 },
        QUANTISER = const offset_of!(Plan, quantiser) + if SECOND { 16 } else { 0 },
        ADD = const offset_of!(Plan, add) + if SECOND { 16 } else { 0 },
        A = const if SECOND { offset_of!(Plan, second_a) } else { offset_of!(Plan, a) },
        B = const if SECOND { offset_of!(Plan, second_b) } else { offset_of!(Plan, b) },
        THIRD_A = const offset_of!(Plan, third_a),
        THIRD_B = const offset_of!(Plan, third_b),
        OUTPUTS = const offset_of!(Work, outputs) + 8 * row(N) + if SECOND { 16 * PAIR } else { 0 },
        ERRORS = const offset_of!(Work, errors) + 8 * row(N) + if SECOND { 16 * PAIR } else { 0 },
        ASIDE = const offset_of!(Work, aside),
        inout("x0") work.add(from * row(N)) => _,
        in("x1") work.add(to * row(N)),
        inout("x2") at.data,
        inout("x3") at.window,
        inout("x4") at.left,
        out("x5") _, out("x6") _, out("x7") _, out("x8") _,
        inout("x9") plan => _,
        out("x10") _, out("x11") _, out("x12") _, out("x13") _, out("x14") _, out("x15") _,
        out("x16") _, out("x17") _, out("x20") _, out("x24") _, out("x25") _, out("x26") _, out("x27") _,
        out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _,
        out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
        out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _, out("v22") _, out("v23") _,
        out("v24") _, out("v25") _, out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _, out("v31") _,
        options(nostack),
    );
    if WHAT & READ != 0 {
        // The loop has the next bytes already.
        at.data = at.data.sub(7);
    }
}

/// For small cores: read `count` rows, not none, of a substream of `N` channels.
///
/// # Safety
/// As for `rows`.
unsafe fn read_rows<const N: usize, const GROUP: usize, const BYPASS: bool>(plan: &Plan, work: *mut Work, count: usize, at: &mut Place) {
    let work = work.cast::<u8>();
    std::arch::asm!(
        concat!(read_first!(), "
            .p2align 4
            2:
            ", read_row!(), "
            add x0, x0, #8
            cmp x0, x1
            b.ne 2b
        "),
        N = const N,
        GROUP = const if GROUP == 0 { 1 } else { GROUP },
        // Then the tables have large entries too.
        LOOK = const (GROUP == 0) as usize,
        BYPASS = const BYPASS as usize,
        ROW = const 8,
        CHANNEL0 = const 0,
        CHANNEL1 = const 4,
        CHANNEL2 = const 8 * PAIR,
        CHANNEL3 = const 8 * PAIR + 4,
        CHANNEL4 = const 16 * PAIR,
        CHANNEL5 = const 16 * PAIR + 4,
        CHANNEL6 = const 24 * PAIR,
        CHANNEL7 = const 24 * PAIR + 4,
        CODES = const offset_of!(Plan, codes),
        BYPASSED = const offset_of!(Plan, bypass),
        OUTPUTS = const offset_of!(Work, outputs) + 64,
        ASIDE = const offset_of!(Work, aside),
        inout("x0") work => _,
        in("x1") work.add(count * 8),
        inout("x2") at.data,
        inout("x3") at.window,
        inout("x4") at.left,
        out("x5") _, out("x6") _, out("x7") _, out("x8") _,
        inout("x9") plan => _,
        out("x10") _, out("x11") _, out("x12") _, out("x13") _, out("x14") _, out("x15") _,
        out("x16") _, out("x17") _, out("x20") _, out("x24") _, out("x27") _,
        options(nostack),
    );
    at.data = at.data.sub(7);
}

/// A row of `predict_pair`: `$sum` are the sums so far, of all but the newest row, and `$x` the
/// residuals shifted and with the offsets. `$other` and `$next` will be those of the next row.
/// v24 and v25 are the newest outputs and errors.
///
/// A small core adds up products in a cycle each only when nothing comes between them. A load can
/// go beside each: the one of what the same tap needs in the row after. A store can't. What waits
/// for a sum comes after the next row's.
macro_rules! pair_row {
    ($sum:literal, $x:literal, $other:literal, $next:literal) => {
        concat!("
            .if {A} >= 1
            smlal v", $sum, ".2d, v24.2s, v0.2s
            .endif
            .if {B} >= 1
            smlal v", $sum, ".2d, v25.2s, v8.2s
            .endif
            str d24, [x0, #{PREVIOUS}]
            add x0, x0, #8
            str d25, [x0, #{PREVIOUS} - 8 + {ERRORS}]
            cmp x0, x1
            .if {A} >= 2
            smull v", $other, ".2d, v24.2s, v1.2s
            .else
            movi v", $other, ".2d, #0
            .endif
            ldr d", $next, ", [x0, #{PREVIOUS} - 8 + 16]
            .if {A} >= 8
            smlal v", $other, ".2d, v23.2s, v7.2s
            ldr d23, [x0, #{PREVIOUS} - 8 - 40]
            .endif
            .if {A} >= 7
            smlal v", $other, ".2d, v22.2s, v6.2s
            ldr d22, [x0, #{PREVIOUS} - 8 - 32]
            .endif
            .if {A} >= 6
            smlal v", $other, ".2d, v21.2s, v5.2s
            ldr d21, [x0, #{PREVIOUS} - 8 - 24]
            .endif
            .if {A} >= 5
            smlal v", $other, ".2d, v20.2s, v4.2s
            ldr d20, [x0, #{PREVIOUS} - 8 - 16]
            .endif
            .if {A} >= 4
            smlal v", $other, ".2d, v19.2s, v3.2s
            ldr d19, [x0, #{PREVIOUS} - 8 - 8]
            .endif
            .if {A} >= 3
            smlal v", $other, ".2d, v18.2s, v2.2s
            ldr d18, [x0, #{PREVIOUS} - 8]
            .endif
            .if {B} >= 4
            smlal v", $other, ".2d, v17.2s, v11.2s
            ldr d17, [x0, #{PREVIOUS} - 8 + {ERRORS} - 8]
            .endif
            .if {B} >= 3
            smlal v", $other, ".2d, v16.2s, v10.2s
            ldr d16, [x0, #{PREVIOUS} - 8 + {ERRORS}]
            .endif
            .if {B} >= 2
            smlal v", $other, ".2d, v25.2s, v9.2s
            .endif
            shrn v26.2s, v", $sum, ".2d, #16
            ushl v", $next, ".2s, v", $next, ".2s, v30.2s
            and v27.8b, v26.8b, v29.8b
            bic v26.8b, v26.8b, v29.8b
            add v24.2s, v", $x, ".2s, v27.2s
            sub v25.2s, v", $x, ".2s, v26.2s
            add v", $next, ".2s, v", $next, ".2s, v31.2s
        ")
    };
}

/// For small cores: predict `count` rows, not none, of a pair of channels whose filters have
/// orders up to `A` and `B`. `coeffs` are the mask, quantiser, offset, the eight coefficients for
/// outputs and the four for errors.
///
/// # Safety
/// `outputs` and `errors` begin with the eight rows before, and there is a row to read after the
/// last.
unsafe fn predict_pair<const A: usize, const B: usize>(coeffs: &[[i32; 2]; 15], outputs: *mut i32, count: usize) {
    std::arch::asm!(
        concat!("
            ldp d29, d30, [x9]
            ldp d31, d0, [x9, #16]
            ldp d1, d2, [x9, #32]
            ldp d3, d4, [x9, #48]
            ldp d5, d6, [x9, #64]
            ldp d7, d8, [x9, #80]
            ldp d9, d10, [x9, #96]
            ldr d11, [x9, #112]
            // The sums for the first row, of all but the newest ones.
            movi v12.2d, #0
            ldp d23, d22, [x0]
            ldp d21, d20, [x0, #16]
            ldp d19, d18, [x0, #32]
            ldp d27, d24, [x0, #48]
            ldr d17, [x0, #{ERRORS} + 32]
            ldr d16, [x0, #{ERRORS} + 40]
            ldr d26, [x0, #{ERRORS} + 48]
            ldr d25, [x0, #{ERRORS} + 56]
            smlal v12.2d, v23.2s, v7.2s
            smlal v12.2d, v22.2s, v6.2s
            smlal v12.2d, v21.2s, v5.2s
            smlal v12.2d, v20.2s, v4.2s
            smlal v12.2d, v19.2s, v3.2s
            smlal v12.2d, v18.2s, v2.2s
            smlal v12.2d, v27.2s, v1.2s
            smlal v12.2d, v17.2s, v11.2s
            smlal v12.2d, v16.2s, v10.2s
            smlal v12.2d, v26.2s, v9.2s
            ldr d14, [x0, #64]
            ushl v14.2s, v14.2s, v30.2s
            add v14.2s, v14.2s, v31.2s
            // Those of the next row's sums that must be there before it begins.
            ldp d23, d22, [x0, #8]
            ldp d21, d20, [x0, #24]
            ldp d19, d18, [x0, #40]
            ldr d17, [x0, #{ERRORS} + 40]
            ldr d16, [x0, #{ERRORS} + 48]
            .p2align 4
            2:
            ", pair_row!("12", "14", "13", "15"), "
            b.eq 3f
            ", pair_row!("13", "15", "12", "14"), "
            b.ne 2b
            3:
            str d24, [x0, #{PREVIOUS}]
            str d25, [x0, #{PREVIOUS} + {ERRORS}]
        "),
        A = const A,
        B = const B,
        // The row before the one to do.
        PREVIOUS = const 56,
        ERRORS = const offset_of!(Work, errors) - offset_of!(Work, outputs),
        inout("x0") outputs => _,
        in("x1") outputs.add(2 * count),
        in("x9") coeffs,
        out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _,
        out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
        out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _, out("v22") _, out("v23") _,
        out("v24") _, out("v25") _, out("v26") _, out("v27") _, out("v29") _, out("v30") _, out("v31") _,
        options(nostack),
    );
}

/// `predict_pair` by the orders, each the higher of the two channels'.
static PAIRS: [[unsafe fn(&[[i32; 2]; 15], *mut i32, usize); 5]; 9] = {
    macro_rules! orders {
        ($($a:literal)*) => {
            [$([predict_pair::<$a, 0>, predict_pair::<$a, 1>, predict_pair::<$a, 2>, predict_pair::<$a, 3>, predict_pair::<$a, 4>]),*]
        };
    }
    orders!(0 1 2 3 4 5 6 7 8)
};

type Run = unsafe fn(&Plan, &mut Work, usize, &mut Place);

/// A block's rows, all of them, on large cores.
unsafe fn large<const N: usize, const GROUP: usize, const BYPASS: bool>(plan: &Plan, work: &mut Work, count: usize, at: &mut Place) {
    rows::<N, GROUP, BYPASS, READ, false>(plan, work, 0, BEHIND, at);
    rows::<N, GROUP, BYPASS, BOTH, false>(plan, work, BEHIND, count, at);
    rows::<N, 1, false, PREDICT, false>(plan, work, count - BEHIND, count, at);
    if N > 6 {
        rows::<N, 1, false, PREDICT, true>(plan, work, 0, count, at);
    }
}

/// The same on small ones.
unsafe fn small<const N: usize, const GROUP: usize, const BYPASS: bool>(plan: &Plan, work: &mut Work, count: usize, at: &mut Place) {
    read_rows::<N, GROUP, BYPASS>(plan, work, count, at);
    for pair in 0..N.div_ceil(2) {
        let [a, b] = plan.pairs[pair];
        PAIRS[a as usize][b as usize](&plan.small[pair], work.outputs.as_mut_ptr().cast::<i32>().add(2 * PAIR * pair), count);
    }
}

/// `large` and `small` for a number of channels and what `group` gives for them.
fn chosen(n: usize, group: usize, bypass: bool) -> [Run; 2] {
    macro_rules! find {
        ($($n:literal: $($g:literal)*;)*) => {
            match (n, group, bypass) {
                $($(($n, $g, false) => [large::<$n, $g, false>, small::<$n, $g, false>],
                    ($n, $g, true) => [large::<$n, $g, true>, small::<$n, $g, true>],)*)*
                _ => unreachable!(),
            }
        };
    }
    find! {
        1: 0 1;
        2: 0 1 2;
        3: 0 1 3;
        4: 0 1 2;
        5: 0 1 2;
        6: 0 1 2 3;
        7: 0 1 2;
        8: 0 1 2;
    }
}

impl Plan {
    fn make(&mut self, s: &Part, wide: bool) {
        self.wide = wide;
        let channels = &*s.channels;
        let n = channels.len();
        self.bypass = [s.bypass as u64, 0];
        let mut most = [0; CHANNELS];
        self.pairs = [[0; 2]; CHANNELS / 2];
        // A channel that isn't there.
        self.quantiser = [64; 8];
        self.small[(n - 1) / 2] = [[0; 2]; 15];
        self.small[(n - 1) / 2][1] = [64; 2];
        for (k, (ch, quantiser)) in channels.iter().zip(s.quantiser).enumerate() {
            let low = ch.lsbs - quantiser;
            most[k] = low as usize + if ch.huffman > 0 { 9 } else { 0 };
            let middle = match (ch.huffman, low) {
                (0, 0) => 0,
                (0, _) => 1 << (low - 1),
                (kind, _) => ((4i64 << low) >> kind) as i32,
            };
            // A residual without bits comes out of the loop as anything: that is shifted out.
            self.quantiser[k] = if most[k] == 0 { 64 } else { *quantiser as i32 };
            self.add[k] = ch.offset.wrapping_sub(middle) << quantiser;
            self.mask[k] = -1 << quantiser;
            let orders = &mut self.pairs[k / 2];
            *orders = [orders[0].max(ch.orders[0] as u8), orders[1].max(ch.orders[1] as u8)];
            // From 8 to 15 where there is a filter.
            let shift = 16 - ch.shifts[(ch.orders[0] == 0) as usize].min(16);
            let (a, b) = (ch.a.map(|a| a << shift), ch.b.map(|b| b << shift));
            if !wide {
                let to = &mut self.small[k / 2];
                let (to, side) = (to.as_flattened_mut(), k % 2);
                let all = [self.mask[k], self.quantiser[k], self.add[k]].into_iter().chain(a).chain(b);
                for (to, v) in to[side..].iter_mut().step_by(2).zip(all) {
                    *to = v;
                }
            } else if k < 4 {
                for i in 0..8 {
                    self.a[i][k] = a[i];
                }
                for i in 0..4 {
                    self.b[i][k] = b[i];
                }
            } else if n > 6 {
                for i in 0..8 {
                    self.second_a[i][k - 4] = a[i];
                }
                for i in 0..4 {
                    self.second_b[i][k - 4] = b[i];
                }
            } else {
                for i in 0..8 {
                    self.third_a[i / 2][i % 2 * 2 + k - 4] = a[i];
                }
                for i in 0..4 {
                    self.third_b[i / 2][i % 2 * 2 + k - 4] = b[i];
                }
            }
        }
        // The highest of those that are predicted at once.
        let orders = |pairs: &[[u8; 2]]| [0, 1].map(|i| pairs.iter().map(|p| p[i] as u64).max().unwrap_or(0));
        let (first, second) = self.pairs.split_at(if n > 6 { 2 } else { CHANNELS / 2 });
        (self.orders, self.second_orders) = (orders(first), orders(second));
        let low = |k: usize| channels[k].lsbs - s.quantiser[k];
        let big = (0..n).any(|k| channels[k].huffman > 0 && low(k) > SMALL);
        let group = if big { 0 } else { group(&most[..n], s.bypass as usize) };
        for k in 0..n {
            self.codes[k] = codes(channels[k].huffman, low(k), group == 0);
        }
        self.runs = Some(chosen(n, group, s.bypass > 0));
    }
}

impl Past {
    /// Where in `rows` a channel's number `back` rows from the end is, for substreams of `n`
    /// channels.
    fn place(wide: bool, n: usize, k: usize, back: usize) -> usize {
        match wide {
            true if n > 6 => k / 4 * 32 + (7 - back) * 4 + k % 4,
            true => (7 - back) * row(n) / 4 + k,
            false => k / 2 * 16 + (7 - back) * 2 + k % 2,
        }
    }

    /// Have them as the other kind of core wants them.
    #[cold]
    fn turn(&mut self, n: usize) {
        let old = self.rows;
        for (i, old) in old.chunks(8).enumerate() {
            let new = self.rows[8 * i..8 * i + 8].as_flattened_mut();
            for k in 0..n {
                for back in 0..8 {
                    let v = old.as_flattened()[Self::place(self.wide, n, k, back)];
                    new[Self::place(!self.wide, n, k, back)] = v;
                    if !self.wide && k >= 4 && n <= 6 {
                        new[Self::place(true, n, k, back) + 2] = v;
                    }
                }
            }
        }
        self.wide = !self.wide;
    }
}

/// Read and predict a block, and put its samples into the columns.
///
/// # Safety
/// `usable()`, `bits` over what `Fast::load` was given, and `rows` from `done` on within a unit.
pub unsafe fn read_and_predict(s: Part, which: usize, fast: &mut Fast, bits: &mut Bits, done: usize, rows: usize) {
    let n = s.channels.len();
    let wide = fast.wide;
    let (plan, work, past) = (&mut fast.plans[which], &mut fast.work, &mut fast.past[which]);
    if s.changed || plan.wide != wide {
        plan.make(&s, wide);
    }
    if s.fresh {
        *past = Past { rows: [[0; 8]; 16], wide };
    }
    if past.wide != wide {
        past.turn(n);
    }
    for (k, ch) in s.channels.iter_mut().enumerate() {
        // A header gave this channel its past errors.
        if std::mem::take(&mut ch.given) {
            for i in 0..4 {
                let at = Past::place(wide, n, k, i);
                let errors = past.rows[8..].as_flattened_mut();
                errors[at] = ch.errors[i];
                if wide && k >= 4 && n <= 6 {
                    errors[at + 2] = ch.errors[i];
                }
            }
        }
    }
    // The bytes of a row, and how many places there are.
    let (pitch, places) = match wide {
        true if n > 6 => (16, 2),
        true => (row(n), 1),
        false => (8, n.div_ceil(2)),
    };
    // From one place to the next, in numbers.
    let (apart, kept_apart) = (pitch / 4 * PAIR, pitch * 2);
    let kept = past.rows.as_mut_ptr().cast::<i32>();
    let (outputs, errors) = (work.outputs.as_mut_ptr().cast::<i32>(), work.errors.as_mut_ptr().cast::<i32>());
    for place in 0..places {
        copy(kept.add(kept_apart * place), outputs.add(apart * place), pitch / 2);
        copy(kept.add(64 + kept_apart * place), errors.add(apart * place), pitch / 2);
    }

    let (byte, bit) = (bits.at() / 8, bits.at() as u64 % 8);
    let load = |from: usize| u64::from_be_bytes(*fast.data[from..].first_chunk().unwrap());
    let used = 7 + bit;
    let window = load(byte) << bit | load(byte + 7) >> (63 - used);
    let start = fast.data.as_ptr();
    let aside = work.aside.as_mut_ptr().cast::<u64>();
    *aside = window;
    let mut at = Place { data: start.add(byte + 7 + (used as usize >> 3)), window: window << s.bypass, left: 63 - (used & 7) - s.bypass as u64 };
    if let Some([large, small]) = plan.runs {
        if wide {
            large(plan, work, rows, &mut at);
        } else {
            small(plan, work, rows, &mut at);
        }
    }
    // A row's bypassed bits too many were read.
    bits.go_to(8 * at.data.offset_from(start) as usize - (at.left as usize & 63) - s.bypass as usize);

    let end = rows * pitch / 4;
    for place in 0..places {
        copy(outputs.add(apart * place + end), kept.add(kept_apart * place), pitch / 2);
        copy(errors.add(apart * place + end), kept.add(64 + kept_apart * place), pitch / 2);
    }
    if s.bypass > 0 {
        for (i, to) in fast.bypassed[..rows].iter_mut().enumerate() {
            *to = (*aside.add(i * pitch / 8) >> (64 - s.bypass)) as i32;
        }
    }
    let to = &mut fast.columns[s.min..s.min + n];
    if pitch == 8 {
        for (pair, to) in to.chunks_mut(2).enumerate() {
            columns_of_pair(outputs.add(2 * PAIR * pair + 16), to, done, rows);
        }
    } else {
        for (place, to) in to.chunks_mut(if places > 1 { 4 } else { n }).enumerate() {
            columns(outputs.add(apart * place + 2 * pitch), pitch / 4, to, done, rows);
        }
    }
}

#[inline(always)]
unsafe fn copy(from: *const i32, to: *mut i32, vectors: usize) {
    for i in (0..vectors).step_by(4) {
        // Both ways two registers at a time.
        let four = from.add(4 * i).cast::<[i32; 16]>().read_unaligned();
        to.add(4 * i).cast::<[i32; 16]>().write_unaligned(four);
    }
}

/// Take rows of one or two samples apart into columns, from place `done` on. Up to seven more
/// than `rows` are written, which don't count.
unsafe fn columns_of_pair(from: *const i32, to: &mut [[i32; COLUMN]], done: usize, rows: usize) {
    let mut columns = to.iter_mut().map(|c| c[done..done + rows.next_multiple_of(8)].as_mut_ptr());
    let Some(first) = columns.next() else { return };
    let second = columns.next();
    let mut row = 0;
    while row < rows {
        let from = from.add(2 * row);
        let (a, b) = (vld1q_s32(from), vld1q_s32(from.add(4)));
        let (c, d) = (vld1q_s32(from.add(8)), vld1q_s32(from.add(12)));
        vst1q_s32(first.add(row), vuzp1q_s32(a, b));
        vst1q_s32(first.add(row + 4), vuzp1q_s32(c, d));
        if let Some(second) = second {
            vst1q_s32(second.add(row), vuzp2q_s32(a, b));
            vst1q_s32(second.add(row + 4), vuzp2q_s32(c, d));
        }
        row += 8;
    }
}

/// The same for rows of `lanes` samples, a multiple of four.
unsafe fn columns(from: *const i32, lanes: usize, to: &mut [[i32; COLUMN]], done: usize, rows: usize) {
    for (four, to) in to.chunks_mut(4).enumerate() {
        let from = from.add(4 * four);
        let mut row = 0;
        while row < rows {
            macro_rules! at {
                ($i:literal) => {
                    vld1q_s32(from.add((row + $i) * lanes))
                };
            }
            macro_rules! store {
                ($n:literal, $v:expr) => {
                    if to.len() > $n {
                        vst1q_s32(to[$n][done + row..done + row + 4].as_mut_ptr(), $v)
                    }
                };
            }
            macro_rules! pairs {
                ($how:ident, $a:expr, $b:expr) => {
                    vreinterpretq_s32_s64($how(vreinterpretq_s64_s32($a), vreinterpretq_s64_s32($b)))
                };
            }
            let (a, b, c, d) = (at!(0), at!(1), at!(2), at!(3));
            let (e, f) = (vtrn1q_s32(a, b), vtrn1q_s32(c, d));
            let (g, h) = (vtrn2q_s32(a, b), vtrn2q_s32(c, d));
            store!(0, pairs!(vtrn1q_s64, e, f));
            store!(1, pairs!(vtrn1q_s64, g, h));
            store!(2, pairs!(vtrn2q_s64, e, f));
            store!(3, pairs!(vtrn2q_s64, g, h));
            row += 4;
        }
    }
}

/// Put `dithered` in a column. A small core does two instructions of these at a time.
#[inline(never)]
pub fn fill(column: &mut [i32], dither: &Dither, step: usize, done: usize, unit: usize) {
    let mask = (unit.next_power_of_two() - 1) & 255;
    let (pairs, last) = column.as_chunks_mut::<2>();
    let by = 2 * step + 1;
    let at = step + done * by;
    if let [last] = last {
        *last = dither[(at + 2 * pairs.len() * by) & mask] as i32;
    }
    if pairs.is_empty() {
        return;
    }
    // SAFETY: the numbers looked up are masked to within the table, and `pairs` are written.
    unsafe {
        std::arch::asm!(
            ".p2align 4
            2:
            ldrsb {a:w}, [{table}, {i}]
            add {i}, {i}, {by}
            ldrsb {b:w}, [{table}, {j}]
            add {j}, {j}, {by}
            and {i}, {i}, {mask}
            subs {n}, {n}, #1
            and {j}, {j}, {mask}
            stp {a:w}, {b:w}, [{to}], #8
            b.ne 2b",
            table = in(reg) dither.as_ptr(),
            i = inout(reg) at & mask => _,
            j = inout(reg) (at + by) & mask => _,
            by = in(reg) 2 * by,
            mask = in(reg) mask,
            n = inout(reg) pairs.len() => _,
            to = inout(reg) pairs.as_mut_ptr() => _,
            a = out(reg) _,
            b = out(reg) _,
            options(nostack),
        )
    }
}

/// Term `$i` of a matrix, whose numbers are in the vectors from `$a` to `$d`. They are loaded a
/// term ahead, `$next` being where the next one's are, those of the first term for the next rows.
/// A small core does a load beside each product that way, and waits for none of the four sums.
macro_rules! term {
    ($i:literal, $how:literal, $coeff:literal, [$a:literal $b:literal $c:literal $d:literal], $next:literal, [$e:literal $f:literal $g:literal $h:literal]) => {
        concat!("
            .if ", $i, " < {N}
            .if ", $i, " + 1 == {N}
            ", term!($how, $coeff, [$a $b $c $d], "x10", ["24" "25" "26" "27"]), "
            .else
            ", term!($how, $coeff, [$a $b $c $d], $next, [$e $f $g $h]), "
            .endif
            .endif
        ")
    };
    ($how:literal, $coeff:literal, [$a:literal $b:literal $c:literal $d:literal], $next:literal, [$e:literal $f:literal $g:literal $h:literal]) => {
        concat!(
            $how, " v0.2d, v", $a, ".2s, ", $coeff, "\nldr d", $e, ", [", $next, "], #8\n",
            $how, " v1.2d, v", $b, ".2s, ", $coeff, "\nldr d", $f, ", [", $next, "], #8\n",
            $how, " v2.2d, v", $c, ".2s, ", $coeff, "\nldr d", $g, ", [", $next, "], #8\n",
            $how, " v3.2d, v", $d, ".2s, ", $coeff, "\nldr d", $h, ", [", $next, "], #8\n",
        )
    };
}

/// `matrix` with `N` terms, not none, and with a bypassed bit or without.
unsafe fn matrix_of<const N: usize, const BIT: bool>(m: &Matrix, from: &[*const i32; TERMS], to: *mut i32, rows: usize, mask: i32, bits: *const i32) {
    std::arch::asm!(
        concat!("
            ldp q16, q17, [x9]
            .if {N} > 8
            ldr d18, [x9, #32]
            .endif
            dup v4.2s, {mask:w}
            dup v5.4s, {down:w}
            movi v6.4s, #1
            ldp d24, d25, [x10], #16
            ldp d26, d27, [x10], #16
            .p2align 4
            2:
            ", term!("0", "smull", "v16.s[0]", ["24" "25" "26" "27"], "x11", ["28" "29" "30" "31"]),
            term!("1", "smlal", "v16.s[1]", ["28" "29" "30" "31"], "x12", ["24" "25" "26" "27"]),
            term!("2", "smlal", "v16.s[2]", ["24" "25" "26" "27"], "x13", ["28" "29" "30" "31"]),
            term!("3", "smlal", "v16.s[3]", ["28" "29" "30" "31"], "x14", ["24" "25" "26" "27"]),
            term!("4", "smlal", "v17.s[0]", ["24" "25" "26" "27"], "x15", ["28" "29" "30" "31"]),
            term!("5", "smlal", "v17.s[1]", ["28" "29" "30" "31"], "x16", ["24" "25" "26" "27"]),
            term!("6", "smlal", "v17.s[2]", ["24" "25" "26" "27"], "x17", ["28" "29" "30" "31"]),
            term!("7", "smlal", "v17.s[3]", ["28" "29" "30" "31"], "{f8}", ["24" "25" "26" "27"]),
            term!("8", "smlal", "v18.s[0]", ["24" "25" "26" "27"], "{f9}", ["28" "29" "30" "31"]),
            term!("9", "smlal", "v18.s[1]", ["28" "29" "30" "31"], "x10", ["24" "25" "26" "27"]), "
            subs {rows}, {rows}, #8
            .if {BIT}
            ldp q20, q21, [{bits}], #32
            .endif
            shrn v0.2s, v0.2d, #14
            shrn v1.2s, v1.2d, #14
            .if {BIT}
            sshl v20.4s, v20.4s, v5.4s
            sshl v21.4s, v21.4s, v5.4s
            and v20.16b, v20.16b, v6.16b
            and v21.16b, v21.16b, v6.16b
            ext v22.16b, v20.16b, v20.16b, #8
            ext v23.16b, v21.16b, v21.16b, #8
            .endif
            shrn v2.2s, v2.2d, #14
            shrn v3.2s, v3.2d, #14
            and v0.8b, v0.8b, v4.8b
            and v1.8b, v1.8b, v4.8b
            .if {BIT}
            add v0.2s, v0.2s, v20.2s
            add v1.2s, v1.2s, v22.2s
            .endif
            and v2.8b, v2.8b, v4.8b
            str d0, [{to}], #32
            and v3.8b, v3.8b, v4.8b
            str d1, [{to}, #-24]
            .if {BIT}
            add v2.2s, v2.2s, v21.2s
            add v3.2s, v3.2s, v23.2s
            .endif
            str d2, [{to}, #-16]
            str d3, [{to}, #-8]
            b.gt 2b
        "),
        N = const N,
        BIT = const BIT as usize,
        rows = inout(reg) rows as isize => _,
        to = inout(reg) to => _,
        bits = inout(reg) bits => _,
        mask = in(reg) mask,
        down = in(reg) -(m.bit as i32),
        in("x9") m.coeffs.as_ptr(),
        inout("x10") from[0] => _,
        inout("x11") from[1] => _,
        inout("x12") from[2] => _,
        inout("x13") from[3] => _,
        inout("x14") from[4] => _,
        inout("x15") from[5] => _,
        inout("x16") from[6] => _,
        inout("x17") from[7] => _,
        f8 = inout(reg) from[8] => _,
        f9 = inout(reg) from[9] => _,
        out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _,
        out("v16") _, out("v17") _, out("v18") _, out("v20") _, out("v21") _, out("v22") _, out("v23") _,
        out("v24") _, out("v25") _, out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _, out("v31") _,
        options(nostack),
    );
}

/// Work out a matrix on `rows` rows: `from` are the terms' columns, `to` its own, and `bits` the
/// bypassed bits. Up to seven rows more are written, and eight more than those read.
///
/// # Safety
/// Room for that in all columns.
pub unsafe fn matrix(m: &Matrix, from: &[*const i32; TERMS], to: *mut i32, rows: usize, mask: i32, bits: *const i32) {
    macro_rules! ways {
        ($($n:literal)*) => {
            match (m.terms, m.bit != NO_BIT) {
                $(($n, false) => matrix_of::<$n, false>(m, from, to, rows, mask, bits),
                ($n, true) => matrix_of::<$n, true>(m, from, to, rows, mask, bits),)*
                (_, bit) => {
                    for row in 0..rows {
                        *to.add(row) = if bit { *bits.add(row) >> m.bit & 1 } else { 0 };
                    }
                }
            }
        };
    }
    ways!(1 2 3 4 5 6 7 8 9 10)
}

/// Shift the samples of `N` columns to where they belong, by the number beside each, and put them
/// side by side. Gives each channel's samples folded together, and says whether all are in range.
///
/// # Safety
/// Whole vectors in the columns, and room for `SPARE` more in `out`.
pub unsafe fn output<const N: usize>(from: &[(*const i32, i32); MAX_CHANNELS], rows: usize, out: *mut i32, folds: &mut [u32; MAX_CHANNELS]) -> bool {
    if from[..N].iter().any(|f| f.1 < 0) {
        shifted::<N, true>(from, rows, out, folds)
    } else {
        shifted::<N, false>(from, rows, out, folds)
    }
}

/// `output`, where some shifts are to the right (`DOWN`) or none.
unsafe fn shifted<const N: usize, const DOWN: bool>(from: &[(*const i32, i32); MAX_CHANNELS], rows: usize, out: *mut i32, folds: &mut [u32; MAX_CHANNELS]) -> bool {
    // The shift up to the top of 32 bits saturates where a sample is out of range, and that is
    // kept in a register: not in the compiler's sight, but it can't move loads and stores past
    // either of these.
    std::arch::asm!("msr fpsr, xzr", options(nostack, preserves_flags));
    let zero = vdupq_n_s32(0);
    let (mut fold, mut shift) = ([zero; N], [zero; N]);
    for i in 0..N {
        shift[i] = vdupq_n_s32(from[i].1 + 8);
    }
    let mut row = 0;
    while row < rows {
        let out = out.add(row * N);
        macro_rules! load {
            ($i:literal) => {
                if $i < N {
                    let mut x = vld1q_s32(from[$i].0.add(row));
                    if rows - row < 4 {
                        x = vandq_s32(x, vreinterpretq_s32_u32(vcltq_s32(vld1q_s32([0, 1, 2, 3].as_ptr()), vdupq_n_s32((rows - row) as i32))));
                    }
                    let mut x = vqshlq_s32(x, shift[$i]);
                    if DOWN {
                        // The bits that a shift to the right loses.
                        x = vandq_s32(x, vdupq_n_s32(-1 << 8));
                    }
                    fold[$i] = veorq_s32(fold[$i], x);
                    x
                } else {
                    zero
                }
            };
        }
        match N {
            1 => vst1q_s32(out, load!(0)),
            2 => {
                let (a, b) = (load!(0), load!(1));
                vst1q_s32(out, vzip1q_s32(a, b));
                vst1q_s32(out.add(4), vzip2q_s32(a, b));
            }
            3 => vst3q_s32(out, int32x4x3_t(load!(0), load!(1), load!(2))),
            _ => {
                let (a, b, c, d) = (load!(0), load!(1), load!(2), load!(3));
                let (e, f) = (vtrn1q_s32(a, b), vtrn1q_s32(c, d));
                let (g, h) = (vtrn2q_s32(a, b), vtrn2q_s32(c, d));
                let (v, w) = (load!(4), load!(5));
                if N > 6 {
                    let (x, y) = (load!(6), load!(7));
                    let (i, j) = (vtrn1q_s32(v, w), vtrn1q_s32(x, y));
                    let (k, l) = (vtrn2q_s32(v, w), vtrn2q_s32(x, y));
                    macro_rules! store {
                        ($i:literal, $how:ident, $a:expr, $b:expr, $c:expr, $d:expr) => {
                            vst1q_s32(out.add($i * N), vreinterpretq_s32_s64($how(vreinterpretq_s64_s32($a), vreinterpretq_s64_s32($b))));
                            vst1q_s32(out.add($i * N + 4), vreinterpretq_s32_s64($how(vreinterpretq_s64_s32($c), vreinterpretq_s64_s32($d))));
                        };
                    }
                    store!(0, vtrn1q_s64, e, f, i, j);
                    store!(1, vtrn1q_s64, g, h, k, l);
                    store!(2, vtrn2q_s64, e, f, i, j);
                    store!(3, vtrn2q_s64, g, h, k, l);
                    row += 4;
                    continue;
                }
                let (r, s) = (vzip1q_s32(v, w), vzip2q_s32(v, w));
                // From the first row to the last: with five channels each overwrites what the one
                // before had too much.
                macro_rules! store {
                    ($i:literal, $how:ident, $a:expr, $b:expr, $two:expr) => {
                        vst1q_s32(out.add($i * N), vreinterpretq_s32_s64($how(vreinterpretq_s64_s32($a), vreinterpretq_s64_s32($b))));
                        if N > 4 {
                            vst1_s32(out.add($i * N + 4), $two);
                        }
                    };
                }
                store!(0, vtrn1q_s64, e, f, vget_low_s32(r));
                store!(1, vtrn1q_s64, g, h, vget_high_s32(r));
                store!(2, vtrn2q_s64, e, f, vget_low_s32(s));
                store!(3, vtrn2q_s64, g, h, vget_high_s32(s));
            }
        }
        row += 4;
    }
    let state: u64;
    std::arch::asm!("mrs {}, fpsr", out(reg) state, options(nostack, preserves_flags));
    for i in 0..N {
        let v = veor_s32(vget_low_s32(fold[i]), vget_high_s32(fold[i]));
        folds[i] = (vget_lane_s32::<0>(v) ^ vget_lane_s32::<1>(v)) as u32 >> 8;
    }
    // Bit 27 says that something saturated. That can be a sample that the shift would have
    // brought back into range by losing its upper bits, so look again without.
    state >> 27 & 1 == 0 || again::<N>(from, rows, out, folds)
}

/// `output`, sample by sample.
#[cold]
unsafe fn again<const N: usize>(from: &[(*const i32, i32); MAX_CHANNELS], rows: usize, out: *mut i32, folds: &mut [u32; MAX_CHANNELS]) -> bool {
    let mut good = true;
    for (i, (from, shift)) in from[..N].iter().enumerate() {
        folds[i] = 0;
        for row in 0..rows {
            let x = *from.add(row) << (*shift).max(0) >> (-shift).max(0);
            folds[i] ^= x as u32;
            good &= (-1 << 23..1 << 23).contains(&x);
            *out.add(row * N + i) = x << 8;
        }
    }
    good
}

/// `bits::sums`: the data is folded onto its last 16 bytes, which the tables finish.
#[target_feature(enable = "neon,aes")]
fn folded_sums(data: &[u8]) -> (u8, u8) {
    macro_rules! constant {
        ($bits:literal) => {{
            // Constants by name: otherwise they are worked out every time.
            const BY: [u64; 2] = [power($bits) as u64, power($bits + 64) as u64];
            vreinterpretq_p64_u64(vcombine_u64(vcreate_u64(BY[0]), vcreate_u64(BY[1])))
        }};
    }
    macro_rules! fold {
        ($v:expr, $by:expr, $next:expr) => {{
            let p = vreinterpretq_p64_u64($v);
            let low = vreinterpretq_u64_p128(vmull_p64(vgetq_lane_p64::<0>(p), vgetq_lane_p64::<0>($by)));
            let high = vreinterpretq_u64_p128(vmull_high_p64(p, $by));
            veorq_u64(veorq_u64(low, high), $next)
        }};
    }
    let mut parity = vdupq_n_u8(0);
    macro_rules! load {
        ($b:expr) => {{
            // SAFETY: 16 bytes of an array.
            let b = unsafe { vld1q_u8($b[..16].as_ptr()) };
            parity = veorq_u8(parity, b);
            let b = vrev64q_u8(b);
            vreinterpretq_u64_u8(vextq_u8::<8>(b, b))
        }};
    }
    let next = constant!(128);
    // The checksum so far, as the bits before what is left.
    let mut v = vcombine_u64(vcreate_u64(0xa2), vcreate_u64(0));
    let (fours, rest) = data.as_chunks::<64>();
    if let Some((first, more)) = fours.split_first() {
        let four = constant!(512);
        let mut a = fold!(v, next, load!(first));
        let (mut b, mut c, mut d) = (load!(first[16..]), load!(first[32..]), load!(first[48..]));
        for m in more {
            a = fold!(a, four, load!(m));
            b = fold!(b, four, load!(m[16..]));
            c = fold!(c, four, load!(m[32..]));
            d = fold!(d, four, load!(m[48..]));
        }
        v = fold!(fold!(fold!(a, next, b), next, c), next, d);
    }
    let (blocks, rest) = rest.as_chunks::<16>();
    for b in blocks {
        v = fold!(v, next, load!(b));
    }
    let p = vreinterpretq_u64_u8(parity);
    let p = vgetq_lane_u64::<0>(p) ^ vgetq_lane_u64::<1>(p);
    let p = p ^ p >> 32;
    let p = p ^ p >> 16;
    // From 128 bits to 72, and by the tables to 8.
    let high = vreinterpretq_u64_p128(vmull_p64(vgetq_lane_u64::<1>(v), const { power(64) as u64 }));
    let low = vgetq_lane_u64::<0>(v) ^ vgetq_lane_u64::<0>(high);
    let crc = bits::remainder(vgetq_lane_u64::<1>(high) as u8, low.to_be_bytes());
    bits::sums_from((p ^ p >> 8) as u8, crc, rest)
}

/// `bits::sums`, by carry-less multiplication where there is any.
pub fn sums(data: &[u8]) -> (u8, u8) {
    // Asked once, as the answer can take a microsecond.
    static PMULL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if data.len() >= 32 && *PMULL.get_or_init(|| usable() && std::arch::is_aarch64_feature_detected!("aes")) {
        // SAFETY: the processor has what it takes.
        return unsafe { folded_sums(data) };
    }
    bits::sums(data)
}

/// Give `channels` their past from where the loops keep it, or take it from them.
pub fn move_past(channels: &mut [Channel], past: &mut Past, back: bool) {
    let (n, wide) = (channels.len(), past.wide);
    for (k, ch) in channels.iter_mut().enumerate() {
        let (outputs, errors) = past.rows.split_at_mut(8);
        for (kept, own) in [(outputs, &mut ch.outputs[..]), (errors, &mut ch.errors[..])] {
            for (i, v) in own.iter_mut().enumerate() {
                let at = Past::place(wide, n, k, i);
                let kept = kept.as_flattened_mut();
                if !back {
                    *v = kept[at];
                    continue;
                }
                kept[at] = *v;
                if wide && k >= 4 && n <= 6 {
                    kept[at + 2] = *v;
                }
            }
        }
    }
}

/// `wide_matrix` with `N` terms, whose numbers change over the access unit if it is `MOVING`.
unsafe fn wide_matrix_of<const N: usize, const MOVING: bool>(m: &WideMatrix, rows: usize) {
    // The sums of eight rows, two in a vector.
    macro_rules! sums {
        ($by:expr, $at:expr) => {{
            let mut sums = [vdupq_n_s64(0); 4];
            for i in 0..N {
                let (from, by) = (m.from[i].add($at), vld1q_dup_s32($by.as_ptr().add(i)));
                let (a, b) = (vld1q_s32(from), vld1q_s32(from.add(4)));
                sums[0] = vmlal_s32(sums[0], vget_low_s32(a), vget_low_s32(by));
                sums[1] = vmlal_high_s32(sums[1], a, by);
                sums[2] = vmlal_s32(sums[2], vget_low_s32(b), vget_low_s32(by));
                sums[3] = vmlal_high_s32(sums[3], b, by);
            }
            sums
        }};
    }
    let (mask, ones, down) = (vdupq_n_s32(m.mask), vdupq_n_s32(m.bits), vdupq_n_s32(-(m.bit as i32)));
    let mut part = m.part;
    for at in (0..rows).step_by(8) {
        let mut sums = sums!(m.coeffs, at);
        if MOVING {
            for (sum, change) in sums.iter_mut().zip(sums!(m.deltas, at)) {
                let parts = vcreate_u32(part as u64 | ((part + m.step) as u64) << 32);
                part += 2 * m.step;
                let change = vreinterpretq_u64_s64(vshrq_n_s64::<18>(change));
                let high = vshlq_n_u64::<32>(vmull_u32(vshrn_n_u64::<32>(change), parts));
                *sum = vaddq_s64(*sum, vreinterpretq_s64_u64(vmlal_u32(high, vmovn_u64(change), parts)));
            }
        }
        for (i, two) in sums.as_chunks::<2>().0.iter().enumerate() {
            let sum = vshrn_high_n_s64::<18>(vshrn_n_s64::<18>(two[0]), two[1]);
            let bits = vreinterpretq_s32_u32(vshlq_u32(vreinterpretq_u32_s32(vld1q_s32(m.bypassed.add(at + 4 * i))), down));
            vst1q_s32(m.to.add(at + 4 * i), vaddq_s32(vandq_s32(sum, mask), vandq_s32(bits, ones)));
        }
    }
}

/// Work out one of Atmos's matrices on `rows` rows. Up to seven more are written.
///
/// # Safety
/// Room for whole vectors in all columns.
pub unsafe fn wide_matrix(m: &WideMatrix, rows: usize) {
    type Way = unsafe fn(&WideMatrix, usize);
    macro_rules! ways {
        ($($n:literal)*) => { [$([wide_matrix_of::<$n, false>, wide_matrix_of::<$n, true>]),*] };
    }
    static WAYS: [[Way; 2]; WIDE_TERMS + 1] = ways!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17);
    WAYS[m.terms][m.moving as usize](m, rows)
}

/// Shift a column's samples to where they belong and give them to `to`, clipped to 24 bits. Gives all
/// of them folded together, from before the clipping.
///
/// # Safety
/// None is needed; it is as on x86-64.
pub unsafe fn wide_output(from: &[i32], to: &mut [i32], shift: i32) -> u32 {
    // To the right when it is negative.
    let by = vdupq_n_s32(shift);
    let (low, high) = (vdupq_n_s32(-1 << 23), vdupq_n_s32((1 << 23) - 1));
    let mut fold = vdupq_n_s32(0);
    let ((from, last), (to, end)) = (from[..to.len()].as_chunks::<4>(), to.as_chunks_mut::<4>());
    for (from, to) in from.iter().zip(to) {
        let v = vshlq_s32(vld1q_s32(from.as_ptr()), by);
        fold = veorq_s32(fold, v);
        vst1q_s32(to.as_mut_ptr(), vminq_s32(vmaxq_s32(v, low), high));
    }
    let v = veor_s32(vget_low_s32(fold), vget_high_s32(fold));
    let mut fold = (vget_lane_s32::<0>(v) ^ vget_lane_s32::<1>(v)) as u32;
    for (from, to) in last.iter().zip(end) {
        let v = *from << shift.max(0) >> (-shift).max(0);
        fold ^= v as u32;
        *to = v.clamp(-1 << 23, (1 << 23) - 1);
    }
    fold
}
