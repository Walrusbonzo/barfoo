// The arithmetic is that of the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd), as
// in mod.rs; this way of doing it is barfoo's own.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! Blocks on x86-64 with AVX2 and BMI.
//!
//! Where a residual begins is known only when the one before it was looked up, so reading them is
//! one long wait: six cycles each here. The loop in `rows` fills that time with the prediction, of
//! all channels side by side, of a row read `BEHIND` rows earlier. The samples then go into
//! columns, one for each channel, where matrices and output take eight rows at a time.

use super::*;
use std::arch::x86_64::*;

/// Rows between reading and predicting. A vector of residuals can only be loaded once the stores
/// of them one by one are done; more than this many rows gain nothing, and the block's first and
/// last ones cost more.
const BEHIND: usize = 3;
/// Most bytes of an access unit, and what a block can read past its end before that is noticed.
const UNIT_BYTES: usize = 8192;
const SLACK: usize = ((MAX_UNIT + 2) * (16 + MAX_CHANNELS * 33) / 8 + 64).next_multiple_of(64);
/// Rows of a column, with room to work past the end.
const COLUMN: usize = MAX_UNIT + 16;

/// Samples that `block` may write past its own.
pub const SPARE: usize = 8 * MAX_CHANNELS;

/// Whether to use what is here. `BARFOO_MLP=plain` forces the portable code, for testing.
pub fn usable() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| {
        std::env::var_os("BARFOO_MLP").is_none_or(|v| v != "plain")
            && std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
            && std::is_x86_feature_detected!("movbe")
    })
}

/// `bits::table`, taken apart: the lengths, then the numbers.
#[repr(C, align(64))]
struct Codes {
    lens: [u8; 512],
    numbers: [i8; 512],
}

static CODES: [Codes; 4] = {
    const NONE: Codes = Codes { lens: [0; 512], numbers: [0; 512] };
    let mut all = [NONE; 4];
    let mut kind = 0;
    while kind < 4 {
        let mut i = 0;
        while i < 512 {
            let entry = bits::TABLES[kind][i];
            all[kind].lens[i] = entry as u8 & 63;
            all[kind].numbers[i] = (entry >> 8) as i8;
            i += 1;
        }
        kind += 1;
    }
    all
};

/// What the loop needs to know to read a channel's residuals.
#[repr(C)]
#[derive(Clone, Copy)]
struct Reading {
    codes: *const Codes,
    low: u64,
    /// For BEXTR: the next residual's nine bits, once this one's code is gone.
    next: u64,
}

/// What a substream's headers say, as the loop wants it. `[_; 8]` is a number for each channel,
/// the substream's first one first.
#[repr(C, align(64))]
struct Plan {
    /// To move the low bits down from the top of the window, and the code's number above them.
    down: [i64; 8],
    low: [i64; 8],
    add: [i64; 8],
    quantiser: [i64; 8],
    mask: [i64; 8],
    shift: [i64; 8],
    a: [[i64; 8]; 8],
    b: [[i64; 8]; 4],
    readings: [Reading; MAX_CHANNELS],
    /// The number of bypassed bits at the start of a row.
    bypass: u64,
    /// The low bits of the residuals between two refills, and the bypassed ones in the first.
    lows: [u64; MAX_CHANNELS],
    orders: [u64; 2],
    run: Option<Run>,
}

/// What the loop reads and predicts. A row takes four numbers of 64 bits everywhere, or eight when
/// the substream has more than four channels, so that one register is the place in all of them.
#[repr(C, align(64))]
struct Work {
    /// Eight rows of the block before, then this one's. Until a row is predicted it holds the
    /// window at each residual's low bits.
    outputs: [[i64; 8]; MAX_UNIT + 16],
    /// The same for errors, and until then a byte for each code's number.
    errors: [[i64; 8]; MAX_UNIT + 16],
    /// The window with the row's bypassed bits on top.
    aside: [[u64; 8]; MAX_UNIT + 2],
}

#[repr(C, align(64))]
pub struct Fast {
    plans: [Plan; 2],
    work: Work,
    /// The last eight rows of `Work::outputs` and `Work::errors` of each substream's last block.
    past: [[[i64; 8]; 16]; 2],
    /// A substream's bytes, with room after them.
    data: [u8; UNIT_BYTES + SLACK],
    /// The unit's samples, a column for each channel and then the noise.
    columns: [[i32; COLUMN]; ROW],
    /// The block's bypassed bits, the last matrix's lowest.
    bypassed: [i32; COLUMN],
    /// AVX-512: 32 registers, and one vector for more than four channels.
    pub(super) wide: bool,
}

impl Fast {
    pub fn new() -> Option<Box<Fast>> {
        // SAFETY: numbers and pointers that aren't followed before they are set: all may be zero.
        let mut fast = usable().then(|| unsafe { Box::<Fast>::new_zeroed().assume_init() })?;
        fast.wide = std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512vl");
        Some(fast)
    }

    /// Take a substream's bytes, for `block`.
    pub fn load(&mut self, data: &[u8]) {
        self.data[..data.len()].copy_from_slice(data);
    }
}

/// Read, predict, or read a row and predict the one `BEHIND` before it.
const READ: usize = 1;
const PREDICT: usize = 2;
const BOTH: usize = READ | PREDICT;

/// Where reading is.
struct Place {
    /// The next byte to load.
    data: *const u8,
    /// Bits to come, left-aligned: `63 - used` of them, and those after are right too, or zero.
    window: u64,
    used: u64,
    /// The next residual's nine bits.
    index: u64,
}

