//! Both modes' encoders and the fast mode's decoder in assembly for 64-bit ARM: the arithmetic of
//! `super::write_fast`, `super::write_plain` and `super::read_fast`, step by step.

pub(super) mod lanes;

use super::{Coder, Filter, High, Shares, Writer, DOWN, MOST_TABLES, ONE, UP};
use crate::flac::{straight, woven};
use std::arch::asm;

const _: () = assert!(std::mem::offset_of!(Shares, inverses) == 0 && std::mem::offset_of!(Shares, shares) == 256 && MOST_TABLES == 32);

/// A byte of each block. `$last` loads the one of the same channel before it, `$byte` itself, and
/// `$check` jumps to `all_out` where the range is too small.
macro_rules! bytes {
    ([$last_a:literal $byte_a:literal $check_a:literal] [$last_b:literal $byte_b:literal $check_b:literal]) => {
        woven!(
            [
                $last_a
                $byte_a
                "and {t}, {t}, #31"
                "ldr {i}, [{x}, {t}, lsl #3]"
                "add {t}, {x}, {t}, lsl #11"
                "add {t}, {t}, #256"
                "umulh {u}, {size}, {i}"
                "ldr {t}, [{t}, {b}, lsl #3]"
                $check_a
                "mul {u}, {t}, {u}"
                // Its high half goes to the start, its low half is the size. That may stay below the
                // start for now: then the size less one is to be added to find the end.
                "add {low}, {low}, {u}"
                "sub {t:w}, {u:w}, #1"
                "mov {size:w}, {u:w}"
                "add {t}, {low}, {t}, lsl #32"
                "eor {t}, {t}, {low}"
                "sub {low}, {low}, {size}"
                "clz {t}, {t}"
                "rev {b}, {low}"
                "and {t}, {t}, #56"
                "str {b}, [{out}]"
                "lsl {size}, {size}, {t}"
                "lsl {low}, {low}, {t}"
                "add {out}, {out}, {t}, lsr #3"
            ]
            [
                $last_b
                $byte_b
                "and {tt}, {tt}, #31"
                "ldr {ii}, [{y}, {tt}, lsl #3]"
                "add {tt}, {y}, {tt}, lsl #11"
                "add {tt}, {tt}, #256"
                "umulh {uu}, {sizf}, {ii}"
                "ldr {tt}, [{tt}, {bb}, lsl #3]"
                $check_b
                "mul {uu}, {tt}, {uu}"
                "add {lov}, {lov}, {uu}"
                "sub {tt:w}, {uu:w}, #1"
                "mov {sizf:w}, {uu:w}"
                "add {tt}, {lov}, {tt}, lsl #32"
                "eor {tt}, {tt}, {lov}"
                "sub {lov}, {lov}, {sizf}"
                "clz {tt}, {tt}"
                "rev {bb}, {lov}"
                "and {tt}, {tt}, #56"
                "str {bb}, [{ouu}]"
                "lsl {sizf}, {sizf}, {tt}"
                "lsl {lov}, {lov}, {tt}"
                "add {ouu}, {ouu}, {tt}, lsr #3"
            ]
        )
    };
}
/// Where the range has become too small for the table: all of it goes out. `$back` is right
/// after the jump to here: further on, the other block's instructions between them would be skipped.
macro_rules! all_out {
    ($low:literal $size:literal $out:literal $i:literal $u:literal, $cold:literal $back:literal) => {
        concat!(
            $cold, ":\n",
            "rev {", $u, "}, {", $low, "}\n",
            "str {", $u, ":w}, [{", $out, "}], #4\n",
            "mov {", $low, "}, xzr\n",
            "mov {", $size, "}, #0x100000000\n",
            "umulh {", $u, "}, {", $size, "}, {", $i, "}\n",
            "b ", $back, "b\n",
        )
    };
}

/// Whether `write_fast` is faster than the compiled loop. Large cores put the instructions in a good
/// order by themselves, and gain nothing.
pub(super) fn fast_encoding() -> bool {
    crate::flac::in_order()
}

