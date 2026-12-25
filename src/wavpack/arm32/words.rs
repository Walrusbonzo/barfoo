//! Reading codes in assembly for 32-bit ARM: whole frames of ordinary and hybrid blocks. It does what
//! `Words::read_any` and `hybrid::Reader::next` do, which follow WavPack 5.9.0 (see COPYING.WavPack).
//!
//! The next word is loaded from where each code begins: a window that is kept would need 64 bits, whose
//! shifts are several instructions each. Silence, very long codes, very large numbers and the last bytes are
//! left to those loops.

use super::super::hybrid::Reader;
use super::super::words::{exp_part, Words, LOG2, MOVES};
use anyhow::Result;
use std::mem::offset_of;

/// What the loops work from.
#[repr(C)]
struct State {
    medians: [[u32; 3]; 2],
    frames: *mut [i32; 2],
    end: *mut [i32; 2],
    /// The code, where its next bit is, and from where on a frame might read too far.
    bytes: *const u8,
    at: usize,
    last: usize,
    /// 0 if the next sample has no code of its own, else -1; and 1 if its class is one higher.
    read: u32,
    more: u32,
    /// For hybrid blocks: the levels, the limits, the second channel's bitrate and 1, and the first one's.
    slow: [u32; 2],
    limits: [u32; 2],
    second: i32,
    bitrate: i32,
    /// From the samples to what is missing from them, in bytes, and the correction file's code.
    missing: usize,
    bytes2: *const u8,
    at2: usize,
    last2: usize,
    exp: *const u8,
    log: *const u8,
    kept: [u32; 3],
}

static EXP: [u8; 256] = {
    let (mut t, mut i) = ([0; 256], 0);
    while i < 256 {
        t[i] = (exp_part(i as u32) - 256) as u8;
        i += 1;
    }
    t
};
static LOG: [u8; 256] = LOG2;

/// More bytes than a frame's codes take and are read from.
const FRAME: usize = 24;

type Run = unsafe extern "C" fn(*mut State) -> usize;
extern "C" {
    /// How many samples of the next frame there are.
    fn barfoo_wv_words_1(s: *mut State) -> usize;
    fn barfoo_wv_words_2(s: *mut State) -> usize;
    fn barfoo_wv_hybrid_1(s: *mut State) -> usize;
    fn barfoo_wv_hybrid_2(s: *mut State) -> usize;
    fn barfoo_wv_both_1(s: *mut State) -> usize;
    fn barfoo_wv_both_2(s: *mut State) -> usize;
}

fn place(w: &Words) -> usize {
    w.at * 8 - w.left as usize
}
fn go_to(w: &mut Words, at: usize) {
    (w.at, w.cache, w.left) = (at / 8, 0, 0);
    w.refill();
    w.consume(at as u32 % 8);
}

impl State {
    fn new(w: &Words, read: u32, more: u32, frames: &mut [[i32; 2]]) -> Self {
        // The numbers written into the code below.
        const {
            assert!(MOVES[0][0].0 == 126 && MOVES[1][0].0 == 128 && MOVES[1][1].0 == 62 && MOVES[2][1].0 == 64);
            assert!(MOVES[2][2].0 == 30 && MOVES[3][2].0 == 32 && MOVES[3][2].1 == 5);
        }
        let range = frames.as_mut_ptr_range();
        State {
            medians: w.medians,
            frames: range.start,
            end: range.end,
            bytes: w.bytes.as_ptr(),
            at: place(w),
            last: w.bytes.len().saturating_sub(FRAME) * 8,
            read,
            more,
            slow: [0; 2],
            limits: [0; 2],
            second: 0,
            bitrate: 0,
            missing: 0,
            bytes2: std::ptr::null(),
            at2: 0,
            last2: usize::MAX,
            exp: EXP.as_ptr(),
            log: LOG.as_ptr(),
            kept: [0; 3],
        }
    }
    /// How many frames were done.
    fn done(&self, frames: &[[i32; 2]]) -> usize {
        (self.frames as usize - frames.as_ptr() as usize) / 8
    }
}

