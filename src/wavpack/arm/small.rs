//! Undoing predictions in assembly, one predictor after the other, for the small cores that run instructions
//! in the order given, and those without `rdm`. The arithmetic is that of `predict`, which follows WavPack
//! 5.9.0 (see COPYING.WavPack).
//!
//! The sample goes into the multiplication as what the product is added to, shifted up by 10, with the
//! rounding: so one instruction weights, rounds and adds, and a shift gives the result, in 64 bits and so
//! without limits. The sign of the residual times the prediction, which can be 0, says which way the weight
//! moves.
use super::super::{predict::Pass, wave::reach};
use std::arch::naked_asm;

#[repr(C)]
struct State {
    delta: i32,
    weights: [i32; 2],
    /// How many bytes back a delay goes.
    back: u32,
}
type Run = unsafe extern "C" fn(*mut [i32; 2], *const [i32; 2], *mut State);

/// `Pass::process` when decoding, for `frames` of which the first is number 0.
pub(crate) fn undo(pass: &mut Pass, frames: &mut [[i32; 2]], n: usize) {
    /// After as many a predictor finds all that it looks back at in `frames`.
    const HEAD: usize = 8;
    if frames.len() < 2 * HEAD || !super::neon() {
        return pass.process::<false>(frames, n, 0);
    }
    pass.process::<false>(&mut frames[..HEAD], n, 0);
    let term = pass.term();
    let done = HEAD + (frames.len() - HEAD) / 2 * 2;
    let run: Run = match (term, n) {
        (17, 2) => twice_2,
        (18, 2) => thrice_2,
        (1, 2) => last_2,
        (-1, _) => right_2,
        (-2, _) => left_2,
        (-3, _) => crossed_2,
        (_, 2) => far_2,
        (17, _) => twice_1,
        (18, _) => thrice_1,
        (1, _) => last_1,
        _ => far_1,
    };
    let mut s = State { delta: pass.delta(), weights: pass.weights(), back: 8 * reach(term) as u32 };
    let base = frames.as_mut_ptr();
    // SAFETY: that many frames are there, an even number, and eight before them.
    unsafe { run(base.add(HEAD), base.add(done), &mut s) };
    for c in 0..n {
        pass.set_weight(c, s.weights[c]);
        for back in 1..=reach(term) {
            pass.set_sample(c, done, back, frames[done - back][c]);
        }
    }
    pass.process::<false>(&mut frames[done..], n, done);
}

/// A function that undoes a prediction, two frames at a time. x0 is the frame, x1 the end, w2 the delta, w3 and
/// w4 the weights, x5 the rounding, w6 and w7 the last samples, w8 and w9 those before them, x10 the frame that
/// a delay goes back to, w11 and w12 the weights' limits.
macro_rules! run {
    ($name:ident: $($line:literal)*) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name(from: *mut [i32; 2], to: *const [i32; 2], s: *mut State) {
            naked_asm!(
                "str x2, [sp, #-16]!",
                "ldp w3, w4, [x2, #4]",
                "ldr w10, [x2, #12]",
                "ldr w2, [x2]",
                "mov w5, #512",
                "ldp w6, w7, [x0, #-8]",
                "ldp w8, w9, [x0, #-16]",
                "sub x10, x0, x10",
                "mov w11, #1024",
                "mov w12, #-1024",
                ".p2align 5",
                "2:",
                $($line,)*
                "add x0, x0, #16",
                "cmp x0, x1",
                "b.lo 2b",
                "ldr x2, [sp], #16",
                "stp w3, w4, [x2, #4]",
                "ret",
            )
        }
    };
}