/// As in x86.rs.
///
/// # Safety
/// There must be `n` frames at each `data` and one before it, and room at each `out` for eight bytes
/// a byte, and eight more. The tables must all be in use.
pub(super) unsafe fn write_fast<const N: usize>(b: &mut [Writer; 2], n: usize) {
    let [p, q] = b;
    macro_rules! frames {
        ([$($code:expr),*] [$($cold:expr),*] $step:literal) => {
            asm!(
                ".p2align 5",
                "2:",
                $($code,)*
                concat!("add {d}, {d}, #", $step),
                concat!("add {e}, {e}, #", $step),
                "subs {n}, {n}, #1",
                "b.ne 2b",
                "b 3f",
                $($cold,)*
                "3:",
                n = inout(reg) n => _,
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
                t = out(reg) _, b = out(reg) _, i = out(reg) _, u = out(reg) _,
                tt = out(reg) _, bb = out(reg) _, ii = out(reg) _, uu = out(reg) _,
                options(nostack),
            )
        };
    }
    macro_rules! out_of {
        ($a:literal $b:literal $c:literal $d:literal) => {
            concat!(all_out!("low" "size" "out" "i" "u", $a $b), all_out!("lov" "sizf" "ouu" "ii" "uu", $c $d))
        };
    }
    if N == 2 {
        frames! {
            [bytes!(
                ["ldurb {t:w}, [{d}, #-2]" "ldrb {b:w}, [{d}, #0]" "cbz {u}, 301f\n201:"]
                ["ldurb {tt:w}, [{e}, #-2]" "ldrb {bb:w}, [{e}, #0]" "cbz {uu}, 302f\n202:"]
            ), bytes!(
                ["ldurb {t:w}, [{d}, #-1]" "ldrb {b:w}, [{d}, #1]" "cbz {u}, 303f\n203:"]
                ["ldurb {tt:w}, [{e}, #-1]" "ldrb {bb:w}, [{e}, #1]" "cbz {uu}, 304f\n204:"]
            )]
            [out_of!("301" "201" "302" "202"), out_of!("303" "203" "304" "204")]
            "2"
        }
    } else {
        frames! { [bytes!(
                ["ldurb {t:w}, [{d}, #-1]" "ldrb {b:w}, [{d}, #0]" "cbz {u}, 301f\n201:"]
                ["ldurb {tt:w}, [{e}, #-1]" "ldrb {bb:w}, [{e}, #0]" "cbz {uu}, 302f\n202:"]
            )] [out_of!("301" "201" "302" "202")] "1" }
    }
}

