//! What kind of ARM core a thread is on, and macros that lay out assembly for it.

/// Whether the thread is on one of the small cores that run instructions in the order given: some
/// arrangements that keep a larger core busy only hold those up. Threads move between cores, so
/// this is to be asked again now and then; the kernel answers, in about a microsecond.
pub(crate) fn in_order() -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        extern "C" {
            fn getauxval(kind: std::ffi::c_ulong) -> std::ffi::c_ulong;
        }
        const AT_HWCAP: std::ffi::c_ulong = 16;
        const HWCAP_CPUID: std::ffi::c_ulong = 1 << 11;
        // SAFETY: that flag says that the kernel answers for this register.
        let id = unsafe {
            if getauxval(AT_HWCAP) & HWCAP_CPUID == 0 {
                return false;
            }
            let id: u64;
            std::arch::asm!("mrs {}, midr_el1", out(reg) id, options(nomem, nostack, preserves_flags));
            id
        };
        match (id >> 24 & 0xff, id >> 4 & 0xfff) {
            // ARM's Cortex-A53, A35, A55, A510 and A520.
            (0x41, 0xd03 | 0xd04 | 0xd05 | 0xd46 | 0xd80) => true,
            // Qualcomm's names for the A53 and the A55.
            (0x51, 0x801 | 0x803 | 0x805) => true,
            _ => false,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    false
}

/// `in_order` for what is done very often: it is only asked now and then.
#[cfg(target_arch = "aarch64")]
#[inline]
pub(crate) fn in_order_lately() -> bool {
    use std::cell::Cell;
    thread_local! {
        /// How many times the answer still counts, and the answer.
        static LAST: Cell<(u32, bool)> = const { Cell::new((0, false)) };
    }
    LAST.with(|last| {
        let (left, small) = match last.get() {
            (0, _) => (256, in_order()),
            known => known,
        };
        last.set((left - 1, small));
        small
    })
}

/// The lines of a list of instructions.
macro_rules! straight {
    ([$($line:literal)*]) => { concat!($($line, "\n"),*) };
}
/// The lines of two lists by turns, and then what is left of the longer one.
macro_rules! woven {
    ([$a:literal $($more_a:literal)*] [$b:literal $($more_b:literal)*]) => {
        concat!($a, "\n", $b, "\n", woven!([$($more_a)*] [$($more_b)*]))
    };
    ([$($a:literal)*] []) => { straight!([$($a)*]) };
    ([] [$($b:literal)*]) => { straight!([$($b)*]) };
}
/// The same with two lines of the first list to one of the second, which must be the shorter by half.
macro_rules! woven_two {
    ([$a:literal $b:literal $($more:literal)*] [$c:literal $($more_c:literal)*]) => {
        concat!($a, "\n", $b, "\n", $c, "\n", woven_two!([$($more)*] [$($more_c)*]))
    };
    ([$($a:literal)*] []) => { straight!([$($a)*]) };
}
pub(crate) use {straight, woven, woven_two};
