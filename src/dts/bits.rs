// barfoo's own. Licensed as the other files here: see COPYING.DTS at the root of this repository.

//! Reads bits, most significant first, with Rice and Huffman codes, and checks the headers.

use super::codes::{self, Book};
use std::sync::LazyLock;

/// A bit reader over a slice. Past its end it gives zeros: ask `overran` afterwards.
#[derive(Clone)]
pub struct Bits<'a> {
    data: &'a [u8],
    at: usize,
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
        Bits { data, at }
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

    /// The next `n` bits, at most 32, as a number whose lowest bit is its sign: 0, -1, 1, -2, ...
    #[inline(always)]
    pub fn folded(&mut self, n: u32) -> i32 {
        unfold(self.get(n))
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
        self.at > self.data.len() * 8
    }

    /// The next Huffman code's value.
    #[inline(always)]
    pub fn code(&mut self, code: &Code) -> i32 {
        let window = (self.window() >> (64 - LONGEST)) as usize;
        let mut entry = code.0[window >> (LONGEST - ROOT)];
        if entry.bits > LONGEST as u16 {
            // The rest is in a table of its own.
            let more = entry.bits - LONGEST as u16;
            entry = code.0[entry.value as usize + (window >> (LONGEST - ROOT - more as u32) & ((1 << more) - 1))];
        }
        self.at += entry.bits as usize;
        entry.value as i32
    }

    /// Rice codes with `k` low bits (at most 32), folded, into `to`.
    pub fn rice(&mut self, k: u32, to: &mut [i32]) {
        for v in to {
            let mut window = self.window();
            let mut zeros = 0;
            // Bits past the 56th may be missing from the window.
            while window >> 8 == 0 {
                if self.overran() {
                    return;
                }
                zeros += 56;
                self.at += 56;
                window = self.window();
            }
            let more = window.leading_zeros();
            zeros += more;
            self.at += more as usize + 1;
            *v = unfold(zeros.checked_shl(k).unwrap_or(0) | self.get(k));
        }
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