/// A bit of each channel: the range coder's part, and beside it the filters', which know the bits
/// beforehand and work out which probabilities the next ones take. `$test` looks at the bit, and
/// `$check` jumps to `settle` where there is something to write.
macro_rules! pair_of_bits {
    ([$test_a:literal $check_a:literal] [$test_b:literal $check_b:literal] $($fade:literal)*) => {
        woven!(
            [
                "fmov {v}, d7"
                "ubfx {s}, {v}, #8, #8"
                "lsr {part:w}, {range:w}, #8"
                "ldr {p:w}, [{table}, {s}, lsl #2]"
                $test_a
                "lsr {t:w}, {p:w}, #16"
                "csel {to:w}, {up:w}, {down:w}, ne"
                "mul {part:w}, {part:w}, {t:w}"
                "sub {to:w}, {to:w}, {p:w}"
                "add {p:w}, {p:w}, {to:w}, asr #8"
                "mvn {t:w}, {part:w}"
                "str {p:w}, [{table}, {s}, lsl #2]"
                "add {range:w}, {range:w}, {t:w}"
                "sub {t:w}, {low:w}, {t:w}"
                "csel {range:w}, {part:w}, {range:w}, ne"
                "csel {low:w}, {low:w}, {t:w}, ne"
                "add {t:w}, {low:w}, {range:w}"
                "eor {t:w}, {t:w}, {low:w}"
                "tst {t:w}, #0xff000000"
                $check_a
                "ubfx {s}, {v}, #40, #8"
                "lsr {part:w}, {range:w}, #8"
                "ldr {p:w}, [{table}, {s}, lsl #2]"
                $test_b
                "lsr {t:w}, {p:w}, #16"
                "csel {to:w}, {up:w}, {down:w}, ne"
                "mul {part:w}, {part:w}, {t:w}"
                "sub {to:w}, {to:w}, {p:w}"
                "add {p:w}, {p:w}, {to:w}, asr #8"
                "mvn {t:w}, {part:w}"
                "str {p:w}, [{table}, {s}, lsl #2]"
                "add {range:w}, {range:w}, {t:w}"
                "sub {t:w}, {low:w}, {t:w}"
                "csel {range:w}, {part:w}, {range:w}, ne"
                "csel {low:w}, {low:w}, {t:w}, ne"
                "add {t:w}, {low:w}, {range:w}"
                "eor {t:w}, {t:w}, {low:w}"
                "tst {t:w}, #0xff000000"
                $check_b
            ]
            [
                "shl v9.2s, v5.2s, #3"
                "cmlt v10.2s, v8.2s, #0"
                "add v11.2s, v7.2s, v9.2s"
                "sub v9.2s, v7.2s, v9.2s"
                "add v8.2s, v8.2s, v8.2s"
                "eor v9.8b, v9.8b, v11.8b"
                "eor v11.8b, v11.8b, v10.8b"
                "cmlt v9.2s, v9.2s, #0"
                "cmlt v11.2s, v11.2s, #0"
                "and v10.8b, v10.8b, v12.8b"
                "orr v11.8b, v11.8b, v13.8b"
                "sub v14.2s, v10.2s, v0.2s"
                "and v11.8b, v11.8b, v9.8b"
                "sub v9.2s, v10.2s, v1.2s"
                "ssra v0.2s, v14.2s, #6"
                "add v6.2s, v6.2s, v11.2s"
                "ssra v1.2s, v9.2s, #4"
                $($fade)*
                "sub v9.2s, v1.2s, v2.2s"
                "ssra v2.2s, v9.2s, #4"
                "sub v9.2s, v2.2s, v3.2s"
                "ssra v3.2s, v9.2s, #4"
                "sub v9.2s, v3.2s, v4.2s"
                "sshr v9.2s, v9.2s, #4"
                "add v4.2s, v4.2s, v9.2s"
                "sub v9.2s, v9.2s, v5.2s"
                "sub v7.2s, v0.2s, v4.2s"
                "ssra v5.2s, v9.2s, #3"
                "mul v9.2s, v5.2s, v6.2s"
                "ssra v7.2s, v9.2s, #2"
            ]
        )
    };
}
/// A bit of a channel by itself. Its filter is waited for: outside the vectors it takes less long.
/// `$bit` puts the bit into all of `x`.
macro_rules! bit {
    ([$test:literal $check:literal $bit:literal] $($fade:literal)*) => {
        woven!(
            [
                $bit
                "add {y:w}, {value:w}, {slope:w}, lsl #3"
                "sub {z:w}, {value:w}, {slope:w}, lsl #3"
                "eor {z:w}, {z:w}, {y:w}"
                "eor {y:w}, {y:w}, {x:w}"
                "and {x:w}, {x:w}, #0x100000"
                "asr {y:w}, {y:w}, #31"
                "asr {z:w}, {z:w}, #31"
                "orr {y:w}, {y:w}, #1"
                "and {y:w}, {y:w}, {z:w}"
                "sub {z:w}, {x:w}, {f1:w}"
                "sub {x:w}, {x:w}, {f2:w}"
                "add {factor:w}, {factor:w}, {y:w}"
                "add {f2:w}, {f2:w}, {x:w}, asr #4"
                "add {f1:w}, {f1:w}, {z:w}, asr #6"
                $($fade)*
                "sub {y:w}, {f2:w}, {f3:w}"
                "add {f3:w}, {f3:w}, {y:w}, asr #4"
                "sub {y:w}, {f3:w}, {f4:w}"
                "add {f4:w}, {f4:w}, {y:w}, asr #4"
                "sub {y:w}, {f4:w}, {f5:w}"
                "asr {y:w}, {y:w}, #4"
                "add {f5:w}, {f5:w}, {y:w}"
                "sub {y:w}, {y:w}, {slope:w}"
                "sub {x:w}, {f1:w}, {f5:w}"
                "add {slope:w}, {slope:w}, {y:w}, asr #3"
                "mul {y:w}, {slope:w}, {factor:w}"
                "add {value:w}, {x:w}, {y:w}, asr #2"
            ]
            [
                "ubfx {s:w}, {value:w}, #8, #8"
                "lsr {part:w}, {range:w}, #8"
                "ldr {p:w}, [{table}, {s}, lsl #2]"
                $test
                "lsr {t:w}, {p:w}, #16"
                "csel {to:w}, {up:w}, {down:w}, ne"
                "mul {part:w}, {part:w}, {t:w}"
                "sub {to:w}, {to:w}, {p:w}"
                "add {p:w}, {p:w}, {to:w}, asr #8"
                "mvn {t:w}, {part:w}"
                "str {p:w}, [{table}, {s}, lsl #2]"
                "add {range:w}, {range:w}, {t:w}"
                "sub {t:w}, {low:w}, {t:w}"
                "csel {range:w}, {part:w}, {range:w}, ne"
                "csel {low:w}, {low:w}, {t:w}, ne"
                "add {t:w}, {low:w}, {range:w}"
                "eor {t:w}, {t:w}, {low:w}"
                "tst {t:w}, #0xff000000"
                $check
            ]
        )
    };
}
/// `Coder::settle`, where there is something to write. `t` has what is different in the two ends.
macro_rules! settle {
    ($cold:literal $back:literal) => {
        concat!(
            $cold, ":\n",
            "clz {t:w}, {t:w}\n",
            "rev {part:w}, {low:w}\n",
            "and {t:w}, {t:w}, #56\n",
            "str {part:w}, [{out}]\n",
            "mvn {range:w}, {range:w}\n",
            "lsl {low}, {low}, {t}\n",
            "lsl {range}, {range}, {t}\n",
            "mov {low:w}, {low:w}\n",
            "mvn {range:w}, {range:w}\n",
            "add {out}, {out}, {t}, lsr #3\n",
            "b ", $back, "b\n",
        )
    };
}

