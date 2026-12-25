// barfoo's own. Licensed as the other files here: see COPYING.DTS at the root of this repository.

//! Reads bits, most significant first, with Rice and Huffman codes, and checks the headers.

use super::codes::{self, Book};
use std::sync::LazyLock;

/// A bit reader over a slice. Past its end it gives zeros: ask `overran` afterwards.
#[derive(Clone)]
pub struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    /// The bit where what is to be read ends. `data` may go on.
    end: usize,
}

/// Eight bytes from `from` on as a number, with zeros past the end.
#[inline(always)]
fn load(data: &[u8], from: usize) -> u64 {
    match data.get(from..).and_then(|d| d.first_chunk()) {
        Some(b) => u64::from_be_bytes(*b),
        None => load_last(data, from),
    }
}

#[inline(never)]
fn load_last(data: &[u8], from: usize) -> u64 {
    let mut last = [0; 8];
    if let Some(d) = data.get(from..) {
        last[..d.len()].copy_from_slice(d);
    }
    u64::from_be_bytes(last)
}

/// Two rows of Rice codes, for the assembly.
#[cfg(target_arch = "x86_64")]
#[repr(C)]
pub struct Two {
    /// What both are read from.
    pub data: *const u8,
    /// Which bit each is at.
    pub at: [u64; 2],
    /// How many low bits their codes have.
    pub k: [u64; 2],
    /// The bits of a group whose codes have no zeros in front.
    pub least: [u64; 2],
    pub to: [*mut i32; 2],
    /// How many groups are left.
    pub groups: u64,
}

/// Calls a function for groups of as many codes with `k` low bits as are likely to fit in 56 bits.
/// Not by a closure, which would not be compiled for the same processor.
macro_rules! groups {
    ($k:expr, $on:ident.$do:ident $with:tt) => { groups!(@ $k, [$on.$do] $with) };
    ($k:expr, Self::$do:ident $with:tt) => { groups!(@ $k, [Self::$do] $with) };
    (@ $k:expr, [$($do:tt)*] $with:tt) => {
        match $k {
            0..=3 => $($do)*::<8>$with,
            4 => $($do)*::<7>$with,
            5 => $($do)*::<6>$with,
            6..=7 => $($do)*::<5>$with,
            8..=9 => $($do)*::<4>$with,
            10..=14 => $($do)*::<3>$with,
            15..=22 => $($do)*::<2>$with,
            _ => 0,
        }
    };
}

impl<'a> Bits<'a> {
    /// From the bit `at` of `data` on; `at` always counts from the beginning of `data`.
    pub fn new(data: &'a [u8], at: usize) -> Self {
        Bits { data, at, end: 8 * data.len() }
    }

    /// The same, but there is nothing to read from the byte `end` on, though `data` goes on. Reading
    /// is faster that way than from a slice that ends there.
    pub fn until(data: &'a [u8], at: usize, end: usize) -> Self {
        Bits { data, at, end: 8 * end.min(data.len()) }
    }

    /// The next 57 bits or more, left-aligned.
    #[inline(always)]
    fn window(&self) -> u64 {
        load(self.data, self.at / 8) << (self.at % 8)
    }

    /// The next `n` bits, at most 32.
    #[inline(always)]
    pub fn get(&mut self, n: u32) -> u32 {
        // In two shifts, as `n` may be 0.
        let v = (self.window() >> 1 >> (63 - n)) as u32;
        self.at += n as usize;
        v
    }

    /// The next `n` bits, 1 to 32, as a two's complement number.
    #[inline(always)]
    pub fn signed(&mut self, n: u32) -> i32 {
        let v = (self.window() as i64 >> (64 - n)) as i32;
        self.at += n as usize;
        v
    }

    /// Numbers of `n` bits each, 1 to 32, as `signed` has them.
    #[inline(always)]
    pub fn all_signed(&mut self, n: u32, to: &mut [i32]) {
        match n {
            ..=7 => self.signed_together::<8>(n, to),
            ..=14 => self.signed_together::<4>(n, to),
            ..=28 => self.signed_together::<2>(n, to),
            _ => to.iter_mut().for_each(|v| *v = self.signed(n)),
        }
    }