// The order of the instructions was found by a program, to leave the least time unused on a Cortex-A55, by
// the times they take there.
run! { twice_2:
    "ldr w13, [x0, #0]"
    "sub w14, w6, w8"
    "ldr w15, [x0, #8]"
    "add w14, w14, w6"
    "ldr w16, [x0, #4]"
    "sub w17, w7, w9"
    "smull x11, w13, w14"
    "add x12, x5, x13, lsl #10"
    "ldr w10, [x0, #12]"
    "add w17, w17, w7"
    "smaddl x12, w14, w3, x12"
    "add x13, x5, x16, lsl #10"
    "smull x14, w16, w17"
    "smaddl x13, w17, w4, x13"
    "cmp x11, #0"
    "cneg w16, w2, lt"
    "lsr x8, x12, #10"
    "sub w17, w8, w6"
    "csel w16, w16, wzr, ne"
    "cmp x14, #0"
    "lsr x9, x13, #10"
    "add x13, x5, x15, lsl #10"
    "add w17, w17, w8"
    "cneg w11, w2, lt"
    "sub w12, w9, w7"
    "smull x14, w15, w17"
    "add w12, w12, w9"
    "add x15, x5, x10, lsl #10"
    "add w3, w3, w16"
    "smull x16, w10, w12"
    "csel w11, w11, wzr, ne"
    "smaddl x13, w17, w3, x13"
    "cmp x14, #0"
    "add w4, w4, w11"
    "cneg w10, w2, lt"
    "smaddl x15, w12, w4, x15"
    "csel w10, w10, wzr, ne"
    "cmp x16, #0"
    "lsr x6, x13, #10"
    "cneg w17, w2, lt"
    "stp w8, w9, [x0, #0]"
    "lsr x7, x15, #10"
    "csel w17, w17, wzr, ne"
    "add w4, w4, w17"
    "add w3, w3, w10"
    "stp w6, w7, [x0, #8]"
}
run! { thrice_2:
    "add w13, w6, w6, lsl #1"
    "add w14, w7, w7, lsl #1"
    "ldr w15, [x0, #0]"
    "sub w13, w13, w8"
    "ldr w16, [x0, #4]"
    "sub w14, w14, w9"
    "asr w13, w13, #1"
    "asr w14, w14, #1"
    "ldr w17, [x0, #8]"
    "add x11, x5, x15, lsl #10"
    "smull x12, w15, w13"
    "smaddl x11, w13, w3, x11"
    "add x10, x5, x16, lsl #10"
    "smull x15, w16, w14"
    "ldr w13, [x0, #12]"
    "cmp x12, #0"
    "smaddl x10, w14, w4, x10"
    "lsr x8, x11, #10"
    "cneg w16, w2, lt"
    "csel w16, w16, wzr, ne"
    "add x12, x5, x17, lsl #10"
    "lsr x9, x10, #10"
    "add x14, x5, x13, lsl #10"
    "add w11, w8, w8, lsl #1"
    "sub w11, w11, w6"
    "cmp x15, #0"
    "cneg w15, w2, lt"
    "add w10, w9, w9, lsl #1"
    "add w3, w3, w16"
    "asr w11, w11, #1"
    "sub w10, w10, w7"
    "asr w10, w10, #1"
    "smull x16, w17, w11"
    "smaddl x12, w11, w3, x12"
    "csel w15, w15, wzr, ne"
    "smull x17, w13, w10"
    "cmp x16, #0"
    "cneg w11, w2, lt"
    "add w4, w4, w15"
    "smaddl x14, w10, w4, x14"
    "csel w11, w11, wzr, ne"
    "stp w8, w9, [x0, #0]"
    "cmp x17, #0"
    "lsr x6, x12, #10"
    "cneg w13, w2, lt"
    "lsr x7, x14, #10"
    "csel w13, w13, wzr, ne"
    "add w4, w4, w13"
    "add w3, w3, w11"
    "stp w6, w7, [x0, #8]"
}
run! { last_2:
    "ldr w13, [x0, #0]"
    "ldr w14, [x0, #4]"
    "add x11, x5, x13, lsl #10"
    "ldr w15, [x0, #12]"
    "smull x16, w13, w6"
    "ldr w17, [x0, #8]"
    "smull x12, w14, w7"
    "add x10, x5, x14, lsl #10"
    "smaddl x11, w6, w3, x11"
    "cmp x16, #0"
    "smaddl x10, w7, w4, x10"
    "cneg w8, w2, lt"
    "csel w8, w8, wzr, ne"
    "add x9, x5, x15, lsl #10"
    "cmp x12, #0"
    "add w3, w3, w8"
    "lsr x6, x11, #10"
    "cneg w16, w2, lt"
    "lsr x7, x10, #10"
    "add x13, x5, x17, lsl #10"
    "smull x14, w17, w6"
    "csel w16, w16, wzr, ne"
    "smaddl x13, w6, w3, x13"
    "add w4, w4, w16"
    "smull x12, w15, w7"
    "cmp x14, #0"
    "smaddl x9, w7, w4, x9"
    "cneg w8, w2, lt"
    "stp w6, w7, [x0, #0]"
    "csel w8, w8, wzr, ne"
    "cmp x12, #0"
    "cneg w11, w2, lt"
    "add w3, w3, w8"
    "lsr x7, x9, #10"
    "lsr x6, x13, #10"
    "csel w11, w11, wzr, ne"
    "add w4, w4, w11"
    "stp w6, w7, [x0, #8]"
}
run! { far_2:
    "ldr w14, [x10, #0]"
    "ldr w13, [x0, #0]"
    "ldr w15, [x0, #4]"
    "ldr w16, [x10, #4]"
    "smull x17, w13, w14"
    "add x12, x5, x13, lsl #10"
    "ldr w11, [x0, #8]"
    "ldr w8, [x10, #8]"
    "smull x9, w15, w16"
    "add x6, x5, x15, lsl #10"
    "cmp x17, #0"
    "smaddl x12, w14, w3, x12"
    "cneg w13, w2, lt"
    "smaddl x6, w16, w4, x6"
    "ldr w15, [x0, #12]"
    "csel w13, w13, wzr, ne"
    "cmp x9, #0"
    "cneg w17, w2, lt"
    "ldr w14, [x10, #12]"
    "add x9, x5, x11, lsl #10"
    "csel w17, w17, wzr, ne"
    "smull x16, w11, w8"
    "add w4, w4, w17"
    "add w3, w3, w13"
    "lsr x13, x12, #10"
    "smaddl x9, w8, w3, x9"
    "add x11, x5, x15, lsl #10"
    "smull x17, w15, w14"
    "cmp x16, #0"
    "cneg w8, w2, lt"
    "smaddl x11, w14, w4, x11"
    "lsr x12, x6, #10"
    "csel w8, w8, wzr, ne"
    "cmp x17, #0"
    "stp w13, w12, [x0, #0]"
    "cneg w6, w2, lt"
    "add w3, w3, w8"
    "lsr x16, x11, #10"
    "csel w6, w6, wzr, ne"
    "add w4, w4, w6"
    "lsr x15, x9, #10"
    "stp w15, w16, [x0, #8]"
    "add x10, x10, #16"
}
run! { right_2:
    "ldr w13, [x0, #0]"
    "ldr w14, [x0, #4]"
    "add x16, x5, x13, lsl #10"
    "smull x15, w13, w7"
    "smaddl x16, w7, w3, x16"
    "add x17, x5, x14, lsl #10"
    "cmp x15, #0"
    "cneg w10, w2, lt"
    "lsr x6, x16, #10"
    "csel w10, w10, wzr, ne"
    "add w3, w3, w10"
    "ldr w8, [x0, #8]"
    "cmp w3, #1024"
    "smull x9, w14, w6"
    "smaddl x17, w6, w4, x17"
    "csel w3, w3, w11, lt"
    "cmn w3, #1024"
    "csel w3, w3, w12, gt"
    "cmp x9, #0"
    "cneg w13, w2, lt"
    "lsr x7, x17, #10"
    "csel w13, w13, wzr, ne"
    "add x15, x5, x8, lsl #10"
    "add w4, w4, w13"
    "stp w6, w7, [x0, #0]"
    "cmp w4, #1024"
    "smull x16, w8, w7"
    "csel w4, w4, w11, lt"
    "ldr w10, [x0, #12]"
    "cmn w4, #1024"
    "smaddl x15, w7, w3, x15"
    "csel w4, w4, w12, gt"
    "cmp x16, #0"
    "cneg w14, w2, lt"
    "lsr x6, x15, #10"
    "csel w14, w14, wzr, ne"
    "add w3, w3, w14"
    "add x9, x5, x10, lsl #10"
    "cmp w3, #1024"
    "smull x17, w10, w6"
    "csel w3, w3, w11, lt"
    "smaddl x9, w6, w4, x9"
    "cmn w3, #1024"
    "csel w3, w3, w12, gt"
    "cmp x17, #0"
    "cneg w13, w2, lt"
    "lsr x7, x9, #10"
    "csel w13, w13, wzr, ne"
    "add w4, w4, w13"
    "stp w6, w7, [x0, #8]"
    "cmp w4, #1024"
    "csel w4, w4, w11, lt"
    "cmn w4, #1024"
    "csel w4, w4, w12, gt"
}
run! { left_2:
    "ldr w13, [x0, #4]"
    "ldr w14, [x0, #0]"
    "smull x15, w13, w6"
    "add x16, x5, x13, lsl #10"
    "add x17, x5, x14, lsl #10"
    "cmp x15, #0"
    "smaddl x16, w6, w4, x16"
    "cneg w10, w2, lt"
    "csel w10, w10, wzr, ne"
    "lsr x7, x16, #10"
    "add w4, w4, w10"
    "ldr w8, [x0, #12]"
    "cmp w4, #1024"
    "smull x9, w14, w7"
    "csel w4, w4, w11, lt"
    "smaddl x17, w7, w3, x17"
    "cmn w4, #1024"
    "csel w4, w4, w12, gt"
    "cmp x9, #0"
    "lsr x6, x17, #10"
    "cneg w13, w2, lt"
    "csel w13, w13, wzr, ne"
    "add x15, x5, x8, lsl #10"
    "add w3, w3, w13"
    "smull x16, w8, w6"
    "cmp w3, #1024"
    "stp w6, w7, [x0, #0]"
    "csel w3, w3, w11, lt"
    "smaddl x15, w6, w4, x15"
    "cmn w3, #1024"
    "ldr w10, [x0, #8]"
    "csel w3, w3, w12, gt"
    "cmp x16, #0"
    "lsr x7, x15, #10"
    "cneg w14, w2, lt"
    "csel w14, w14, wzr, ne"
    "add w4, w4, w14"
    "smull x9, w10, w7"
    "cmp w4, #1024"
    "add x17, x5, x10, lsl #10"
    "csel w4, w4, w11, lt"
    "smaddl x17, w7, w3, x17"
    "cmn w4, #1024"
    "csel w4, w4, w12, gt"
    "cmp x9, #0"
    "cneg w13, w2, lt"
    "lsr x6, x17, #10"
    "csel w13, w13, wzr, ne"
    "add w3, w3, w13"
    "stp w6, w7, [x0, #8]"
    "cmp w3, #1024"
    "csel w3, w3, w11, lt"
    "cmn w3, #1024"
    "csel w3, w3, w12, gt"
}
run! { crossed_2:
    "ldr w13, [x0, #0]"
    "ldr w14, [x0, #4]"
    "ldr w15, [x0, #8]"
    "smull x16, w13, w7"
    "add x17, x5, x13, lsl #10"
    "add x8, x5, x14, lsl #10"
    "smull x10, w14, w6"
    "smaddl x17, w7, w3, x17"
    "cmp x16, #0"
    "smaddl x8, w6, w4, x8"
    "cneg w9, w2, lt"
    "csel w9, w9, wzr, ne"
    "add w3, w3, w9"
    "lsr x7, x8, #10"
    "cmp w3, #1024"
    "csel w3, w3, w11, lt"
    "cmn w3, #1024"
    "csel w3, w3, w12, gt"
    "cmp x10, #0"
    "cneg w13, w2, lt"
    "smull x14, w15, w7"
    "csel w13, w13, wzr, ne"
    "lsr x16, x17, #10"
    "ldr w9, [x0, #12]"
    "add w4, w4, w13"
    "cmp w4, #1024"
    "add x8, x5, x15, lsl #10"
    "csel w4, w4, w11, lt"
    "mov w6, w16"
    "cmn w4, #1024"
    "smaddl x8, w7, w3, x8"
    "csel w4, w4, w12, gt"
    "cmp x14, #0"
    "cneg w10, w2, lt"
    "csel w10, w10, wzr, ne"
    "smull x17, w9, w6"
    "add w3, w3, w10"
    "add x13, x5, x9, lsl #10"
    "cmp w3, #1024"
    "smaddl x13, w6, w4, x13"
    "csel w3, w3, w11, lt"
    "lsr x15, x8, #10"
    "cmn w3, #1024"
    "csel w3, w3, w12, gt"
    "cmp x17, #0"
    "stp w6, w7, [x0, #0]"
    "cneg w16, w2, lt"
    "csel w16, w16, wzr, ne"
    "lsr x7, x13, #10"
    "mov w6, w15"
    "add w4, w4, w16"
    "stp w6, w7, [x0, #8]"
    "cmp w4, #1024"
    "csel w4, w4, w11, lt"
    "cmn w4, #1024"
    "csel w4, w4, w12, gt"
}
run! { twice_1:
    "ldr w13, [x0, #0]"
    "sub w14, w6, w8"
    "ldr w15, [x0, #8]"
    "add w14, w14, w6"
    "smull x16, w13, w14"
    "add x17, x5, x13, lsl #10"
    "add x11, x5, x15, lsl #10"
    "cmp x16, #0"
    "smaddl x17, w14, w3, x17"
    "cneg w12, w2, lt"
    "lsr x8, x17, #10"
    "csel w12, w12, wzr, ne"
    "sub w10, w8, w6"
    "add w3, w3, w12"
    "str w8, [x0, #0]"
    "add w10, w10, w8"
    "smull x7, w15, w10"
    "smaddl x11, w10, w3, x11"
    "cmp x7, #0"
    "cneg w13, w2, lt"
    "csel w13, w13, wzr, ne"
    "lsr x6, x11, #10"
    "add w3, w3, w13"
    "str w6, [x0, #8]"
}
run! { thrice_1:
    "ldr w13, [x0, #0]"
    "add w14, w6, w6, lsl #1"
    "ldr w15, [x0, #8]"
    "sub w14, w14, w8"
    "add x16, x5, x13, lsl #10"
    "asr w14, w14, #1"
    "smaddl x16, w14, w3, x16"
    "add x17, x5, x15, lsl #10"
    "smull x11, w13, w14"
    "lsr x8, x16, #10"
    "str w8, [x0, #0]"
    "add w12, w8, w8, lsl #1"
    "sub w12, w12, w6"
    "cmp x11, #0"
    "cneg w10, w2, lt"
    "asr w12, w12, #1"
    "csel w10, w10, wzr, ne"
    "add w3, w3, w10"
    "smull x7, w15, w12"
    "smaddl x17, w12, w3, x17"
    "cmp x7, #0"
    "lsr x6, x17, #10"
    "cneg w16, w2, lt"
    "csel w16, w16, wzr, ne"
    "str w6, [x0, #8]"
    "add w3, w3, w16"
}
run! { last_1:
    "ldr w13, [x0, #0]"
    "ldr w14, [x0, #8]"
    "add x16, x5, x13, lsl #10"
    "smull x15, w13, w6"
    "smaddl x16, w6, w3, x16"
    "cmp x15, #0"
    "add x17, x5, x14, lsl #10"
    "cneg w11, w2, lt"
    "lsr x6, x16, #10"
    "csel w11, w11, wzr, ne"
    "str w6, [x0, #0]"
    "add w3, w3, w11"
    "smull x12, w14, w6"
    "smaddl x17, w6, w3, x17"
    "cmp x12, #0"
    "cneg w10, w2, lt"
    "lsr x6, x17, #10"
    "csel w10, w10, wzr, ne"
    "add w3, w3, w10"
    "str w6, [x0, #8]"
}
run! { far_1:
    "ldr w13, [x10, #0]"
    "ldr w14, [x0, #0]"
    "ldr w15, [x10, #8]"
    "ldr w16, [x0, #8]"
    "smull x17, w14, w13"
    "add x11, x5, x14, lsl #10"
    "smull x12, w16, w15"
    "cmp x17, #0"
    "add x8, x5, x16, lsl #10"
    "cneg w9, w2, lt"
    "smaddl x11, w13, w3, x11"
    "csel w9, w9, wzr, ne"
    "cmp x12, #0"
    "add w3, w3, w9"
    "cneg w7, w2, lt"
    "smaddl x8, w15, w3, x8"
    "lsr x6, x11, #10"
    "csel w7, w7, wzr, ne"
    "str w6, [x0, #0]"
    "add w3, w3, w7"
    "lsr x14, x8, #10"
    "str w14, [x0, #8]"
    "add x10, x10, #16"
}