/// `write_plain`.
///
/// # Safety
/// None: all of them have NEON.
pub(super) unsafe fn write<const N: usize>(data: &[u8], state: &mut High, c: &mut Coder, out: &mut [u8], at: usize, limit: usize) -> usize {
    if N == 2 { write_two(data, state, c, out, at, limit) } else { write_one(data, state, c, out, at, limit) }
}
unsafe fn write_two(data: &[u8], state: &mut High, c: &mut Coder, out: &mut [u8], at: usize, limit: usize) -> usize {
    let limit = limit.min(out.len().saturating_sub(super::MOST_AFTER));
    if data.len() < 2 || at >= limit {
        return at;
    }
    let [a, b] = state.filters;
    let mut filters = [
        [a.f1, b.f1],
        [a.f2, b.f2],
        [a.f3, b.f3],
        [a.f4, b.f4],
        [a.f5, b.f5],
        [a.slope, b.slope],
        [a.factor, b.factor],
        [a.value, b.value],
    ];
    let start = out.as_mut_ptr();
    let mut to = start.add(at);
    let (mut low, mut range) = (c.low as u64, c.range as u64);
    macro_rules! bits {
        ($($bits:expr,)*; $($cold:expr,)*) => {
            asm!(
                "ldp d0, d1, [{filters}]",
                "ldp d2, d3, [{filters}, #16]",
                "ldp d4, d5, [{filters}, #32]",
                "ldp d6, d7, [{filters}, #48]",
                "dup v12.2s, {one:w}",
                "movi v13.2s, #1",
                ".p2align 5",
                "2:",
                "ldrb {a:w}, [{data}]",
                "fmov s8, {a:w}",
                "ldrb {b:w}, [{data}, #1]",
                "mov v8.s[1], {b:w}",
                "shl v8.2s, v8.2s, #24",
                $($bits,)*
                "add {data}, {data}, #2",
                "cmp {data}, {end}",
                "ccmp {out}, {limit}, #2, lo",
                "b.lo 2b",
                "b 3f",
                $($cold,)*
                "3:",
                "stp d0, d1, [{filters}]",
                "stp d2, d3, [{filters}, #16]",
                "stp d4, d5, [{filters}, #32]",
                "stp d6, d7, [{filters}, #48]",
                filters = in(reg) &raw mut filters,
                table = in(reg) &raw mut state.table,
                one = in(reg) ONE,
                up = in(reg) UP,
                down = in(reg) DOWN,
                data = inout(reg) data.as_ptr() => _,
                end = in(reg) data.as_ptr().add(data.len() & !1),
                out = inout(reg) to,
                limit = in(reg) start.add(limit),
                low = inout(reg) low,
                range = inout(reg) range,
                a = out(reg) _, b = out(reg) _, v = out(reg) _, s = out(reg) _, p = out(reg) _,
                part = out(reg) _, t = out(reg) _, to = out(reg) _,
                out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _,
                out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _, out("v14") _,
                options(nostack),
            )
        };
    }
    bits! {
        pair_of_bits!(["tst {a:w}, #128" "b.eq 301f\n201:"] ["tst {b:w}, #128" "b.eq 302f\n202:"]),
        pair_of_bits!(["tst {a:w}, #64" "b.eq 303f\n203:"] ["tst {b:w}, #64" "b.eq 304f\n204:"]),
        pair_of_bits!(["tst {a:w}, #32" "b.eq 305f\n205:"] ["tst {b:w}, #32" "b.eq 306f\n206:"]),
        pair_of_bits!(["tst {a:w}, #16" "b.eq 307f\n207:"] ["tst {b:w}, #16" "b.eq 308f\n208:"]),
        pair_of_bits!(["tst {a:w}, #8" "b.eq 309f\n209:"] ["tst {b:w}, #8" "b.eq 310f\n210:"]),
        pair_of_bits!(["tst {a:w}, #4" "b.eq 311f\n211:"] ["tst {b:w}, #4" "b.eq 312f\n212:"]),
        pair_of_bits!(["tst {a:w}, #2" "b.eq 313f\n213:"] ["tst {b:w}, #2" "b.eq 314f\n214:"]),
        pair_of_bits!(["tst {a:w}, #1" "b.eq 315f\n215:"] ["tst {b:w}, #1" "b.eq 316f\n216:"] "srshr v11.2s, v6.2s, #10" "sub v6.2s, v6.2s, v11.2s"),
        ;
        settle!("301" "201"), settle!("302" "202"),
        settle!("303" "203"), settle!("304" "204"),
        settle!("305" "205"), settle!("306" "206"),
        settle!("307" "207"), settle!("308" "208"),
        settle!("309" "209"), settle!("310" "210"),
        settle!("311" "211"), settle!("312" "212"),
        settle!("313" "213"), settle!("314" "214"),
        settle!("315" "215"), settle!("316" "216"),
    }
    (c.low, c.range) = (low as u32, range as u32);
    let [f1, f2, f3, f4, f5, slope, factor, value] = filters;
    for (i, g) in state.filters.iter_mut().enumerate() {
        *g = Filter { f1: f1[i], f2: f2[i], f3: f3[i], f4: f4[i], f5: f5[i], slope: slope[i], factor: factor[i], value: value[i] };
    }
    to.offset_from(start) as usize
}
unsafe fn write_one(data: &[u8], state: &mut High, c: &mut Coder, out: &mut [u8], at: usize, limit: usize) -> usize {
    let limit = limit.min(out.len().saturating_sub(super::MOST_AFTER));
    if data.is_empty() || at >= limit {
        return at;
    }
    let f = &mut state.filters[0];
    let range = out.as_mut_ptr_range();
    let mut to = range.start.wrapping_add(at);
    let (mut low, mut size) = (c.low as u64, c.range as u64);
    // A byte writes less than there is after `limit`.
    asm!(
        ".p2align 5",
        "2:",
        "ldrb {a:w}, [{data}], #1",
        bit!(["tst {a:w}, #128" "b.eq 301f\n201:" "sbfx {x:w}, {a:w}, #7, #1"]),
        bit!(["tst {a:w}, #64" "b.eq 302f\n202:" "sbfx {x:w}, {a:w}, #6, #1"]),
        bit!(["tst {a:w}, #32" "b.eq 303f\n203:" "sbfx {x:w}, {a:w}, #5, #1"]),
        bit!(["tst {a:w}, #16" "b.eq 304f\n204:" "sbfx {x:w}, {a:w}, #4, #1"]),
        bit!(["tst {a:w}, #8" "b.eq 305f\n205:" "sbfx {x:w}, {a:w}, #3, #1"]),
        bit!(["tst {a:w}, #4" "b.eq 306f\n206:" "sbfx {x:w}, {a:w}, #2, #1"]),
        bit!(["tst {a:w}, #2" "b.eq 307f\n207:" "sbfx {x:w}, {a:w}, #1, #1"]),
        bit!(["tst {a:w}, #1" "b.eq 308f\n208:" "sbfx {x:w}, {a:w}, #0, #1"] "add {y:w}, {factor:w}, #512" "sub {factor:w}, {factor:w}, {y:w}, asr #10"),
        "cmp {data}, {end}",
        "ccmp {out}, {limit}, #2, lo",
        "b.lo 2b",
        "b 3f",
        settle!("301" "201"),
        settle!("302" "202"),
        settle!("303" "203"),
        settle!("304" "204"),
        settle!("305" "205"),
        settle!("306" "206"),
        settle!("307" "207"),
        settle!("308" "208"),
        "3:",
        table = in(reg) &raw mut state.table,
        up = in(reg) UP,
        down = in(reg) DOWN,
        data = inout(reg) data.as_ptr() => _,
        end = in(reg) data.as_ptr_range().end,
        out = inout(reg) to,
        limit = in(reg) range.start.add(limit),
        low = inout(reg) low,
        range = inout(reg) size,
        f1 = inout(reg) f.f1, f2 = inout(reg) f.f2, f3 = inout(reg) f.f3, f4 = inout(reg) f.f4, f5 = inout(reg) f.f5,
        slope = inout(reg) f.slope, factor = inout(reg) f.factor, value = inout(reg) f.value,
        a = out(reg) _, s = out(reg) _, p = out(reg) _, part = out(reg) _, t = out(reg) _, to = out(reg) _,
        x = out(reg) _, y = out(reg) _, z = out(reg) _,
        options(nostack),
    );
    (c.low, c.range) = (low as u32, size as u32);
    to.offset_from(range.start) as usize
}