/// `Words::read` for this processor.
pub(in super::super) fn read_words<const N: usize>(w: &mut Words, mut frames: &mut [[i32; 2]]) -> Result<()> {
    while !frames.is_empty() {
        let (idle, more) = match w.held {
            None => (0, 0),
            Some(b) => (1 - b, b),
        };
        let mut s = State::new(w, idle.wrapping_sub(1), more, frames);
        // SAFETY: it begins a frame only where there is one, and code for it.
        let samples = unsafe { (if N == 2 { barfoo_wv_words_2 } else { barfoo_wv_words_1 })(&mut s) };
        go_to(w, s.at);
        w.medians = s.medians;
        w.held = if s.read == 0 { Some(0) } else { (s.more == 1).then_some(1) };
        // Whatever stopped it, and a few frames more so as not to come back for each.
        let done = s.done(frames);
        let few = (frames.len() - done).min(8);
        w.read_any::<N>(&mut frames[done..done + few], samples)?;
        frames = &mut frames[done + few..];
    }
    w.check()
}

/// Reads whole frames of a usual hybrid block for as long as nothing unusual comes. With `REST` also what
/// is missing from them, from the correction file. Returns how many frames it did, and how many samples of
/// the next.
///
/// Only with `Rate::usual`.
pub(in super::super) fn hybrid_frames<const N: usize, const REST: bool>(r: &mut Reader, frames: &mut [[i32; 2]], missing: &mut [[i32; 2]]) -> (usize, usize) {
    assert_eq!(frames.len(), missing.len());
    let mut s = State::new(&r.w, r.idle.wrapping_sub(1), r.up, frames);
    let ([second, bitrate], slow) = r.rate.usual_parts();
    (s.second, s.bitrate, s.slow) = (second + 1, bitrate, slow);
    s.limits = [0, r.rate.limit(1)];
    if REST {
        s.missing = (missing.as_mut_ptr() as usize).wrapping_sub(s.frames as usize);
        (s.bytes2, s.at2, s.last2) = (r.more.bytes.as_ptr(), place(&r.more), r.more.bytes.len().saturating_sub(FRAME) * 8);
    }
    let run: Run = match (N, REST) {
        (2, false) => barfoo_wv_hybrid_2,
        (2, true) => barfoo_wv_both_2,
        (_, false) => barfoo_wv_hybrid_1,
        (_, true) => barfoo_wv_both_1,
    };
    // SAFETY: as in `read_words`, and there is room for as many missing ones.
    let samples = unsafe { run(&mut s) };
    go_to(&mut r.w, s.at);
    if REST {
        go_to(&mut r.more, s.at2);
    }
    r.w.medians = s.medians;
    (r.idle, r.up) = ((s.read == 0) as u32, s.more);
    r.rate.set_usual(s.slow, s.limits[1]);
    (s.done(frames), samples)
}