/// The loop. A row is `$row` bytes in each array of `Work`. The prediction's parts are what comes
/// before the loop, a `$tap!` for each past output or error but the last, and the rest. The two
/// jumps into the ladder of taps, by the filters' orders, always go the same way in a block.
///
/// In a refill the next one's bytes should be on their way early: hence the count of used bits,
/// whose upper part is the bytes to go on by, and the known low bits added to it beforehand.
macro_rules! rows {
    ($row:literal, $tap:ident, $start:expr, $rest:expr, $plan:ident, $work:ident, $from:ident, $to:ident, $at:ident) => {
        std::arch::asm!(
            concat!("
            .if {WHAT} & 2
            lea {t}, [rip + 90f]
            mov {pasts}, [{p} + {ORDERS} + 8]
            movsxd {pasts}, dword ptr [{t} + 4*{pasts}]
            add {pasts}, {t}
            mov {taps}, [{p} + {ORDERS}]
            movsxd {taps}, dword ptr [{t} + 4*{taps} + 20]
            add {taps}, {t}
            cmp qword ptr [{p} + {ORDERS} + 8], 1
            cmovbe {pasts}, {taps}
            jmp 91f
            .p2align 2
            90:
            .long 61f - 90b, 61f - 90b, 62f - 90b, 63f - 90b, 64f - 90b
            .long 71f - 90b, 71f - 90b, 72f - 90b, 73f - 90b, 74f - 90b, 75f - 90b, 76f - 90b, 77f - 90b, 78f - 90b
            91:
            ", $start, "
            .endif
            .p2align 5
            2:
            .if {WHAT} & 1
            .irp c, 0, 1, 2, 3, 4, 5
            .if \\c < {N}
            .if \\c % {GROUP} == 0
            add {used:e}, [{p} + {LOWS} + 8*(\\c/{GROUP})]
            .endif
            mov {t}, [{p} + {READINGS} + \\c*{READING}]
            movzx {len:e}, byte ptr [{t} + {index}]
            movzx {n:e}, byte ptr [{t} + {index} + 512]
            shlx {w}, {w}, {len}
            add {used:e}, {len:e}
            mov [{r} + {OUTPUTS} + 8*\\c], {w}
            mov [{r} + {ERRORS} + \\c], {n:l}
            mov {t}, [{p} + {READINGS} + \\c*{READING} + 16]
            bextr {index}, {w}, {t}
            mov {t}, [{p} + {READINGS} + \\c*{READING} + 8]
            shlx {w}, {w}, {t}
            .if (\\c + 1 == {N}) || ((\\c + 1) % {GROUP} == 0)
            movbe {t}, [{data}]
            andn {n:e}, {used:e}, {ones:e}
            shrx {t}, {t}, {n}
            or {w}, {t}
            mov {t:e}, {used:e}
            shr {t:e}, 3
            add {data}, {t}
            and {used:e}, 7
            .if {LOOK} && (\\c + 1 < {N})
            mov {index}, {w}
            shr {index}, 55
            .endif
            .endif
            .endif
            .endr
            mov {t}, [{p} + {BYPASS}]
            mov [{r} + {ASIDE} + ", $row, "], {w}
            shlx {w}, {w}, {t}
            .if {LOOK}
            mov {index}, {w}
            shr {index}, 55
            .endif
            .endif
            .if {WHAT} & 2
            jmp {pasts}
            64:
            ", $tap!("ERRORS", "4", "B", "3"), "
            63:
            ", $tap!("ERRORS", "3", "B", "2"), "
            62:
            ", $tap!("ERRORS", "2", "B", "1"), "
            61:
            jmp {taps}
            78:
            ", $tap!("OUTPUTS", "8", "A", "7"), "
            77:
            ", $tap!("OUTPUTS", "7", "A", "6"), "
            76:
            ", $tap!("OUTPUTS", "6", "A", "5"), "
            75:
            ", $tap!("OUTPUTS", "5", "A", "4"), "
            74:
            ", $tap!("OUTPUTS", "4", "A", "3"), "
            73:
            ", $tap!("OUTPUTS", "3", "A", "2"), "
            72:
            ", $tap!("OUTPUTS", "2", "A", "1"), "
            71:
            ", $rest, "
            .endif
            add {r}, ", $row, "
            cmp {r}, {end}
            jne 2b
            "),
            p = in(reg) $plan,
            r = inout(reg) $work.cast::<u8>().add($from * $row) => _,
            end = in(reg) $work.cast::<u8>().add($to * $row),
            data = inout(reg) $at.data,
            w = inout(reg) $at.window,
            used = inout(reg) $at.used,
            index = inout(reg) $at.index,
            ones = in(reg) 63u64,
            t = out(reg) _,
            n = out(reg) _,
            len = out(reg) _,
            pasts = out(reg) _,
            taps = out(reg) _,
            N = const N,
            GROUP = const if GROUP == 0 { 1 } else { GROUP },
            LOOK = const (GROUP == 0) as usize,
            WHAT = const WHAT,
            BACK = const if WHAT == BOTH { BEHIND * $row } else { 0 },
            READINGS = const offset_of!(Plan, readings),
            READING = const size_of::<Reading>(),
            BYPASS = const offset_of!(Plan, bypass),
            LOWS = const offset_of!(Plan, lows),
            ORDERS = const offset_of!(Plan, orders),
            DOWN = const offset_of!(Plan, down),
            LOW = const offset_of!(Plan, low),
            ADD = const offset_of!(Plan, add),
            QUANTISER = const offset_of!(Plan, quantiser),
            MASK = const offset_of!(Plan, mask),
            SHIFT = const offset_of!(Plan, shift),
            A = const offset_of!(Plan, a),
            B = const offset_of!(Plan, b),
            ASIDE = const offset_of!(Work, aside),
            // The first eight rows are of the block before.
            OUTPUTS = const offset_of!(Work, outputs) + 8 * $row,
            ERRORS = const offset_of!(Work, errors) + 8 * $row,
            out("ymm0") _, out("ymm1") _, out("ymm2") _, out("ymm3") _,
            out("ymm4") _, out("ymm5") _, out("ymm6") _, out("ymm7") _,
            out("ymm8") _, out("ymm9") _, out("ymm10") _, out("ymm11") _,
            out("ymm12") _, out("ymm13") _, out("ymm14") _, out("ymm15") _,
            options(nostack),
        )
    };
}

/// The prediction with one vector `$v`: 0 is the sum, 2 the last outputs' share of it, and the coefficients
/// are from 4 on.
macro_rules! one_vector {
    ($row:literal, $v:literal, $load:literal, $and:literal, $tap:ident, $more:expr, [$down:expr, $low:expr, $add:expr, $quantiser:expr, $shift:expr, $mask:expr], $($io:ident),*) => {
        rows!(
            $row, $tap,
            concat!(
                $load, " ", $v, "2, [{r} - {BACK} + {OUTPUTS} - ", $row, "]
                ", $load, " ", $v, "3, [{r} - {BACK} + {ERRORS} - ", $row, "]
                ", $load, " ", $v, "4, [{p} + {A}]
                ", $load, " ", $v, "5, [{p} + {A} + 64]
                ", $load, " ", $v, "6, [{p} + {A} + 128]
                ", $load, " ", $v, "7, [{p} + {A} + 192]
                ", $load, " ", $v, "8, [{p} + {A} + 256]
                ", $load, " ", $v, "9, [{p} + {A} + 320]
                ", $load, " ", $v, "10, [{p} + {A} + 384]
                ", $load, " ", $v, "11, [{p} + {A} + 448]
                ", $load, " ", $v, "12, [{p} + {B}]
                ", $load, " ", $v, "13, [{p} + {B} + 64]
                ", $load, " ", $v, "14, [{p} + {B} + 128]
                ", $load, " ", $v, "15, [{p} + {B} + 192]
                ", $more, "
                vpmuldq ", $v, "0, ", $v, "3, ", $v, "12
                vpmuldq ", $v, "2, ", $v, "2, ", $v, "4"
            ),
            concat!(
                "vpaddq ", $v, "0, ", $v, "0, ", $v, "2
                ", $load, " ", $v, "1, [{r} - {BACK} + {OUTPUTS}]
                vpsrlvq ", $v, "1, ", $v, "1, ", $down, "
                vpmovsxbq ", $v, "3, [{r} - {BACK} + {ERRORS}]
                vpsllvq ", $v, "3, ", $v, "3, ", $low, "
                vpaddq ", $v, "1, ", $v, "1, ", $v, "3
                vpaddq ", $v, "1, ", $v, "1, ", $add, "
                vpsllvq ", $v, "1, ", $v, "1, ", $quantiser, "
                vpsrlvq ", $v, "0, ", $v, "0, ", $shift, "
                ", $and, " ", $v, "2, ", $v, "0, ", $mask, "
                vpaddq ", $v, "2, ", $v, "2, ", $v, "1
                vpsubq ", $v, "3, ", $v, "2, ", $v, "0
                ", $load, " [{r} - {BACK} + {OUTPUTS}], ", $v, "2
                ", $load, " [{r} - {BACK} + {ERRORS}], ", $v, "3
                vpmuldq ", $v, "0, ", $v, "3, ", $v, "12
                vpmuldq ", $v, "2, ", $v, "2, ", $v, "4"
            ),
            $($io),*
        )
    };
}

/// The coefficients' registers.
macro_rules! register {
    ("A", "1") => { "5" };
    ("A", "2") => { "6" };
    ("A", "3") => { "7" };
    ("A", "4") => { "8" };
    ("A", "5") => { "9" };
    ("A", "6") => { "10" };
    ("A", "7") => { "11" };
    ("B", "1") => { "13" };
    ("B", "2") => { "14" };
    ("B", "3") => { "15" };
}

macro_rules! tap_ymm {
    ($past:literal, $back:literal, $by:tt, $n:tt) => {
        concat!("vpmuldq ymm1, ymm", register!($by, $n), ", [{r} - {BACK} + {", $past, "} - 32*", $back, "]
            vpaddq ymm0, ymm0, ymm1")
    };
}

macro_rules! tap_zmm {
    ($past:literal, $back:literal, $by:tt, $n:tt) => {
        concat!("vpmuldq zmm1, zmm", register!($by, $n), ", [{r} - {BACK} + {", $past, "} - 64*", $back, "]
            vpaddq zmm0, zmm0, zmm1")
    };
}

/// With two of 256 bits for more than four channels, the second in registers 8 to 11.
macro_rules! tap_two {
    ($past:literal, $back:literal, $by:tt, $n:tt) => {
        concat!(
            "vmovdqa ymm1, [{r} - {BACK} + {", $past, "} - 64*", $back, "]
            vmovdqa ymm9, [{r} - {BACK} + {", $past, "} - 64*", $back, " + 32]
            vpmuldq ymm1, ymm1, [{p} + {", $by, "} + 64*", $n, "]
            vpmuldq ymm9, ymm9, [{p} + {", $by, "} + 64*", $n, " + 32]
            vpaddq ymm0, ymm0, ymm1
            vpaddq ymm8, ymm8, ymm9"
        )
    };
}

/// Go through the rows `from` to `to`, not none, of a substream of `N` channels.
///
/// # Safety
/// AVX2, BMI1, BMI2 and MOVBE, and with `WIDE` AVX-512F and VL; `plan` made for `N` and `GROUP`, and
/// `SLACK` readable bytes where reading begins.
#[target_feature(enable = "avx2,bmi1,bmi2,movbe")]
unsafe fn rows<const N: usize, const GROUP: usize, const WIDE: bool, const WHAT: usize>(plan: *const Plan, work: *mut Work, from: usize, to: usize, at: &mut Place) {
    use std::mem::offset_of;
    if N <= 4 && WIDE {
        one_vector!(
            32, "ymm", "vmovdqa", "vpandq", tap_ymm,
            "vmovdqa64 ymm16, [{p} + {DOWN}]
            vmovdqa64 ymm17, [{p} + {LOW}]
            vmovdqa64 ymm18, [{p} + {ADD}]
            vmovdqa64 ymm19, [{p} + {QUANTISER}]
            vmovdqa64 ymm20, [{p} + {SHIFT}]
            vmovdqa64 ymm21, [{p} + {MASK}]",
            ["ymm16", "ymm17", "ymm18", "ymm19", "ymm20", "ymm21"], plan, work, from, to, at
        );
    } else if N <= 4 {
        one_vector!(32, "ymm", "vmovdqa", "vpand", tap_ymm, "", ["[{p} + {DOWN}]", "[{p} + {LOW}]", "[{p} + {ADD}]", "[{p} + {QUANTISER}]", "[{p} + {SHIFT}]", "[{p} + {MASK}]"], plan, work, from, to, at);
    } else if WIDE {
        one_vector!(64, "zmm", "vmovdqa64", "vpandq", tap_zmm,
            "vmovdqa64 zmm16, [{p} + {DOWN}]
            vmovdqa64 zmm17, [{p} + {LOW}]
            vmovdqa64 zmm18, [{p} + {ADD}]
            vmovdqa64 zmm19, [{p} + {QUANTISER}]
            vmovdqa64 zmm20, [{p} + {SHIFT}]
            vmovdqa64 zmm21, [{p} + {MASK}]",
            ["zmm16", "zmm17", "zmm18", "zmm19", "zmm20", "zmm21"], plan, work, from, to, at);
    } else {
        rows!(
            64, tap_two,
            "vmovdqa ymm2, [{r} - {BACK} + {OUTPUTS} - 64]
            vmovdqa ymm10, [{r} - {BACK} + {OUTPUTS} - 32]
            vmovdqa ymm3, [{r} - {BACK} + {ERRORS} - 64]
            vmovdqa ymm11, [{r} - {BACK} + {ERRORS} - 32]
            vpmuldq ymm0, ymm3, [{p} + {B}]
            vpmuldq ymm8, ymm11, [{p} + {B} + 32]
            vpmuldq ymm2, ymm2, [{p} + {A}]
            vpmuldq ymm10, ymm10, [{p} + {A} + 32]",
            "vpaddq ymm0, ymm0, ymm2
            vpaddq ymm8, ymm8, ymm10
            vmovdqa ymm1, [{r} - {BACK} + {OUTPUTS}]
            vmovdqa ymm9, [{r} - {BACK} + {OUTPUTS} + 32]
            vpsrlvq ymm1, ymm1, [{p} + {DOWN}]
            vpsrlvq ymm9, ymm9, [{p} + {DOWN} + 32]
            vpmovsxbq ymm3, [{r} - {BACK} + {ERRORS}]
            vpmovsxbq ymm11, [{r} - {BACK} + {ERRORS} + 4]
            vpsllvq ymm3, ymm3, [{p} + {LOW}]
            vpsllvq ymm11, ymm11, [{p} + {LOW} + 32]
            vpaddq ymm1, ymm1, ymm3
            vpaddq ymm9, ymm9, ymm11
            vpaddq ymm1, ymm1, [{p} + {ADD}]
            vpaddq ymm9, ymm9, [{p} + {ADD} + 32]
            vpsllvq ymm1, ymm1, [{p} + {QUANTISER}]
            vpsllvq ymm9, ymm9, [{p} + {QUANTISER} + 32]
            vpsrlvq ymm0, ymm0, [{p} + {SHIFT}]
            vpsrlvq ymm8, ymm8, [{p} + {SHIFT} + 32]
            vpand ymm2, ymm0, [{p} + {MASK}]
            vpand ymm10, ymm8, [{p} + {MASK} + 32]
            vpaddq ymm2, ymm2, ymm1
            vpaddq ymm10, ymm10, ymm9
            vpsubq ymm3, ymm2, ymm0
            vpsubq ymm11, ymm10, ymm8
            vmovdqa [{r} - {BACK} + {OUTPUTS}], ymm2
            vmovdqa [{r} - {BACK} + {OUTPUTS} + 32], ymm10
            vmovdqa [{r} - {BACK} + {ERRORS}], ymm3
            vmovdqa [{r} - {BACK} + {ERRORS} + 32], ymm11
            vpmuldq ymm0, ymm3, [{p} + {B}]
            vpmuldq ymm8, ymm11, [{p} + {B} + 32]
            vpmuldq ymm2, ymm2, [{p} + {A}]
            vpmuldq ymm10, ymm10, [{p} + {A} + 32]",
            plan, work, from, to, at
        );
    }
}

type Run = unsafe fn(&Plan, &mut Work, usize, &mut Place);

/// A block's rows, all of them.
unsafe fn all<const N: usize, const GROUP: usize, const WIDE: bool>(plan: &Plan, work: &mut Work, count: usize, at: &mut Place) {
    let ahead = BEHIND.min(count);
    rows::<N, GROUP, WIDE, READ>(plan, work, 0, ahead, at);
    if count > ahead {
        rows::<N, GROUP, WIDE, BOTH>(plan, work, ahead, count, at);
    }
    rows::<N, GROUP, WIDE, PREDICT>(plan, work, count - ahead, count, at);
}

/// `all` for a number of channels and a group of `GROUPS`.
fn chosen(n: usize, group: usize, wide: bool) -> Run {
    macro_rules! find {
        ($($n:literal: $($g:literal)*;)*) => {
            match (n, group, wide) {
                $($(($n, $g, false) => all::<$n, $g, false>, ($n, $g, true) => all::<$n, $g, true>,)*)*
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
    }
}

/// How many residuals can go from refill to refill, most first, by the number of channels.
const GROUPS: [&[usize]; MAX_CHANNELS] = [&[1], &[2, 1], &[3, 1], &[2, 1], &[2, 1], &[3, 2, 1]];

impl Plan {
    fn make(&mut self, s: &Substream, wide: bool) {
        let n = s.max + 1 - s.min;
        let channels = &s.channels[s.min..=s.max];
        let quantisers = &s.quantiser[s.min..=s.max];
        self.bypass = s.bypass as u64;
        let mut most = [0; MAX_CHANNELS];
        let mut orders = [0; 2];
        for (k, (ch, quantiser)) in channels.iter().zip(quantisers).enumerate() {
            let low = ch.lsbs - quantiser;
            most[k] = low as usize + if ch.huffman > 0 { 9 } else { 0 };
            // What follows a row's last residual are the next row's bypassed bits.
            let ahead = low + if k + 1 == n { s.bypass } else { 0 };
            self.readings[k] = Reading { codes: &CODES[ch.huffman & 3], low: low as u64, next: (55 - ahead) as u64 | 9 << 8 };
            let middle = match (ch.huffman, low) {
                (0, 0) => 0,
                (0, _) => 1 << (low - 1),
                (kind, _) => (4i32 << low) >> kind,
            };
            self.down[k] = 64 - low as i64;
            self.low[k] = low as i64;
            self.add[k] = (ch.offset - middle) as i64;
            self.quantiser[k] = *quantiser as i64;
            self.mask[k] = -1i64 << quantiser;
            self.shift[k] = ch.shifts[(ch.orders[0] == 0) as usize] as i64;
            orders = [ch.orders[0].max(orders[0]), ch.orders[1].max(orders[1])];
            for i in 0..8 {
                self.a[i][k] = ch.a[i] as i64;
            }
            for i in 0..4 {
                self.b[i][k] = ch.b[i] as i64;
            }
        }
        self.orders = orders.map(|o| o as u64);
        // A refill leaves 56 bits at least. They must last until the next one, and hold the nine
        // that are looked at before it.
        let bypass = s.bypass as usize;
        let fits = |group: usize| {
            most[..n].chunks(group).enumerate().all(|(i, some)| {
                let (first, last) = (i == 0, (i + 1) * group >= n);
                some.iter().sum::<usize>() + if first { bypass } else { 0 } + if last { bypass } else { 0 } + 9 <= 56
            })
        };
        let group = GROUPS[n - 1].iter().copied().find(|g| fits(*g)).unwrap_or(0);
        self.lows = [0; MAX_CHANNELS];
        self.lows[0] = self.bypass;
        for (k, r) in self.readings[..n].iter().enumerate() {
            self.lows[k / group.max(1)] += r.low;
        }
        self.run = Some(chosen(n, group, wide));
    }
}

/// `block` below with rows of `lanes` numbers. `which` substream it is only matters for where its
/// past is kept.
///
/// # Safety
/// `usable()`, and `bits` over what `Fast::load` was given.
#[target_feature(enable = "avx2,bmi1,bmi2,movbe")]
unsafe fn read_and_predict<const WIDE: bool>(s: &mut Substream, which: usize, fast: &mut Fast, bits: &mut Bits, done: usize, rows: usize) {
    let lanes = if WIDE { 8 } else { 4 };
    let (plan, work, past) = (&mut fast.plans[which], &mut fast.work, &mut fast.past[which]);
    if std::mem::take(&mut s.changed) {
        plan.make(s, fast.wide);
    }
    if std::mem::take(&mut s.fresh) {
        *past = [[0; 8]; 16];
    }
    for (k, ch) in s.channels[s.min..=s.max].iter_mut().enumerate() {
        // A header gave this channel its past errors.
        if std::mem::take(&mut ch.given) {
            for i in 0..4 {
                past.as_flattened_mut()[(15 - i) * lanes + k] = ch.errors[i] as i64;
            }
        }
    }
    let past = past.as_mut_ptr().cast::<i64>();
    copy(past, work.outputs.as_mut_ptr().cast(), 2 * lanes);
    copy(past.add(8 * lanes), work.errors.as_mut_ptr().cast(), 2 * lanes);

    let (byte, bit) = (bits.at() / 8, bits.at() as u64 % 8);
    let load = |from: usize| u64::from_be_bytes(*fast.data[from..].first_chunk().unwrap());
    let used = 7 + bit;
    let window = load(byte) << bit | load(byte + 7) >> (63 - used);
    let start = fast.data.as_ptr();
    work.aside.as_flattened_mut()[0] = window;
    let window = window << s.bypass;
    let mut at = Place { data: start.add(byte + 7 + (used as usize >> 3)), window, used: used & 7, index: window >> 55 };
    if let Some(run) = plan.run {
        run(plan, work, rows, &mut at);
    }
    bits.go_to(8 * at.data.offset_from(start) as usize - 63 + at.used as usize);

    let work = &fast.work;
    copy(work.outputs.as_ptr().cast::<i64>().add(rows * lanes), past, 2 * lanes);
    copy(work.errors.as_ptr().cast::<i64>().add(rows * lanes), past.add(8 * lanes), 2 * lanes);
    if s.bypass > 0 {
        let saved = work.aside.as_flattened();
        for (i, to) in fast.bypassed[..rows].iter_mut().enumerate() {
            *to = (saved[i * lanes] >> (64 - s.bypass)) as i32;
        }
    }
    columns::<WIDE>(work.outputs.as_ptr().cast::<i64>().add(8 * lanes), &mut fast.columns[s.min..=s.max], done, rows);
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn copy(from: *const i64, to: *mut i64, vectors: usize) {
    for i in 0..vectors {
        _mm256_store_si256(to.add(4 * i).cast(), _mm256_load_si256(from.add(4 * i).cast()));
    }
}

/// Take rows of samples apart into columns, from place `done` on. Up to seven more than `rows`
/// are written, which don't count.
#[target_feature(enable = "avx2")]
unsafe fn columns<const WIDE: bool>(from: *const i64, to: &mut [[i32; COLUMN]], done: usize, rows: usize) {
    let lanes = if WIDE { 8 } else { 4 };
    for (four, to) in to.chunks_mut(4).enumerate() {
        let mut row = 0;
        while row < rows {
            macro_rules! at {
                ($i:expr) => {
                    _mm256_load_ps(from.add((row + $i) * lanes + 4 * four).cast())
                };
            }
            macro_rules! pair {
                ($i:literal) => {
                    _mm256_shuffle_ps::<0x88>(at!($i), at!($i + 1))
                };
            }
            let (p0, p1, p2, p3) = (pair!(0), pair!(2), pair!(4), pair!(6));
            let (a, b) = (_mm256_shuffle_ps::<0x88>(p0, p1), _mm256_shuffle_ps::<0x88>(p2, p3));
            let (c, d) = (_mm256_shuffle_ps::<0xdd>(p0, p1), _mm256_shuffle_ps::<0xdd>(p2, p3));
            let place = done + row;
            macro_rules! store {
                ($n:literal, $v:expr) => {
                    _mm256_storeu_ps(to[$n][place..place + 8].as_mut_ptr().cast(), $v)
                };
            }
            store!(0, _mm256_permute2f128_ps::<0x20>(a, b));
            if to.len() > 1 {
                store!(1, _mm256_permute2f128_ps::<0x20>(c, d));
            }
            if to.len() > 2 {
                store!(2, _mm256_permute2f128_ps::<0x31>(a, b));
            }
            if to.len() > 3 {
                store!(3, _mm256_permute2f128_ps::<0x31>(c, d));
            }
            row += 8;
        }
    }
}

/// Add a term to the sums of the even and the odd rows.
macro_rules! term {
    ($from:literal, $coeff:literal) => {
        concat!(
            "vpmuldq ymm2, ", $coeff, ", [", $from, " + {at}]
            vmovshdup ymm3, [", $from, " + {at}]
            vpmuldq ymm3, ymm3, ", $coeff, "
            vpaddq ymm0, ymm0, ymm2
            vpaddq ymm1, ymm1, ymm3"
        )
    };
}

/// A matrix with `N` terms on `rows` rows: `from` are the terms' columns, `to` its own, and `bits`
/// the bypassed bits, of which it takes the one `bit` says when `one` is 1. In assembly, as the
/// compiler makes something else of the multiplications. Up to seven rows more are written.
#[target_feature(enable = "avx2")]
unsafe fn matrix<const N: usize>(from: &[*const i32; ROW], coeffs: &[i64; ROW], to: *mut i32, rows: usize, mask: i32, bits: *const i32, bit: u32, one: i32) {
    std::arch::asm!(
        "2:
        vpxor xmm0, xmm0, xmm0
        vpxor xmm1, xmm1, xmm1",
        ".if {N} > 0", term!("{f0}", "ymm8"), ".endif",
        ".if {N} > 1", term!("{f1}", "ymm9"), ".endif",
        ".if {N} > 2", term!("{f2}", "ymm10"), ".endif",
        ".if {N} > 3", term!("{f3}", "ymm11"), ".endif",
        ".if {N} > 4", term!("{f4}", "ymm12"), ".endif",
        ".if {N} > 5", term!("{f5}", "ymm13"), ".endif",
        ".if {N} > 6", term!("{f6}", "ymm14"), ".endif",
        ".if {N} > 7", term!("{f7}", "ymm15"), ".endif",
        // Only 32 bits of each sum are wanted, so the sign needn't be shifted in.
        "vpsrlq ymm0, ymm0, 14
        vpsllq ymm1, ymm1, 18
        vpblendd ymm0, ymm0, ymm1, 0xaa
        vpand ymm0, ymm0, ymm4
        vmovdqu ymm2, [{bits} + {at}]
        vpsrld ymm2, ymm2, xmm5
        vpand ymm2, ymm2, ymm6
        vpaddd ymm0, ymm0, ymm2
        vmovdqu [{to} + {at}], ymm0
        add {at}, 32
        cmp {at}, {end}
        jb 2b",
        N = const N,
        f0 = in(reg) from[0],
        f1 = in(reg) from[1],
        f2 = in(reg) from[2],
        f3 = in(reg) from[3],
        f4 = in(reg) from[4],
        f5 = in(reg) from[5],
        f6 = in(reg) from[6],
        f7 = in(reg) from[7],
        to = in(reg) to,
        bits = in(reg) bits,
        in("ymm4") _mm256_set1_epi32(mask),
        in("xmm5") _mm_cvtsi32_si128(bit as i32),
        in("ymm6") _mm256_set1_epi32(one),
        in("ymm8") _mm256_set1_epi64x(coeffs[0]),
        in("ymm9") _mm256_set1_epi64x(coeffs[1]),
        in("ymm10") _mm256_set1_epi64x(coeffs[2]),
        in("ymm11") _mm256_set1_epi64x(coeffs[3]),
        in("ymm12") _mm256_set1_epi64x(coeffs[4]),
        in("ymm13") _mm256_set1_epi64x(coeffs[5]),
        in("ymm14") _mm256_set1_epi64x(coeffs[6]),
        in("ymm15") _mm256_set1_epi64x(coeffs[7]),
        out("ymm0") _,
        out("ymm1") _,
        out("ymm2") _,
        out("ymm3") _,
        at = inout(reg) 0usize => _,
        end = in(reg) 4 * rows,
        options(nostack),
    )
}

/// The matrices, one after the other, each on all rows from `done` on.
#[target_feature(enable = "avx2")]
unsafe fn rematrix(s: &mut Substream, fast: &mut Fast, done: usize, rows: usize) {
    if s.noisy {
        let mut noise = [0; MAX_UNIT + 16];
        s.make_noise(rows, &mut noise);
        let shift = _mm_cvtsi32_si128(s.noise_shift as i32);
        let mut row = 0;
        while row < rows {
            let v = _mm_loadu_si128(noise[row..row + 8].as_ptr().cast());
            for (to, v) in [(s.last + 1, _mm_srai_epi16::<8>(v)), (s.last + 2, _mm_srai_epi16::<8>(_mm_slli_epi16::<8>(v)))] {
                let to = fast.columns[to][done + row..done + row + 8].as_mut_ptr();
                _mm256_storeu_si256(to.cast(), _mm256_sll_epi32(_mm256_cvtepi16_epi32(v), shift));
            }
            row += 8;
        }
    } else {
        s.quiet += rows;
    }
    for m in &s.matrices[..s.matrix_count] {
        let column = |c: usize| fast.columns[c][done..done + rows + 7].as_ptr();
        let from: [*const i32; ROW] = std::array::from_fn(|i| column(m.from[i] as usize));
        let coeffs = m.coeffs.map(|c| c as i64);
        let mask = -1 << s.quantiser[m.dest];
        let bits = fast.bypassed.as_ptr();
        let one = (m.bit != NO_BIT) as i32;
        let to = &mut fast.columns[m.dest][done..];
        // What lies past the block may be samples of the next one already.
        let past: [i32; 8] = *to[rows..].first_chunk().unwrap();
        let ways = [matrix::<0>, matrix::<1>, matrix::<2>, matrix::<3>, matrix::<4>, matrix::<5>, matrix::<6>, matrix::<7>, matrix::<8>];
        ways[m.terms](&from, &coeffs, to.as_mut_ptr(), rows, mask, bits, m.bit, one);
        to[rows..rows + 8].copy_from_slice(&past);
    }
}

/// Shift a channel's samples to where they belong, in place. Gives them folded together, and
/// whether any is out of range. The rows past the block become zeros.
#[target_feature(enable = "avx2")]
unsafe fn finish(v: *mut i32, rows: usize, shift: i32) -> (u32, bool) {
    let (left, right) = (_mm_cvtsi32_si128(shift.max(0)), _mm_cvtsi32_si128((-shift).max(0)));
    let half = _mm256_set1_epi32(1 << 23);
    let (mut fold, mut range) = (_mm256_setzero_si256(), _mm256_setzero_si256());
    let mut row = 0;
    while row < rows {
        let at = v.add(row).cast();
        let mut x = _mm256_loadu_si256(at);
        if rows - row < 8 {
            x = _mm256_and_si256(x, _mm256_cmpgt_epi32(_mm256_set1_epi32((rows - row) as i32), _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7)));
        }
        if shift != 0 {
            x = _mm256_sra_epi32(_mm256_sll_epi32(x, left), right);
        }
        fold = _mm256_xor_si256(fold, x);
        range = _mm256_or_si256(range, _mm256_add_epi32(x, half));
        _mm256_storeu_si256(at, _mm256_slli_epi32::<8>(x));
        row += 8;
    }
    let fold = _mm_xor_si128(_mm256_castsi256_si128(fold), _mm256_extracti128_si256::<1>(fold));
    let fold = _mm_xor_si128(fold, _mm_unpackhi_epi64(fold, fold));
    let fold = _mm_cvtsi128_si64(fold) as u64;
    ((fold ^ fold >> 32) as u32, _mm256_testz_si256(range, _mm256_set1_epi32(-1 << 24)) == 0)
}

/// Put `N` columns side by side, eight rows at a time. `out` has room for `SPARE` more.
#[target_feature(enable = "avx2")]
unsafe fn interleave<const N: usize>(from: &[*const i32; MAX_CHANNELS], rows: usize, out: *mut i32) {
    let zero = _mm256_setzero_si256();
    let mut row = 0;
    while row < rows {
        let out = out.add(row * N);
        macro_rules! load {
            ($i:literal) => {
                if $i < N { _mm256_loadu_si256(from[$i].add(row).cast()) } else { zero }
            };
        }
        // From the first row to the last: each overwrites what the one before had too much.
        macro_rules! store {
            ($at:expr, $v:expr) => {
                _mm256_storeu_si256(out.add($at).cast(), $v)
            };
        }
        macro_rules! four {
            ($at:literal, $v:expr) => {
                _mm_storeu_si128(out.add($at * N).cast(), _mm256_castsi256_si128($v));
            };
            ($at:literal, $v:expr, upper) => {
                _mm_storeu_si128(out.add($at * N).cast(), _mm256_extracti128_si256::<1>($v));
            };
        }
        let (v0, v1) = (load!(0), load!(1));
        let (a, b) = (_mm256_unpacklo_epi32(v0, v1), _mm256_unpackhi_epi32(v0, v1));
        if N == 1 {
            store!(0, v0);
        } else if N == 2 {
            store!(0, _mm256_permute2x128_si256::<0x20>(a, b));
            store!(8, _mm256_permute2x128_si256::<0x31>(a, b));
        } else {
            let (v2, v3) = (load!(2), load!(3));
            let (c, d) = (_mm256_unpacklo_epi32(v2, v3), _mm256_unpackhi_epi32(v2, v3));
            let (r0, r1) = (_mm256_unpacklo_epi64(a, c), _mm256_unpackhi_epi64(a, c));
            let (r2, r3) = (_mm256_unpacklo_epi64(b, d), _mm256_unpackhi_epi64(b, d));
            if N <= 4 {
                four!(0, r0);
                four!(1, r1);
                four!(2, r2);
                four!(3, r3);
                four!(4, r0, upper);
                four!(5, r1, upper);
                four!(6, r2, upper);
                four!(7, r3, upper);
            } else {
                // Two channels a row, of which only the lower half of each four is used.
                let (v4, v5) = (load!(4), load!(5));
                let (e, f) = (_mm256_unpacklo_epi32(v4, v5), _mm256_unpackhi_epi32(v4, v5));
                let (g, h) = (_mm256_unpackhi_epi64(e, e), _mm256_unpackhi_epi64(f, f));
                store!(0, _mm256_permute2x128_si256::<0x20>(r0, e));
                store!(N, _mm256_permute2x128_si256::<0x20>(r1, g));
                store!(2 * N, _mm256_permute2x128_si256::<0x20>(r2, f));
                store!(3 * N, _mm256_permute2x128_si256::<0x20>(r3, h));
                store!(4 * N, _mm256_permute2x128_si256::<0x31>(r0, e));
                store!(5 * N, _mm256_permute2x128_si256::<0x31>(r1, g));
                store!(6 * N, _mm256_permute2x128_si256::<0x31>(r2, f));
                store!(7 * N, _mm256_permute2x128_si256::<0x31>(r3, h));
            }
        }
        row += 8;
    }
}

/// `Substream::deliver`, from columns, for `channels` channels. Says whether all is in range.
unsafe fn deliver(s: &mut Substream, fast: &mut Fast, done: usize, rows: usize, out: *mut i32, channels: usize, slots: &[usize; MAX_CHANNELS]) -> bool {
    // A channel that no substream has is silent.
    static SILENCE: [i32; COLUMN] = [0; COLUMN];
    let mut from = [SILENCE.as_ptr(); MAX_CHANNELS];
    let mut good = true;
    for c in 0..=s.last {
        let column = &mut fast.columns[c][done..];
        // The rows past the block may be the next one's already.
        let past: [i32; 8] = *column[rows..].first_chunk().unwrap();
        let (fold, bad) = finish(column.as_mut_ptr(), rows, s.output_shift[c]);
        column[rows..rows + 8].copy_from_slice(&past);
        s.check ^= (fold & 0xff_ffff) << c;
        good &= !bad;
        from[slots[s.places[c]]] = column.as_ptr();
    }
    match channels {
        1 => interleave::<1>(&from, rows, out),
        2 => interleave::<2>(&from, rows, out),
        3 => interleave::<3>(&from, rows, out),
        4 => interleave::<4>(&from, rows, out),
        5 => interleave::<5>(&from, rows, out),
        _ => interleave::<6>(&from, rows, out),
    }
    good
}

/// Decode a block of `rows` rows, the ones from `done` on of its unit, and give the last
/// substream's to `output`, which has room for the unit and eight samples more.
pub fn block(
    s: &mut Substream,
    which: usize,
    fast: &mut Fast,
    bits: &mut Bits,
    done: usize,
    rows: usize,
    output: Option<(&mut [i32], usize)>,
    slots: &[usize; MAX_CHANNELS],
) -> Result<()> {
    assert!(usable() && rows >= 8 && done + rows <= MAX_UNIT && bits.at() / 8 <= UNIT_BYTES);
    if s.quantiser[s.min..=s.max].iter().zip(&s.channels[s.min..=s.max]).any(|(q, c)| *q > c.lsbs) {
        return Err(Error::Damaged("a residual's size"));
    }
    // SAFETY: `usable` was asked, a block reads less than `SLACK` past where it begins, and rows
    // and channels are within what the arrays hold.
    unsafe {
        if s.max - s.min < 4 {
            read_and_predict::<false>(s, which, fast, bits, done, rows);
        } else {
            read_and_predict::<true>(s, which, fast, bits, done, rows);
        }
    }
    if s.protected {
        bits.skip(8);
    }
    if bits.overran() {
        return Err(Error::Damaged("a substream ends too early"));
    }
    let Some((out, channels)) = output else { return Ok(()) };
    assert!(out.len() >= (done + rows) * channels + SPARE && s.last < channels && channels <= MAX_CHANNELS);
    // SAFETY: as above; `deliver` writes whole vectors, eight rows at a time, which `SPARE` is for.
    let good = unsafe {
        rematrix(s, fast, done, rows);
        deliver(s, fast, done, rows, out[done * channels..].as_mut_ptr(), channels, slots)
    };
    if !good {
        return Err(Error::Damaged("samples out of range"));
    }
    Ok(())
}

/// x to the power `n` modulo MLP's polynomial.
const fn power(n: u32) -> i64 {
    let (mut v, mut i) = (1u32, 0);
    while i < n {
        v <<= 1;
        if v & 0x100 != 0 {
            v ^= 0x163;
        }
        i += 1;
    }
    v as i64
}

/// `bits::sums`: the data is folded onto its last 16 bytes, which the tables finish.
#[target_feature(enable = "avx2,pclmulqdq")]
fn folded_sums(data: &[u8]) -> (u8, u8) {
    let turn = _mm_setr_epi8(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0);
    let (fours, rest) = data.as_chunks::<64>();
    macro_rules! load {
        ($from:expr) => {
            // SAFETY: 16 bytes of a slice's array.
            unsafe { _mm_loadu_si128($from.as_ptr().cast()) }
        };
    }
    macro_rules! fold {
        ($v:expr, $by:expr, $next:expr) => {{
            let v = $v;
            _mm_xor_si128(_mm_xor_si128(_mm_clmulepi64_si128::<0x00>(v, $by), _mm_clmulepi64_si128::<0x11>(v, $by)), $next)
        }};
    }
    const NEXT: [i64; 2] = [power(128), power(192)];
    const FOUR: [i64; 2] = [power(512), power(576)];
    let next = _mm_set_epi64x(NEXT[1], NEXT[0]);
    let mut parity = _mm_setzero_si128();
    // The checksum so far, as the bits before what is left.
    let mut v = _mm_cvtsi32_si128(0xa2);
    if let Some((first, more)) = fours.split_first() {
        let four = _mm_set_epi64x(FOUR[1], FOUR[0]);
        macro_rules! each {
            ($b:expr, $i:literal) => {{
                let b = load!($b[16 * $i..16 * $i + 16]);
                parity = _mm_xor_si128(parity, b);
                _mm_shuffle_epi8(b, turn)
            }};
        }
        let mut a = fold!(v, next, each!(first, 0));
        let (mut b, mut c, mut d) = (each!(first, 1), each!(first, 2), each!(first, 3));
        for m in more {
            a = fold!(a, four, each!(m, 0));
            b = fold!(b, four, each!(m, 1));
            c = fold!(c, four, each!(m, 2));
            d = fold!(d, four, each!(m, 3));
        }
        v = fold!(fold!(fold!(a, next, b), next, c), next, d);
    }
    let (blocks, rest) = rest.as_chunks::<16>();
    for b in blocks {
        let b = load!(b);
        parity = _mm_xor_si128(parity, b);
        v = fold!(v, next, _mm_shuffle_epi8(b, turn));
    }
    let parity = _mm_xor_si128(parity, _mm_unpackhi_epi64(parity, parity));
    let p = _mm_cvtsi128_si64(parity) as u64;
    let p = p ^ p >> 32;
    let p = p ^ p >> 16;
    // From 128 bits to 72, and by the tables to 8.
    let high = _mm_clmulepi64_si128::<0x01>(v, _mm_cvtsi64_si128(const { power(64) }));
    let v = _mm_xor_si128(high, _mm_move_epi64(v));
    let crc = bits::remainder(_mm_extract_epi64::<1>(v) as u8, (_mm_cvtsi128_si64(v) as u64).to_be_bytes());
    bits::sums_from((p ^ p >> 8) as u8, crc, rest)
}

/// `bits::sums`, by carry-less multiplication where there is any.
pub fn sums(data: &[u8]) -> (u8, u8) {
    if data.len() >= 32 && usable() && std::is_x86_feature_detected!("pclmulqdq") {
        // SAFETY: the processor has what it takes.
        return unsafe { folded_sums(data) };
    }
    bits::sums(data)
}
