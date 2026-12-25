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

    /// Numbers of `n` bits each, at most 32, as `folded` has them.
    #[inline(always)]
    pub fn all_folded(&mut self, n: u32, to: &mut [i32]) {
        if n == 0 {
            return to.fill(0);
        }
        self.all_signed(n, to);
        // Without the copies of the sign.
        let mask = u32::MAX >> (32 - n);
        for v in to {
            *v = unfold(*v as u32 & mask);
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
        let done = match k {
            // The more there are to a refill, the shorter they must be.
            0..=4 => self.rice_together::<4>(k, to),
            5..=8 => self.rice_together::<3>(k, to),
            9..=20 => self.rice_together::<2>(k, to),
            _ => 0,
        };
        for v in &mut to[done..] {
            if !self.rice_one(k, v) {
                return;
            }
        }
        // By themselves, as vectors can do it.
        for v in to {
            *v = unfold(*v as u32);
        }
    }

    /// Read `N` codes at a time, not unfolded yet, and return how many were read: all but the last few, or up to the
    /// end of the data. What a group is read from was loaded from where the group before began, so
    /// that nothing has to wait for memory.
    #[inline(always)]
    fn rice_together<const N: usize>(&mut self, k: u32, to: &mut [i32]) -> usize {
        // A group's bits, and up to seven before it, must be within eight bytes.
        let (longest, one) = (56 / N as u32, 1u32 << k);
        let load = |from: usize| self.data.get(from..).and_then(|d| d.first_chunk::<16>()).map(|b| u128::from_be_bytes(*b));
        let mut at = self.at;
        let mut from = at / 8;
        let Some(mut bytes) = load(from) else { return 0 };
        let mut done = 0;
        let (groups, _) = to.as_chunks_mut::<N>();
        'groups: for group in groups {
            let skip = (at - 8 * from) as u32;
            let mut window = ((bytes >> 64) as u64) << skip | bytes as u64 >> 1 >> (63 - skip);
            from = at / 8;
            bytes = match load(from) {
                Some(b) => b,
                None => break,
            };
            let mut bits = 0;
            for v in &mut *group {
                let zeros = (window | 1).leading_zeros();
                if zeros + k >= longest {
                    // A long one, alone. The others are read again.
                    let mut b = Bits { data: self.data, at, end: self.end };
                    for v in &mut *group {
                        if !b.rice_one(k, v) {
                            at = b.at;
                            break 'groups;
                        }
                    }
                    at = b.at;
                    from = at / 8;
                    bytes = load(from).unwrap_or(0);
                    done += N;
                    if from + 16 > self.data.len() {
                        break 'groups;
                    }
                    continue 'groups;
                }
                let rest = window << zeros;
                // The one that ends the zeros is on top of the low bits.
                *v = (zeros << k).wrapping_add((rest >> (63 - k)) as u32).wrapping_sub(one) as i32;
                window = rest << (k + 1);
                bits += zeros + k + 1;
            }
            at += bits as usize;
            done += N;
        }
        self.at = at;
        done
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

#[inline(always)]
fn unfold(v: u32) -> i32 {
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