    /// `N` at a time, which must fit in 57 bits.
    #[inline(always)]
    fn signed_together<const N: usize>(&mut self, n: u32, to: &mut [i32]) {
        let (groups, rest) = to.as_chunks_mut::<N>();
        for group in groups {
            let mut window = self.window();
            for v in group {
                *v = (window as i64 >> (64 - n)) as i32;
                window <<= n;
            }
            self.at += N * n as usize;
        }
        rest.iter_mut().for_each(|v| *v = self.signed(n));
    }

    /// The next `n` bits, at most 32, as a number whose lowest bit is its sign: 0, -1, 1, -2, ...
    #[inline(always)]
    pub fn folded(&mut self, n: u32) -> i32 {
        unfold(self.get(n))
    }

    /// Numbers of `n` bits each, at most 32.
    #[inline(always)]
    pub fn all(&mut self, n: u32, to: &mut [i32]) {
        if n == 0 {
            return to.fill(0);
        }
        self.all_signed(n, to);
        // Without the copies of the sign.
        let mask = (u32::MAX >> (32 - n)) as i32;
        for v in to {
            *v &= mask;
        }
    }

    /// The same as `folded` has them.
    #[inline(always)]
    pub fn all_folded(&mut self, n: u32, to: &mut [i32]) {
        self.all(n, to);
        for v in to {
            *v = unfold(*v as u32);
        }
    }

    #[inline(always)]
    pub fn flag(&mut self) -> bool {
        self.get(1) != 0
    }

    pub fn skip(&mut self, n: usize) {
        self.at += n;
    }

    /// How many bits lie before the next one.
    pub fn at(&self) -> usize {
        self.at
    }

    pub fn overran(&self) -> bool {
        self.at > self.end
    }

    /// The next Huffman code's value.
    #[inline(always)]
    pub fn code(&mut self, code: &Code) -> i32 {
        let entry = code.at(self.window());
        self.at += entry.bits as usize;
        entry.value as i32
    }

    /// As many as there is room for.
    #[inline(always)]
    pub fn codes(&mut self, code: &Code, to: &mut [i32]) {
        // As many as are surely in what is read at once.
        for to in to.chunks_mut(3) {
            let mut window = self.window();
            for v in to {
                let entry = code.at(window);
                *v = entry.value as i32;
                window <<= entry.bits;
                self.at += entry.bits as usize;
            }
        }
    }

    /// Rice codes with `k` low bits (at most 32), folded, into `to`.
    #[inline(always)]
    pub fn rice(&mut self, k: u32, to: &mut [i32]) {
        // FLAC's codes are the same.
        #[cfg(target_arch = "arm")]
        if k <= crate::flac::rice32::MOST_K && super::fast::neon() {
            let mut to = to;
            while !to.is_empty() {
                let (done, at) = crate::flac::rice32::read(self.data, self.at, to, k);
                self.at = at;
                // What stopped it: a long code, or the end.
                let few = (to.len() - done).min(4);
                for v in &mut to[done..done + few] {
                    if !self.rice_one(k, v) {
                        *v = 0;
                    }
                    *v = unfold(*v as u32);
                }
                to = &mut to[done + few..];
            }
            return;
        }
        self.rice_folded(k, to);
        // By themselves, as vectors can do it.
        for v in to {
            *v = unfold(*v as u32);
        }
    }

    #[inline(always)]
    fn rice_folded(&mut self, k: u32, to: &mut [i32]) {
        let done = match Groups::begin(self, k) {
            Some(mut a) => {
                let done = groups!(k, a.all(to));
                a.end(self);
                done
            }
            None => 0,
        };
        for v in &mut to[done..] {
            if !self.rice_one(k, v) {
                return;
            }
        }
    }