// r0 is the state, r1 the frame, r3 and r4 the code and where its next bit is, and r6 and r7 `read` and `more`.
std::arch::global_asm!(
    ".pushsection .text.barfoo_wv_words, \"ax\", %progbits",
    ".syntax unified",
    ".arm",
    // The class of channel `c`'s sample: its lowest value goes to r8, and how much more it can be to r9. Its
    // medians move: down by two parts where the class is theirs, up by five where it is a higher one. Leaves
    // by `out` with nothing of it used.
    ".macro barfoo_wv_class c, out",
    "lsr r8, r4, #3",
    "and r9, r4, #7",
    "ldr r8, [r3, r8]",
    "ldr r11, [r0, #12*\\c]",
    "lsr r8, r8, r9",
    "mvn r8, r8",
    "rbit r8, r8",
    "add r12, r11, #128",
    "clz r8, r8",
    "lsr r12, r12, #7",
    "and r8, r8, r6",
    "add r12, r12, r12, lsl #2",
    "cmp r8, #15",
    "bhi \\out",
    "sub r9, r8, r6",
    "add r10, r7, r8, lsr #1",
    "add r4, r4, r9",
    "and r7, r8, #1",
    "mvn r6, r6",
    "cmp r10, #1",
    "sub r6, r6, r7",
    "beq 41f",
    "bhi 42f",
    "add r12, r11, #126",
    "lsr r9, r11, #4",
    "lsr r12, r12, #7",
    "mov r8, #0",
    "sub r11, r11, r12, lsl #1",
    "str r11, [r0, #12*\\c]",
    "b 44f",
    "41:",
    "ldr r5, [r0, #12*\\c+4]",
    "lsr r8, r11, #4",
    "add r11, r11, r12",
    "add r8, r8, #1",
    "add r12, r5, #62",
    "str r11, [r0, #12*\\c]",
    "lsr r9, r5, #4",
    "lsr r12, r12, #6",
    "sub r5, r5, r12, lsl #1",
    "str r5, [r0, #12*\\c+4]",
    "b 44f",
    "42:",
    "ldr r5, [r0, #12*\\c+4]",
    "lsr r8, r11, #4",
    "ldr lr, [r0, #12*\\c+8]",
    "add r11, r11, r12",
    "add r12, r5, #64",
    "add r8, r8, #2",
    "str r11, [r0, #12*\\c]",
    "lsr r12, r12, #6",
    "add r8, r8, r5, lsr #4",
    "add r12, r12, r12, lsl #2",
    "lsr r9, lr, #4",
    "add r5, r5, r12",
    "subs r10, r10, #2",
    "str r5, [r0, #12*\\c+4]",
    "bne 43f",
    "add r12, lr, #30",
    "lsr r12, r12, #5",
    "sub lr, lr, r12, lsl #1",
    "str lr, [r0, #12*\\c+8]",
    "b 44f",
    "43:",
    "add r12, r9, #1",
    "add r11, lr, #32",
    "mla r8, r12, r10, r8",
    "lsr r11, r11, #5",
    "add r11, r11, r11, lsl #2",
    "add lr, lr, r11",
    "str lr, [r0, #12*\\c+8]",
    "44:",
    ".endm",
    // A value from 0 to r9, which the lower ones may take a bit less for: to r10, and the bits after it to r5.
    ".macro barfoo_wv_value bytes, at",
    "lsr r11, \\at, #3",
    "and r12, \\at, #7",
    "ldr r5, [\\bytes, r11]",
    "orr r11, r9, #1",
    "clz r11, r11",
    "lsr r5, r5, r12",
    "rsb r11, r11, #31",
    "mvn r12, #0",
    "bic r10, r5, r12, lsl r11",
    "mov r12, #2",
    "lsr r5, r5, r11",
    "lsl r12, r12, r11",
    "and lr, r5, #1",
    "sub r12, r12, r9",
    "sub r12, r12, #1",
    "cmp r10, r12",
    "addhs r10, lr, r10, lsl #1",
    "lsrhs r5, r5, #1",
    "subhs r10, r10, r12",
    "adc \\at, \\at, r11",
    ".endm",
    ".macro barfoo_wv_word c, out",
    "barfoo_wv_class \\c, \\out",
    "barfoo_wv_value r3, r4",
    "sbfx r11, r5, #0, #1",
    "add r8, r8, r10",
    "add r4, r4, #1",
    "eor r8, r8, r11",
    "str r8, [r1, #4*\\c]",
    ".endm",
    // `Rate::size`: the limit `\\log` stands for.
    ".macro barfoo_wv_limit log, c",
    "and r10, \\log, #255",
    "asr r11, \\log, #8",
    "ldrb r10, [r9, r10]",
    "subs r11, r11, #9",
    "add r10, r10, #256",
    "lslpl r10, r10, r11",
    "rsbmi r11, r11, #0",
    "lsrmi r10, r10, r11",
    "cmp \\log, #0",
    "movle r10, #0",
    "str r10, [r0, #{limits}+4*\\c]",
    ".endm",
    // A frame's limits, by how loud each channel is: the louder one gets more of the bits, but not more than
    // there are.
    ".macro barfoo_wv_limits n",
    "ldr r2, [r0, #{slow}]",
    "ldr r5, [r0, #{bitrate}]",
    "add r2, r2, #128",
    "ldr r9, [r0, #{exp}]",
    "lsr r2, r2, #8",
    ".if \\n == 2",
    "ldr r8, [r0, #{slow}+4]",
    "ldr r10, [r0, #{second}]",
    "add r8, r8, #128",
    "rsb r11, r5, #0",
    "lsr r8, r8, #8",
    "sub r12, r8, r2",
    "add r12, r12, r10",
    "asr r12, r12, #1",
    "cmp r12, r5",
    "movgt r12, r5",
    "cmp r12, r11",
    "movlt r12, r11",
    // The first has all less that, and the second as much more.
    "sub r2, r2, r5",
    "sub r8, r8, r5",
    "add r2, r2, r12",
    "sub r8, r8, r12",
    "add r2, r2, #256",
    "add r8, r8, #256",
    "barfoo_wv_limit r8, 1",
    ".else",
    "sub r2, r2, r5",
    "add r2, r2, #256",
    ".endif",
    "barfoo_wv_limit r2, 0",
    ".endm",
    ".macro barfoo_wv_hybrid c, rest, out",
    "barfoo_wv_class \\c, \\out",
    "ldr r2, [r0, #{limits}+4*\\c]",
    "cmp r2, #0",
    "beq 53f",
    "lsr r11, r4, #3",
    "and r12, r4, #7",
    "ldr r5, [r3, r11]",
    "cmp r9, r2",
    "lsr r5, r5, r12",
    "bls 52f",
    // The next bit says in which half it is, until that is close enough.
    "51:",
    "lsrs r5, r5, #1",
    "add r12, r9, #1",
    "sbc r9, r9, #0",
    "lsr r12, r12, #1",
    "lsr r9, r9, #1",
    "addcs r8, r8, r12",
    "add r4, r4, #1",
    "cmp r9, r2",
    "bhi 51b",
    "52:",
    "add r12, r9, #1",
    "sbfx r2, r5, #0, #1",
    "add r10, r8, r12, lsr #1",
    ".if \\rest",
    // What is missing: the value in that range from the correction file.
    "add r11, r0, #{kept}",
    "stmia r11, {{r6, r7, r10}}",
    "ldr r6, [r0, #{bytes2}]",
    "ldr r7, [r0, #{at2}]",
    "barfoo_wv_value r6, r7",
    "add r8, r8, r10",
    "str r7, [r0, #{at2}]",
    "add r11, r0, #{kept}",
    "ldmia r11, {{r6, r7, r10}}",
    "ldr r12, [r0, #{missing}]",
    "sub r8, r8, r10",
    "add r12, r12, r1",
    "eor r8, r8, r2",
    "sub r8, r8, r2",
    "str r8, [r12, #4*\\c]",
    ".endif",
    "54:",
    // The level goes on by a 256th of the sample's logarithm.
    "add r11, r10, r10, lsr #9",
    "ldr r5, [r0, #{slow}+4*\\c]",
    "clz r12, r11",
    "ldr r9, [r0, #{log}]",
    "lsl r11, r11, r12",
    "add r8, r5, #128",
    "ubfx r11, r11, #23, #8",
    "rsb r12, r12, #32",
    "ldrb r11, [r9, r11]",
    "sub r5, r5, r8, lsr #8",
    "add r5, r5, r12, lsl #8",
    "eor r10, r10, r2",
    "add r5, r5, r11",
    "add r4, r4, #1",
    "str r10, [r1, #4*\\c]",
    "str r5, [r0, #{slow}+4*\\c]",
    ".endm",
    // Without a limit it is exactly as it was, and nothing is missing.
    ".macro barfoo_wv_exact c, rest",
    "barfoo_wv_value r3, r4",
    "add r10, r8, r10",
    "sbfx r2, r5, #0, #1",
    ".if \\rest",
    "ldr r12, [r0, #{missing}]",
    "mov r11, #0",
    "add r12, r12, r1",
    "str r11, [r12, #4*\\c]",
    ".endif",
    "b 54b",
    ".endm",
    ".macro barfoo_wv_reader name, n, hybrid, rest",
    ".p2align 5",
    ".globl \\name",
    ".hidden \\name",
    ".type \\name, %function",
    "\\name:",
    "push {{r4-r11, lr}}",
    "ldr r1, [r0, #{frames}]",
    "ldr r3, [r0, #{bytes}]",
    "ldr r4, [r0, #{at}]",
    "ldr r6, [r0, #{read}]",
    "ldr r7, [r0, #{more}]",
    "20:",
    "ldr r8, [r0, #{end}]",
    "ldr r9, [r0, #{last}]",
    "cmp r1, r8",
    "cmplo r4, r9",
    "bhs 30f",
    // Zeros may come in runs once all first medians are under 2, which one step can bring about. And no
    // class may have more values than a load is sure to have bits for.
    "ldr r8, [r0]",
    "ldr r9, [r0, #12]",
    "ldr r10, [r0, #4]",
    "ldr r11, [r0, #16]",
    "orr r8, r8, r9",
    "ldr r12, [r0, #8]",
    "cmp r8, #4",
    "ldr lr, [r0, #20]",
    "blo 30f",
    "orr r10, r10, r11",
    "orr r12, r12, lr",
    "orr r8, r8, r10",
    "orr r8, r8, r12",
    "cmp r8, #0x10000000",
    "bhs 30f",
    ".if \\hybrid",
    ".if \\rest",
    "ldr r8, [r0, #{at2}]",
    "ldr r9, [r0, #{last2}]",
    "cmp r8, r9",
    "bhs 30f",
    ".endif",
    "barfoo_wv_limits \\n",
    "barfoo_wv_hybrid 0, \\rest, 30f",
    ".if \\n == 2",
    "b 21f",
    "53:",
    "barfoo_wv_exact 0, \\rest",
    "21:",
    "barfoo_wv_hybrid 1, \\rest, 31f",
    ".endif",
    ".else",
    "barfoo_wv_word 0, 30f",
    ".if \\n == 2",
    "barfoo_wv_word 1, 31f",
    ".endif",
    ".endif",
    "add r1, r1, #8",
    "b 20b",
    ".if \\hybrid",
    "53:",
    "barfoo_wv_exact \\n-1, \\rest",
    ".endif",
    "30:",
    "mov r2, #0",
    "b 32f",
    "31:",
    "mov r2, #1",
    "32:",
    "str r1, [r0, #{frames}]",
    "str r4, [r0, #{at}]",
    "str r6, [r0, #{read}]",
    "str r7, [r0, #{more}]",
    "mov r0, r2",
    "pop {{r4-r11, pc}}",
    ".size \\name, . - \\name",
    ".endm",
    "barfoo_wv_reader barfoo_wv_words_1, 1, 0, 0",
    "barfoo_wv_reader barfoo_wv_words_2, 2, 0, 0",
    "barfoo_wv_reader barfoo_wv_hybrid_1, 1, 1, 0",
    "barfoo_wv_reader barfoo_wv_hybrid_2, 2, 1, 0",
    "barfoo_wv_reader barfoo_wv_both_1, 1, 1, 1",
    "barfoo_wv_reader barfoo_wv_both_2, 2, 1, 1",
    ".purgem barfoo_wv_class",
    ".purgem barfoo_wv_value",
    ".purgem barfoo_wv_word",
    ".purgem barfoo_wv_limit",
    ".purgem barfoo_wv_limits",
    ".purgem barfoo_wv_hybrid",
    ".purgem barfoo_wv_exact",
    ".purgem barfoo_wv_reader",
    ".popsection",
    frames = const offset_of!(State, frames),
    end = const offset_of!(State, end),
    bytes = const offset_of!(State, bytes),
    at = const offset_of!(State, at),
    last = const offset_of!(State, last),
    read = const offset_of!(State, read),
    more = const offset_of!(State, more),
    slow = const offset_of!(State, slow),
    limits = const offset_of!(State, limits),
    second = const offset_of!(State, second),
    bitrate = const offset_of!(State, bitrate),
    missing = const offset_of!(State, missing),
    bytes2 = const offset_of!(State, bytes2),
    at2 = const offset_of!(State, at2),
    last2 = const offset_of!(State, last2),
    exp = const offset_of!(State, exp),
    log = const offset_of!(State, log),
    kept = const offset_of!(State, kept),
);