/// Two blocks of the fast mode, on their way through `super::read_fast`.
pub(super) struct Reader {
    pub bins: *const super::Bin,
    pub text: *const u8,
    pub at: *const u8,
    pub out: *mut u8,
    pub low: u64,
    /// One more than the range.
    pub size: u64,
    pub value: u64,
    pub last: [usize; 2],
}
const _: () = {
    use super::Bin;
    use std::mem::offset_of;
    assert!(size_of::<Bin>() == 1088 && offset_of!(Bin, share) == 0 && offset_of!(Bin, total) == 1024);
    assert!(offset_of!(Bin, lookup) == 1028 && offset_of!(Bin, inverse) == 1032);
};

/// A byte of each block: `super::read_fast`'s arithmetic, step by step. `$last` is the name of the
/// register that has the one of the same channel before it.
macro_rules! read_bytes {
    ([$bin_a:literal $check_a:literal $byte_a:literal $share_a:literal $store_a:literal]
     [$bin_b:literal $check_b:literal $byte_b:literal $share_b:literal $store_b:literal]) => {
        woven!(
            [
                $bin_a
                "add {t}, {t}, {t}, lsr #4"
                "add {t}, {t}, {bins}"
                "ldr {u}, [{t}, #1032]"
                "umulh {u}, {size}, {u}"
                $check_a
                "ldr {b:w}, [{t}, #1024]"
                "udiv {e:w}, {value:w}, {u:w}"
                "cmp {e:w}, {b:w}\nb.hs 5f"
                "ldr {b:w}, [{t}, #1028]"
                "add {e:w}, {e:w}, {b:w}"
                $byte_a
                $share_a
                $store_a
                "lsr {b:w}, {e:w}, #16"
                "and {e:w}, {e:w}, #0xffff"
                "mul {b:w}, {b:w}, {u:w}"
                "mul {e:w}, {e:w}, {u:w}"
                "add {low:w}, {low:w}, {b:w}"
                "sub {value:w}, {value:w}, {b:w}"
                "add {t:w}, {low:w}, {e:w}"
                "ldr {b:w}, [{at}]"
                "sub {t:w}, {t:w}, #1"
                "eor {t:w}, {t:w}, {low:w}"
                "rev {b:w}, {b:w}"
                "clz {t:w}, {t:w}"
                "orr {value}, {b}, {value}, lsl #32"
                "and {t:w}, {t:w}, #56"
                "lsl {value}, {value}, {t}"
                "lsl {low}, {low}, {t}"
                "lsl {size}, {e}, {t}"
                "lsr {value}, {value}, #32"
                "mov {low:w}, {low:w}"
                "add {at}, {at}, {t}, lsr #3"
            ]
            [
                $bin_b
                "add {tt}, {tt}, {tt}, lsr #4"
                "add {tt}, {tt}, {binz}"
                "ldr {uu}, [{tt}, #1032]"
                "umulh {uu}, {sizf}, {uu}"
                $check_b
                "ldr {bb:w}, [{tt}, #1024]"
                "udiv {ee:w}, {valuf:w}, {uu:w}"
                "cmp {ee:w}, {bb:w}\nb.hs 5f"
                "ldr {bb:w}, [{tt}, #1028]"
                "add {ee:w}, {ee:w}, {bb:w}"
                $byte_b
                $share_b
                $store_b
                "lsr {bb:w}, {ee:w}, #16"
                "and {ee:w}, {ee:w}, #0xffff"
                "mul {bb:w}, {bb:w}, {uu:w}"
                "mul {ee:w}, {ee:w}, {uu:w}"
                "add {lov:w}, {lov:w}, {bb:w}"
                "sub {valuf:w}, {valuf:w}, {bb:w}"
                "add {tt:w}, {lov:w}, {ee:w}"
                "ldr {bb:w}, [{au}]"
                "sub {tt:w}, {tt:w}, #1"
                "eor {tt:w}, {tt:w}, {lov:w}"
                "rev {bb:w}, {bb:w}"
                "clz {tt:w}, {tt:w}"
                "orr {valuf}, {bb}, {valuf}, lsl #32"
                "and {tt:w}, {tt:w}, #56"
                "lsl {valuf}, {valuf}, {tt}"
                "lsl {lov}, {lov}, {tt}"
                "lsl {sizf}, {ee}, {tt}"
                "lsr {valuf}, {valuf}, #32"
                "mov {lov:w}, {lov:w}"
                "add {au}, {au}, {tt}, lsr #3"
            ]
        )
    };
}
/// Where the range has become too small for the table: from here on the value is whole again.
macro_rules! start_again {
    ($cold:literal $back:literal $value:literal $low:literal $size:literal $at:literal $t:literal $u:literal) => {
        concat!(
            $cold, ":\n",
            "ldr {", $value, ":w}, [{", $at, "}], #4\n",
            "ldr {", $u, "}, [{", $t, "}, #1032]\n",
            "mov {", $low, "}, xzr\n",
            "mov {", $size, "}, #0x100000000\n",
            "rev {", $value, ":w}, {", $value, ":w}\n",
            "umulh {", $u, "}, {", $size, "}, {", $u, "}\n",
            "b ", $back, "b\n",
        )
    };
}