    /// Rice codes of two rows, which are in the same data, by turns, so that one's can be worked on
    /// while the other's wait. As many of both as go well together: how many is returned.
    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    pub fn rice_two(a: (&mut Self, u32, &mut [i32]), b: (&mut Self, u32, &mut [i32])) -> usize {
        groups!(a.1.max(b.1), Self::rice_groups_of_two(a, b))
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn rice_groups_of_two<const N: usize>(a: (&mut Self, u32, &mut [i32]), b: (&mut Self, u32, &mut [i32])) -> usize {
        let both = [a, b];
        let data = both[0].0.data;
        debug_assert!(std::ptr::eq(data, both[1].0.data));
        let groups = both[0].2.len().min(both[1].2.len()) / N;
        let mut two = Two {
            data: data.as_ptr(),
            at: [both[0].0.at as u64, both[1].0.at as u64],
            k: [both[0].1 as u64, both[1].1 as u64],
            least: [0, 1].map(|i| N as u64 * (both[i].1 as u64 + 1)),
            to: [both[0].2.as_mut_ptr(), both[1].2.as_mut_ptr()],
            groups: 0,
        };
        let mut done = 0;
        while done < groups {
            let far = (two.at[0].max(two.at[1]) / 8) as usize;
            let n = (groups - done).min(data.len().saturating_sub(far + 8) / 8);
            if n == 0 {
                break;
            }
            two.groups = n as u64;
            // SAFETY: BMI2 is there, where this is called. A group has at most 57 bits, so
            // all bytes are there, as is room for `groups` groups.
            let stopped = unsafe { super::x86::groups::<N>(&mut two) };
            done += n - two.groups as usize;
            if stopped == 0 {
                continue;
            }
            // The group with a long code, and for the first one the other's too.
            for i in stopped as usize - 1..2 {
                let mut b = Bits { data, at: two.at[i] as usize, end: both[i].0.end };
                for v in &mut both[i].2[N * done..N * (done + 1)] {
                    *v = b.rice_code(both[i].1);
                }
                two.at[i] = b.at as u64;
                two.to[i] = two.to[i].wrapping_add(N);
            }
            done += 1;
        }
        for (b, at) in both.into_iter().zip(two.at) {
            b.0.at = at as usize;
        }
        N * done
    }

    /// A single Rice code. Past the end of the data it is anything.
    #[inline(always)]
    pub fn rice_code(&mut self, k: u32) -> i32 {
        let mut v = 0;
        self.rice_one(k, &mut v);
        unfold(v as u32)
    }

    /// One code, not unfolded yet. False when the data ends before it does.
    #[inline(always)]
    fn rice_one(&mut self, k: u32, v: &mut i32) -> bool {
        let mut window = self.window();
        let mut zeros = 0;
        // Bits past the 56th may be missing from the window.
        while window >> 8 == 0 {
            if self.overran() {
                return false;
            }
            zeros += 56;
            self.at += 56;
            window = self.window();
        }
        let more = window.leading_zeros();
        zeros += more;
        self.at += more as usize + 1;
        *v = (zeros.checked_shl(k).unwrap_or(0) | self.get(k)) as i32;
        true
    }
}

/// Reads Rice codes with `k` low bits, a group at a time. What a group is read from was loaded from
/// where the one before began, so that nothing has to wait for memory.
struct Groups<'a> {
    data: &'a [u8],
    end: usize,
    k: u32,
    at: usize,
    /// The byte that `bytes` begin at.
    from: usize,
    bytes: u128,
}

impl<'a> Groups<'a> {
    #[inline(always)]
    fn load(data: &[u8], from: usize) -> Option<u128> {
        data.get(from..)?.first_chunk::<16>().map(|b| u128::from_be_bytes(*b))
    }

    #[inline(always)]
    fn begin(b: &Bits<'a>, k: u32) -> Option<Self> {
        let from = b.at / 8;
        Some(Groups { data: b.data, end: b.end, k, at: b.at, from, bytes: Self::load(b.data, from)? })
    }

