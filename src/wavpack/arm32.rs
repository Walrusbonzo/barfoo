//! Undoing predictions in assembly for 32-bit ARM. The arithmetic is that of `predict`, which follows
//! WavPack 5.9.0 (see COPYING.WavPack).
//!
//! A weight times a sample can have more than 32 bits. One instruction gives such a product's upper half,
//! rounded: with samples shifted up by 2 and weights by 20 that is what `predict::apply` gives. So the
//! frames are shifted once for all predictors, in a copy, whose first rows are what each looks back at.
//! Where numbers are too large for that, which no sound file of up to 24 bits has, the frames are left as
//! they are for the ordinary loops.

pub(super) mod words;

use super::predict::Pass;
use crate::flac::neon::*;

/// Whether to use what is here. `BARFOO_WAVPACK=plain` forces the portable code, for testing.
pub(super) fn usable() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| std::env::var_os("BARFOO_WAVPACK").is_none_or(|v| v != "plain"))
}

/// The most frames at a time.
const MOST: usize = 2048;
/// As far as a term looks back.
const BACK: usize = 8;
const SAMPLE: i32 = 2;
const WEIGHT: u32 = 20;
/// Samples stay under this, shifted: then no prediction has more than 32 bits.
const LIMIT: i32 = 1 << 27;

/// What a predictor changes, and its delta before that.
#[repr(C)]
struct State {
    delta: i32,
    weights: [i32; 2],
}