/// Decodes `n` frames, 1 or more, of `N` channels of two blocks by turns. False when one is damaged.
///
/// # Safety
/// There must be 32 tables each, room for the frames at each `out`, and at each `at` eight bytes a
/// byte and four more.
pub(super) unsafe fn read_fast<const N: usize>(b: &mut [Reader; 2], n: usize) -> bool {
    let [p, q] = b;
    let mut n = n;
    macro_rules! frames {
        ([$($code:expr),*] [$($cold:expr),*]) => {
            asm!(
                ".p2align 5",
                "2:",
                $($code,)*
                "subs x30, x30, #1",
                "b.ne 2b",
                "b 3f",
                $($cold,)*
                "5:",
                "mov x30, #1",
                "3:",
                bins = in(reg) p.bins, text = in(reg) p.text, at = inout(reg) p.at, out = inout(reg) p.out,
                low = inout(reg) p.low, size = inout(reg) p.size, value = inout(reg) p.value,
                last = inout(reg) p.last[0], lass = inout(reg) p.last[1],
                binz = in(reg) q.bins, texu = in(reg) q.text, au = inout(reg) q.at, ouu = inout(reg) q.out,
                lov = inout(reg) q.low, sizf = inout(reg) q.size, valuf = inout(reg) q.value,
                lbst = inout(reg) q.last[0], lbss = inout(reg) q.last[1],
                t = out(reg) _, u = out(reg) _, e = out(reg) _, b = out(reg) _,
                tt = out(reg) _, uu = out(reg) _, ee = out(reg) _, bb = out(reg) _,
                inout("x30") n,
                options(nostack),
            )
        };
    }
    if N == 2 {
        frames! {
            [
                read_bytes!(
                    ["ubfiz {t}, {last}, #10, #5" "cbz {u}, 301f\n201:" "ldrb {last:w}, [{text}, {e}]" "ldr {e:w}, [{t}, {last}, lsl #2]" "strb {last:w}, [{out}], #1"]
                    ["ubfiz {tt}, {lbst}, #10, #5" "cbz {uu}, 302f\n202:" "ldrb {lbst:w}, [{texu}, {ee}]" "ldr {ee:w}, [{tt}, {lbst}, lsl #2]" "strb {lbst:w}, [{ouu}], #1"]
                ),
                read_bytes!(
                    ["ubfiz {t}, {lass}, #10, #5" "cbz {u}, 303f\n203:" "ldrb {lass:w}, [{text}, {e}]" "ldr {e:w}, [{t}, {lass}, lsl #2]" "strb {lass:w}, [{out}], #1"]
                    ["ubfiz {tt}, {lbss}, #10, #5" "cbz {uu}, 304f\n204:" "ldrb {lbss:w}, [{texu}, {ee}]" "ldr {ee:w}, [{tt}, {lbss}, lsl #2]" "strb {lbss:w}, [{ouu}], #1"]
                )
            ]
            [
                start_again!("301" "201" "value" "low" "size" "at" "t" "u"),
                start_again!("302" "202" "valuf" "lov" "sizf" "au" "tt" "uu"),
                start_again!("303" "203" "value" "low" "size" "at" "t" "u"),
                start_again!("304" "204" "valuf" "lov" "sizf" "au" "tt" "uu")
            ]
        }
    } else {
        frames! {
            [
                read_bytes!(
                    ["ubfiz {t}, {last}, #10, #5" "cbz {u}, 301f\n201:" "ldrb {last:w}, [{text}, {e}]" "ldr {e:w}, [{t}, {last}, lsl #2]" "strb {last:w}, [{out}], #1"]
                    ["ubfiz {tt}, {lbst}, #10, #5" "cbz {uu}, 302f\n202:" "ldrb {lbst:w}, [{texu}, {ee}]" "ldr {ee:w}, [{tt}, {lbst}, lsl #2]" "strb {lbst:w}, [{ouu}], #1"]
                )
            ]
            [
                start_again!("301" "201" "value" "low" "size" "at" "t" "u"),
                start_again!("302" "202" "valuf" "lov" "sizf" "au" "tt" "uu"),
                "/* {lass} {lbss} */"
            ]
        }
    }
    n == 0
}