    #[inline(always)]
    fn end(self, b: &mut Bits) {
        b.at = self.at;
    }

    /// Read groups until one can't be. How many codes they had is returned.
    #[inline(always)]
    fn all<const N: usize>(&mut self, to: &mut [i32]) -> usize {
        let mut done = 0;
        for group in to.as_chunks_mut::<N>().0 {
            if !self.next(group) {
                break;
            }
            done += N;
        }
        done
    }

    /// Read a group, not unfolded yet. False, and nothing is read, near the end of the data.
    #[inline(always)]
    fn next<const N: usize>(&mut self, group: &mut [i32; N]) -> bool {
        let k = self.k;
        let one = 1u32 << (k & 31);
        let skip = (self.at - 8 * self.from) as u32;
        let mut window = ((self.bytes >> 64) as u64) << (skip & 63) | self.bytes as u64 >> 1 >> (63 - (skip & 63));
        let from = self.at / 8;
        let Some(bytes) = Self::load(self.data, from) else { return false };
        let mut bits = N as u32 * (k + 1);
        for v in &mut *group {
            // Nothing is left when a code was too long, which shows in the end.
            let zeros = window.leading_zeros();
            let rest = window.wrapping_shl(zeros);
            // The one that ends the zeros is on top of the low bits.
            *v = (zeros << (k & 31)).wrapping_add((rest >> (63 - (k & 31))) as u32).wrapping_sub(one) as i32;
            window = rest << ((k + 1) & 63);
            bits += zeros;
        }
        // This, and up to seven bits before it, must have been within eight bytes.
        if bits > 56 {
            return self.one_by_one(group);
        }
        (self.from, self.bytes) = (from, bytes);
        self.at += bits as usize;
        true
    }

    #[inline(always)]
    fn one_by_one<const N: usize>(&mut self, group: &mut [i32; N]) -> bool {
        let mut b = Bits { data: self.data, at: self.at, end: self.end };
        let whole = group.iter_mut().all(|v| b.rice_one(self.k, v));
        match Self::load(self.data, b.at / 8) {
            Some(bytes) if whole => {
                (self.at, self.from, self.bytes) = (b.at, b.at / 8, bytes);
                true
            }
            _ => false,
        }
    }
}

#[inline(always)]
pub fn unfold(v: u32) -> i32 {
    (v >> 1) as i32 ^ -((v & 1) as i32)
}

/// The longest code, and how much of one the first table takes.
const LONGEST: u32 = 16;
const ROOT: u32 = 9;

/// `bits`: a whole code's length, or `LONGEST` and the size of the second table that has the rest
/// of the longer codes, which `value` says the place of.
#[derive(Clone, Copy, Default)]
struct Entry {
    value: i16,
    bits: u16,
}

/// A Huffman code's tables.
pub struct Code(Vec<Entry>);

impl Code {
    /// What `window` begins with.
    #[inline(always)]
    fn at(&self, window: u64) -> Entry {
        let entry = self.0[(window >> (64 - ROOT)) as usize];
        if entry.bits <= LONGEST as u16 {
            return entry;
        }
        // The rest is in a table of its own.
        let more = entry.bits as u32 - LONGEST;
        self.0[entry.value as usize + (window << ROOT >> (64 - more)) as usize]
    }

