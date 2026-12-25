// Part of barfoo's DTS decoder, under the GNU Lesser General Public License, version 2.1 or later:
// see COPYING.DTS at the root of this repository for the full text.

//! Assembly for x86-64 processors with BMI2, where the compiler needs more registers than there are.

use super::bits::{unfold, Two};
use std::arch::asm;

/// One code, into `$to`, still with the one that ends its zeros: rax has the bits to come, and ebp
/// counts them.
macro_rules! code {
    ($k:literal, $k1:literal, $rest:literal, $to:expr) => {
        concat!(
            "lzcnt rcx, rax\n",
            "shlx rax, rax, rcx\n",
            "add ebp, ecx\n",
            "shlx rcx, rcx, ", $k, "\n",
            "shrx rdx, rax, ", $rest, "\n",
            "shlx rax, rax, ", $k1, "\n",
            "add edx, ecx\n",
            "mov dword ptr [", $to, "], edx\n",
        )
    };
}

/// Load the bits at `$at`, and have ebp begin with `$least`.
macro_rules! load {
    ($at:literal, $least:literal) => {
        concat!(
            "mov rax, ", $at, "\n",
            "mov edx, ", $at, "d\n",
            "shr rax, 3\n",
            "and edx, 7\n",
            "movbe rax, qword ptr [rsi + rax]\n",
            "mov ebp, dword ptr [rsp + ", $least, "]\n",
            "shlx rax, rax, rdx\n",
        )
    };
}

macro_rules! two {
    ($name:ident: $size:literal, $($to:literal)*) => {
        #[target_feature(enable = "bmi1,bmi2,lzcnt,movbe")]
        unsafe fn $name(two: &mut Two) -> u32 {
            let stopped: u32;
            asm!(
                "push rbx",
                "push rbp",
                "push rdi",
                "push qword ptr [rdi + 40]",
                "push qword ptr [rdi + 48]",
                "push qword ptr [rdi + 72]",
                "mov rsi, qword ptr [rdi]",
                "mov r8, qword ptr [rdi + 8]",
                "mov r9, qword ptr [rdi + 16]",
                "mov r10, qword ptr [rdi + 24]",
                "mov r13, qword ptr [rdi + 32]",
                "lea r11, [r10 + 1]",
                "lea r14, [r13 + 1]",
                "mov r12d, 63",
                "mov r15d, 63",
                "sub r12, r10",
                "sub r15, r13",
                "mov rbx, qword ptr [rdi + 64]",
                "mov rdi, qword ptr [rdi + 56]",
                "sub rbx, rdi",
                ".p2align 5",
                "2:",
                load!("r8", "16"),
                $(code!("r10", "r11", "r12", concat!("rdi + ", $to)),)*
                // The first bit was up to seven behind the first of eight bytes.
                "cmp ebp, 57",
                "ja 3f",
                "add r8, rbp",
                load!("r9", "8"),
                $(code!("r13", "r14", "r15", concat!("rdi + rbx + ", $to)),)*
                "cmp ebp, 57",
                "ja 4f",
                "add r9, rbp",
                concat!("add rdi, ", $size),
                "dec qword ptr [rsp]",
                "jnz 2b",
                "xor eax, eax",
                "jmp 5f",
                "3:",
                "mov eax, 1",
                "jmp 5f",
                "4:",
                "mov eax, 2",
                "5:",
                "pop rcx",
                "pop rdx",
                "pop rdx",
                "pop rdx",
                "add rbx, rdi",
                "mov qword ptr [rdx + 8], r8",
                "mov qword ptr [rdx + 16], r9",
                "mov qword ptr [rdx + 56], rdi",
                "mov qword ptr [rdx + 64], rbx",
                "mov qword ptr [rdx + 72], rcx",
                "pop rbp",
                "pop rbx",
                inout("rdi") two as *mut Two => _,
                out("eax") stopped, out("rcx") _, out("rdx") _, out("rsi") _, out("r8") _, out("r9") _,
                out("r10") _, out("r11") _, out("r12") _, out("r13") _, out("r14") _, out("r15") _,
            );
            stopped
        }
    };
}

two!(groups_2: 8, 0 4);
two!(groups_3: 12, 0 4 8);
two!(groups_4: 16, 0 4 8 12);
two!(groups_5: 20, 0 4 8 12 16);
two!(groups_6: 24, 0 4 8 12 16 20);
two!(groups_7: 28, 0 4 8 12 16 20 24);
two!(groups_8: 32, 0 4 8 12 16 20 24 28);

/// Read `two.groups` groups of `N` codes, 2 to 8, of both rows by turns, and unfold them. When a code
/// is too long it stops before the group that it is in. That is the first row's, 1, or the second
/// one's, 2: then the first one's has been read.
///
/// # Safety
/// BMI2 and MOVBE must be there, and there must be room for `N` times `groups` codes each. Of the
/// data there must be 8 bytes a group from where each is at, and 8 more.
#[inline(always)]
pub unsafe fn groups<const N: usize>(two: &mut Two) -> u32 {
    let (to, all) = (two.to, two.groups);
    let stopped = match N {
        2 => groups_2(two),
        3 => groups_3(two),
        4 => groups_4(two),
        5 => groups_5(two),
        6 => groups_6(two),
        7 => groups_7(two),
        8 => groups_8(two),
        _ => unreachable!(),
    };
    let done = N * (all - two.groups) as usize;
    for (i, k) in two.k.into_iter().enumerate() {
        let codes = if stopped == 2 && i == 0 { done + N } else { done };
        for v in std::slice::from_raw_parts_mut(to[i], codes) {
            *v = unfold((*v as u32).wrapping_sub(1 << k));
        }
        two.to[i] = to[i].add(codes);
    }
    stopped
}