/// The frames from the first one up to the end, which mustn't be the first. Says whether a weight was too
/// large.
type Run = unsafe extern "C" fn(*mut [i32; 2], *const [i32; 2], *mut State) -> u32;
extern "C" {
    /// All of so many eights of numbers, not none, with as much `more` each, by a bitwise or.
    fn barfoo_wv_or(from: *const i32, eights: usize, more: i32) -> i32;
    fn barfoo_wv_17_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_18_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_17_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_18_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_x1_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_x2_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_x3_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_1_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_2_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_3_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_4_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_5_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_6_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_7_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_8_2(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_1_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_2_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_3_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_4_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_5_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_6_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_7_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
    fn barfoo_wv_delay_8_1(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) -> u32;
}
static DELAY_2: [Run; 8] = [barfoo_wv_delay_1_2, barfoo_wv_delay_2_2, barfoo_wv_delay_3_2, barfoo_wv_delay_4_2, barfoo_wv_delay_5_2, barfoo_wv_delay_6_2, barfoo_wv_delay_7_2, barfoo_wv_delay_8_2];
static DELAY_1: [Run; 8] = [barfoo_wv_delay_1_1, barfoo_wv_delay_2_1, barfoo_wv_delay_3_1, barfoo_wv_delay_4_1, barfoo_wv_delay_5_1, barfoo_wv_delay_6_1, barfoo_wv_delay_7_1, barfoo_wv_delay_8_1];

/// How many frames at a time each does.
fn run_of(term: i32, n: usize) -> (Run, usize) {
    match (term, n) {
        (17, 2) => (barfoo_wv_17_2, 2),
        (18, 2) => (barfoo_wv_18_2, 2),
        (17, _) => (barfoo_wv_17_1, 2),
        (18, _) => (barfoo_wv_18_1, 2),
        (-1, _) => (barfoo_wv_x1_2, 1),
        (-2, _) => (barfoo_wv_x2_2, 1),
        (-3, _) => (barfoo_wv_x3_2, 1),
        (_, 2) => (DELAY_2[term as usize - 1], 1),
        _ => (DELAY_1[term as usize - 1], 1),
    }
}

/// Copies `from` to `to`, shifted by `by`: down where that is negative.
#[inline(always)]
fn shifted(from: &[[i32; 2]], to: &mut [[i32; 2]], by: i32) {
    let (from, to) = (from.as_flattened(), to.as_flattened_mut());
    assert!(from.len() == to.len());
    let ((from, last), (to, end)) = (from.as_chunks::<8>(), to.as_chunks_mut::<8>());
    // SAFETY: all of them have NEON, and eight numbers are read and written where there are as many.
    unsafe {
        let by = vdupq_n_s32(by);
        for (from, to) in from.iter().zip(to) {
            let (a, b) = (vld1q_s32(from.as_ptr()), vld1q_s32(from.as_ptr().add(4)));
            vst1q_s32(to.as_mut_ptr(), vshlq_s32(a, by));
            vst1q_s32(to.as_mut_ptr().add(4), vshlq_s32(b, by));
        }
    }
    for (from, to) in last.iter().zip(end) {
        *to = if by > 0 { from << by } else { from >> -by };
    }
}
/// Whether all are from -`limit`, a power of two, to under `limit`.
#[inline(always)]
fn within(frames: &[[i32; 2]], limit: i32) -> bool {
    let (eights, last) = frames.as_flattened().as_chunks::<8>();
    // With as much more they are under twice that, and have no higher bits.
    let mut all = last.iter().fold(0, |all, v| all | v.wrapping_add(limit));
    if !eights.is_empty() {
        // SAFETY: so many numbers are there.
        all |= unsafe { barfoo_wv_or(eights.as_ptr().cast(), eights.len(), limit) };
    }
    all as u32 / 2 < limit as u32
}

/// Undoes the predictions of `frames`, one predictor after the other. False when they are to be undone by
/// other means: then nothing has changed.
pub(super) fn passes(passes: &mut [Pass], frames: &mut [[i32; 2]], n: usize) -> bool {
    let len = frames.len();
    if !(16..=MOST).contains(&len) || !usable() {
        return false;
    }
    let mut rows = [[0; 2]; BACK + MOST];
    if !within(frames, LIMIT >> SAMPLE) {
        return false;
    }
    shifted(frames, &mut rows[BACK..BACK + len], SAMPLE);
    let mut after = Vec::with_capacity(passes.len());
    for pass in passes.iter() {
        let mut pass = pass.clone();
        let term = pass.term();
        for back in 1..=super::wave::reach(term) {
            for c in 0..n {
                let v = pass.sample(c, 0, back);
                if !(-LIMIT >> SAMPLE..LIMIT >> SAMPLE).contains(&v) {
                    return false;
                }
                rows[BACK - back][c] = v << SAMPLE;
            }
        }
        let weights = pass.weights();
        if weights.iter().any(|w| w.abs() >= 2048) {
            return false;
        }
        let mut s = State { delta: pass.delta() << WEIGHT, weights: weights.map(|w| w << WEIGHT) };
        let (run, step) = run_of(term, n);
        let done = len / step * step;
        let first = rows[BACK..].as_mut_ptr();
        // SAFETY: there are so many rows, and those before them that it looks back at.
        if unsafe { run(first, first.add(done), &mut s) } != 0 || !within(&rows[BACK..BACK + done], LIMIT) {
            return false;
        }
        for c in 0..n {
            pass.set_weight(c, s.weights[c] >> WEIGHT);
            for back in 1..=super::wave::reach(term) {
                pass.set_sample(c, done, back, rows[BACK + done - back][c] >> SAMPLE);
            }
        }
        for i in done..len {
            let mut last = [rows[BACK + i].map(|v| v >> SAMPLE)];
            pass.process::<false>(&mut last, n, i);
            if !within(&last, LIMIT >> SAMPLE) {
                return false;
            }
            rows[BACK + i] = last[0].map(|v| v << SAMPLE);
        }
        after.push(pass);
    }
    shifted(&rows[BACK..BACK + len], frames, -SAMPLE);
    passes.iter_mut().zip(after).for_each(|(p, new)| *p = new);
    true
}

// r0 is the frame, r1 the end, r2 the delta, r3 and r4 the weights, and r5 to r8 what the terms from -3 to -1,
// 17 and 18 look back at. The order of the instructions was found by a program, to leave the least time
// unused on a Cortex-A55, by the times they take.
std::arch::global_asm!(
    ".pushsection .text.barfoo_wv, \"ax\", %progbits",
    ".syntax unified",
    ".arm",
    ".macro barfoo_wv_begin name",
    ".p2align 5",
    ".globl \\name",
    ".hidden \\name",
    ".type \\name, %function",
    "\\name:",
    "push {{r2, r4-r11, lr}}",
    "ldmia r2, {{r2-r4}}",
    // The flag that says that something saturated.
    "msr APSR_nzcvq, #0",
    ".endm",
    ".macro barfoo_wv_end",
    "mrs r0, APSR",
    "ldr r12, [sp], #4",
    "and r0, r0, #0x8000000",
    "stmia r12, {{r2-r4}}",
    "pop {{r4-r11, pc}}",
    ".endm",
    "barfoo_wv_begin barfoo_wv_17_2",
    "ldr r5, [r0, #-8]",
    "ldr r6, [r0, #-16]",
    "ldr r7, [r0, #-4]",
    "ldr r8, [r0, #-12]",
    "2:",
    "rsb r9, r6, r5, lsl #1",
    "ldr r6, [r0, #0]",
    "rsb r10, r8, r7, lsl #1",
    "ldr r8, [r0, #4]",
    "eor r11, r6, r9",
    "eor r12, r8, r10",
    "eor lr, r2, r11, asr #31",
    "sub lr, lr, r11, asr #31",
    "eor r11, r2, r12, asr #31",
    "sub r11, r11, r12, asr #31",
    "smmulr r12, r9, r3",
    "cmp r6, #0",
    "cmpne r9, #0",
    "qaddne r3, r3, lr",
    "smmulr lr, r10, r4",
    "add r6, r6, r12, lsl #2",
    "cmp r8, #0",
    "cmpne r10, #0",
    "qaddne r4, r4, r11",
    "rsb r9, r5, r6, lsl #1",
    "add r8, r8, lr, lsl #2",
    "str r6, [r0, #0]",
    "ldr r5, [r0, #8]",
    "rsb r12, r7, r8, lsl #1",
    "ldr r7, [r0, #12]",
    "str r8, [r0, #4]",
    "eor r10, r5, r9",
    "eor r11, r2, r10, asr #31",
    "eor lr, r7, r12",
    "sub r11, r11, r10, asr #31",
    "eor r10, r2, lr, asr #31",
    "sub r10, r10, lr, asr #31",
    "smmulr lr, r9, r3",
    "cmp r5, #0",
    "cmpne r9, #0",
    "qaddne r3, r3, r11",
    "add r5, r5, lr, lsl #2",
    "smmulr r11, r12, r4",
    "cmp r7, #0",
    "cmpne r12, #0",
    "qaddne r4, r4, r10",
    "add r7, r7, r11, lsl #2",
    "str r5, [r0, #8]",
    "str r7, [r0, #12]",
    "add r0, r0, #16",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    "barfoo_wv_begin barfoo_wv_18_2",
    "ldr r5, [r0, #-8]",
    "ldr r6, [r0, #-16]",
    "ldr r7, [r0, #-4]",
    "ldr r8, [r0, #-12]",
    "2:",
    "add r9, r5, r5, lsl #1",
    "add r10, r7, r7, lsl #1",
    "sub r9, r9, r6",
    "ldr r6, [r0, #0]",
    "sub r10, r10, r8",
    "asr r9, r9, #1",
    "ldr r8, [r0, #4]",
    "bic r9, r9, #3",
    "asr r10, r10, #1",
    "eor r11, r6, r9",
    "eor r12, r2, r11, asr #31",
    "bic r10, r10, #3",
    "eor lr, r8, r10",
    "sub r12, r12, r11, asr #31",
    "eor r11, r2, lr, asr #31",
    "sub r11, r11, lr, asr #31",
    "smmulr lr, r9, r3",
    "cmp r6, #0",
    "cmpne r9, #0",
    "qaddne r3, r3, r12",
    "smmulr r12, r10, r4",
    "add r6, r6, lr, lsl #2",
    "cmp r8, #0",
    "cmpne r10, #0",
    "qaddne r4, r4, r11",
    "add r8, r8, r12, lsl #2",
    "add r9, r6, r6, lsl #1",
    "str r6, [r0, #0]",
    "sub r9, r9, r5",
    "add lr, r8, r8, lsl #1",
    "ldr r5, [r0, #8]",
    "asr r9, r9, #1",
    "sub lr, lr, r7",
    "ldr r7, [r0, #12]",
    "bic r9, r9, #3",
    "asr lr, lr, #1",
    "eor r10, r5, r9",
    "bic lr, lr, #3",
    "eor r11, r2, r10, asr #31",
    "eor r12, r7, lr",
    "str r8, [r0, #4]",
    "sub r11, r11, r10, asr #31",
    "eor r10, r2, r12, asr #31",
    "sub r10, r10, r12, asr #31",
    "smmulr r12, r9, r3",
    "cmp r5, #0",
    "cmpne r9, #0",
    "qaddne r3, r3, r11",
    "smmulr r11, lr, r4",
    "add r5, r5, r12, lsl #2",
    "cmp r7, #0",
    "cmpne lr, #0",
    "qaddne r4, r4, r10",
    "add r7, r7, r11, lsl #2",
    "str r5, [r0, #8]",
    "str r7, [r0, #12]",
    "add r0, r0, #16",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    "barfoo_wv_begin barfoo_wv_x1_2",
    "ldr r5, [r0, #-8]",
    "ldr r6, [r0, #-4]",
    "2:",
    "smmulr r7, r6, r3",
    "ldr r8, [r0, #0]",
    "ldr r9, [r0, #4]",
    "eor r10, r8, r6",
    "add r11, r8, r7, lsl #2",
    "eor r12, r2, r10, asr #31",
    "smmulr lr, r11, r4",
    "str r11, [r0, #0]",
    "sub r12, r12, r10, asr #31",
    "eor r7, r9, r11",
    "eor r10, r2, r7, asr #31",
    "cmp r8, #0",
    "cmpne r6, #0",
    "qaddne r3, r3, r12",
    "sub r10, r10, r7, asr #31",
    "add r12, r9, lr, lsl #2",
    "cmp r3, #0x40000000",
    "movgt r3, #0x40000000",
    "cmn r3, #0x40000000",
    "movlt r3, #0xc0000000",
    "cmp r9, #0",
    "cmpne r11, #0",
    "qaddne r4, r4, r10",
    "cmp r4, #0x40000000",
    "movgt r4, #0x40000000",
    "cmn r4, #0x40000000",
    "movlt r4, #0xc0000000",
    "mov r6, r12",
    "str r12, [r0, #4]",
    "add r0, r0, #8",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    "barfoo_wv_begin barfoo_wv_x2_2",
    "ldr r5, [r0, #-8]",
    "ldr r6, [r0, #-4]",
    "2:",
    "smmulr r7, r5, r4",
    "ldr r8, [r0, #4]",
    "ldr r9, [r0, #0]",
    "add r10, r8, r7, lsl #2",
    "eor r11, r8, r5",
    "eor r12, r2, r11, asr #31",
    "smmulr lr, r10, r3",
    "str r10, [r0, #4]",
    "sub r12, r12, r11, asr #31",
    "eor r7, r9, r10",
    "eor r11, r2, r7, asr #31",
    "cmp r8, #0",
    "cmpne r5, #0",
    "qaddne r4, r4, r12",
    "sub r11, r11, r7, asr #31",
    "add r8, r9, lr, lsl #2",
    "cmp r4, #0x40000000",
    "movgt r4, #0x40000000",
    "cmn r4, #0x40000000",
    "movlt r4, #0xc0000000",
    "mov r5, r8",
    "str r8, [r0, #0]",
    "cmp r9, #0",
    "cmpne r10, #0",
    "qaddne r3, r3, r11",
    "cmp r3, #0x40000000",
    "movgt r3, #0x40000000",
    "cmn r3, #0x40000000",
    "movlt r3, #0xc0000000",
    "add r0, r0, #8",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    "barfoo_wv_begin barfoo_wv_x3_2",
    "ldr r5, [r0, #-8]",
    "ldr r6, [r0, #-4]",
    "2:",
    "ldr r7, [r0, #0]",
    "smmulr r8, r6, r3",
    "smmulr r9, r5, r4",
    "ldr r10, [r0, #4]",
    "eor r11, r7, r6",
    "add r12, r7, r8, lsl #2",
    "eor lr, r2, r11, asr #31",
    "add r8, r10, r9, lsl #2",
    "str r12, [r0, #0]",
    "sub lr, lr, r11, asr #31",
    "eor r9, r10, r5",
    "eor r11, r2, r9, asr #31",
    "str r8, [r0, #4]",
    "cmp r7, #0",
    "cmpne r6, #0",
    "qaddne r3, r3, lr",
    "sub r11, r11, r9, asr #31",
    "mov r6, r8",
    "cmp r3, #0x40000000",
    "movgt r3, #0x40000000",
    "cmn r3, #0x40000000",
    "movlt r3, #0xc0000000",
    "cmp r10, #0",
    "cmpne r5, #0",
    "qaddne r4, r4, r11",
    "mov r5, r12",
    "cmp r4, #0x40000000",
    "movgt r4, #0x40000000",
    "cmn r4, #0x40000000",
    "movlt r4, #0xc0000000",
    "add r0, r0, #8",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    ".irp term, 1, 2, 3, 4, 5, 6, 7, 8",
    "barfoo_wv_begin barfoo_wv_delay_\\term\\()_2",
    "2:",
    "ldr r5, [r0, #-8*\\term+0]",
    "ldr r6, [r0, #0]",
    "ldr r7, [r0, #-8*\\term+4]",
    "ldr r8, [r0, #4]",
    "smmulr r9, r5, r3",
    "eor r10, r6, r5",
    "smmulr r11, r7, r4",
    "eor r12, r2, r10, asr #31",
    "sub r12, r12, r10, asr #31",
    "eor lr, r8, r7",
    "eor r10, r2, lr, asr #31",
    "cmp r6, #0",
    "cmpne r5, #0",
    "qaddne r3, r3, r12",
    "sub r10, r10, lr, asr #31",
    "add r6, r6, r9, lsl #2",
    "cmp r8, #0",
    "cmpne r7, #0",
    "qaddne r4, r4, r10",
    "add r8, r8, r11, lsl #2",
    "str r6, [r0, #0]",
    "str r8, [r0, #4]",
    "add r0, r0, #8",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    ".endr",
    "barfoo_wv_begin barfoo_wv_17_1",
    "ldr r5, [r0, #-8]",
    "ldr r6, [r0, #-16]",
    "2:",
    "rsb r9, r6, r5, lsl #1",
    "ldr r6, [r0, #0]",
    "smmulr r10, r9, r3",
    "eor r11, r6, r9",
    "eor r12, r2, r11, asr #31",
    "sub r12, r12, r11, asr #31",
    "cmp r6, #0",
    "cmpne r9, #0",
    "qaddne r3, r3, r12",
    "add r6, r6, r10, lsl #2",
    "rsb lr, r5, r6, lsl #1",
    "ldr r5, [r0, #8]",
    "str r6, [r0, #0]",
    "smmulr r7, lr, r3",
    "eor r8, r5, lr",
    "eor r11, r2, r8, asr #31",
    "sub r11, r11, r8, asr #31",
    "cmp r5, #0",
    "cmpne lr, #0",
    "qaddne r3, r3, r11",
    "add r5, r5, r7, lsl #2",
    "str r5, [r0, #8]",
    "add r0, r0, #16",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    "barfoo_wv_begin barfoo_wv_18_1",
    "ldr r5, [r0, #-8]",
    "ldr r6, [r0, #-16]",
    "2:",
    "add r9, r5, r5, lsl #1",
    "sub r9, r9, r6",
    "ldr r6, [r0, #0]",
    "asr r9, r9, #1",
    "bic r9, r9, #3",
    "eor r10, r6, r9",
    "smmulr r11, r9, r3",
    "eor r12, r2, r10, asr #31",
    "sub r12, r12, r10, asr #31",
    "cmp r6, #0",
    "cmpne r9, #0",
    "qaddne r3, r3, r12",
    "add r6, r6, r11, lsl #2",
    "add lr, r6, r6, lsl #1",
    "str r6, [r0, #0]",
    "sub lr, lr, r5",
    "ldr r5, [r0, #8]",
    "asr lr, lr, #1",
    "bic lr, lr, #3",
    "smmulr r7, lr, r3",
    "eor r8, r5, lr",
    "eor r10, r2, r8, asr #31",
    "sub r10, r10, r8, asr #31",
    "cmp r5, #0",
    "cmpne lr, #0",
    "qaddne r3, r3, r10",
    "add r5, r5, r7, lsl #2",
    "str r5, [r0, #8]",
    "add r0, r0, #16",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    ".irp term, 1, 2, 3, 4, 5, 6, 7, 8",
    "barfoo_wv_begin barfoo_wv_delay_\\term\\()_1",
    "2:",
    "ldr r5, [r0, #-8*\\term+0]",
    "ldr r6, [r0, #0]",
    "smmulr r7, r5, r3",
    "eor r8, r6, r5",
    "eor r9, r2, r8, asr #31",
    "sub r9, r9, r8, asr #31",
    "cmp r6, #0",
    "cmpne r5, #0",
    "qaddne r3, r3, r9",
    "add r6, r6, r7, lsl #2",
    "str r6, [r0, #0]",
    "add r0, r0, #8",
    "cmp r0, r1",
    "blo 2b",
    "barfoo_wv_end",
    ".endr",
    ".p2align 5",
    ".globl barfoo_wv_or",
    ".hidden barfoo_wv_or",
    ".type barfoo_wv_or, %function",
    "barfoo_wv_or:",
    "vdup.32 q15, r2",
    "vmov.i32 q8, #0",
    "vmov.i32 q9, #0",
    "vldr d0, [r0]",
    "vldr d1, [r0, #8]",
    "vldr d2, [r0, #16]",
    "vldr d3, [r0, #24]",
    "2:",
    // These are worked on while the next ones are loaded.
    "add r0, r0, #32",
    "subs r1, r1, #1",
    "beq 3f",
    "vadd.i32 q10, q0, q15",
    "vldr d0, [r0]",
    "vadd.i32 q11, q1, q15",
    "vldr d1, [r0, #8]",
    "vorr q8, q8, q10",
    "vldr d2, [r0, #16]",
    "vorr q9, q9, q11",
    "vldr d3, [r0, #24]",
    "b 2b",
    "3:",
    "vadd.i32 q10, q0, q15",
    "vadd.i32 q11, q1, q15",
    "vorr q8, q8, q10",
    "vorr q9, q9, q11",
    "vorr q8, q8, q9",
    "vorr d16, d16, d17",
    "vmov r0, r1, d16",
    "orr r0, r0, r1",
    "bx lr",
    ".size barfoo_wv_or, . - barfoo_wv_or",
    ".purgem barfoo_wv_begin",
    ".purgem barfoo_wv_end",
    ".popsection",
);