    fn new(book: Book) -> Self {
        let mut table = vec![Entry::default(); 1 << ROOT];
        // The codes fill the row of numbers of 16 bits from 0 on, without a gap.
        let mut from = 0usize;
        let mut rest = book;
        while let Some(&(value, bits)) = rest.first() {
            let size = |bits: u8| 1usize << (LONGEST - bits as u32);
            let root = from >> (LONGEST - ROOT);
            if bits as u32 <= ROOT {
                let n = size(bits) >> (LONGEST - ROOT);
                table[root..root + n].fill(Entry { value: value as i16, bits: bits as u16 });
                from += size(bits);
                rest = &rest[1..];
                continue;
            }
            // All codes with the same beginning.
            let end = (root + 1) << (LONGEST - ROOT);
            let mut till = from;
            let n = rest.iter().take_while(|c| { let more = till < end; till += size(c.1); more }).count();
            let most = rest[..n].iter().map(|c| c.1).max().unwrap_or(bits) as u32;
            table[root] = Entry { value: table.len() as i16, bits: (LONGEST + most - ROOT) as u16 };
            for &(value, bits) in &rest[..n] {
                let entry = Entry { value: value as i16, bits: bits as u16 };
                table.extend(std::iter::repeat_n(entry, 1 << (most - bits as u32)));
                from += size(bits);
            }
            rest = &rest[n..];
        }
        Code(table)
    }
}

/// All of the core's codes.
pub struct Codes {
    pub transition: [Code; 4],
    pub allocation: [Code; 5],
    pub scale: [Code; 5],
    pub samples: [Vec<Code>; 10],
}

pub static CODES: LazyLock<Codes> = LazyLock::new(|| Codes {
    transition: codes::TRANSITION.map(Code::new),
    allocation: codes::ALLOCATION.map(Code::new),
    scale: codes::SCALE.map(Code::new),
    samples: codes::SAMPLES.map(|books| books.iter().map(|b| Code::new(b)).collect()),
});

/// Are the bytes from the bit `from` to the bit `to`, whose last two are a CRC-16, as they were
/// written?
pub fn sound(data: &[u8], from: usize, to: usize) -> bool {
    #[cfg(test)]
    if super::tests::CARELESS.get() {
        return to <= 8 * data.len();
    }
    from % 8 == 0 && to % 8 == 0 && from + 16 <= to && data.get(from / 8..to / 8).is_some_and(|d| crc16(d) == 0)
}

const CRC: [u16; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = crc << 1 ^ if crc & 0x8000 != 0 { 0x1021 } else { 0 };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub fn crc16(data: &[u8]) -> u16 {
    data.iter().fold(0xffff, |crc, b| crc << 8 ^ CRC[(crc >> 8) as usize ^ *b as usize])
}

/// Four bytes from `at` on, or 0 where there aren't as many.
pub fn word(data: &[u8], at: usize) -> u32 {
    data.get(at..).and_then(|d| d.first_chunk()).map_or(0, |b| u32::from_be_bytes(*b))
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// Two rows by turns are what they are one by one, also with codes that are too long for a
    /// group and where the data ends.
    #[test]
    fn two_rows_as_one_by_one() {
        if super::super::fast::level() == 0 {
            return;
        }
        let mut seed = 1u64;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as u32) % below
        };
        let mut together = 0;
        for round in 0..20_000 {
            // More or fewer zeros, and so longer or shorter codes.
            let fewer = next(4);
            let data: Vec<u8> = (0..next(1500)).map(|_| if next(8) < fewer { 0 } else { next(256) as u8 }).collect();
            let rows: [_; 2] = std::array::from_fn(|_| (next(8 * data.len() as u32 + 1) as usize, next(24), next(400) as usize));
            let mut b = rows.map(|(at, ..)| Bits::new(&data, at));
            let mut got = rows.map(|(_, _, n)| vec![0; n]);
            let [b0, b1] = &mut b;
            let [got0, got1] = &mut got;
            let n = Bits::rice_two((b0, rows[0].1, got0), (b1, rows[1].1, got1));
            together += n;
            for ((at, k, _), (b, got)) in rows.into_iter().zip(b.iter().zip(&got)) {
                let mut one = Bits::new(&data, at);
                let want: Vec<i32> = (0..n).map(|_| one.rice_code(k)).collect();
                // Once the data has ended only that matters.
                assert_eq!(one.overran(), b.overran(), "round {round}");
                if !one.overran() {
                    assert!(got[..n] == want && one.at() == b.at(), "round {round}, {k} low bits");
                }
            }
        }
        assert!(together > 100_000);
    }
}
