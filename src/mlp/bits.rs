// Ported from the Rust crate truehd 0.9.0 (https://github.com/truehdd/truehdd): its Huffman
// and noise tables and checksums. The bit reader is barfoo's own.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! Reads a substream's bits, most significant first, with MLP's Huffman codes and checksums.

/// A bit reader over a slice. Past its end it gives zeros: ask `overran` afterwards.
pub struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Bits { data, at: 0 }
    }

    /// The next 57 bits or more, left-aligned.
    #[inline(always)]
    fn window(&self) -> u64 {
        load(self.data, self.at / 8) << (self.at % 8)
    }

    /// The next `n` bits, at most 32, without passing them.
    #[inline(always)]
    pub fn peek(&self, n: u32) -> u32 {
        // In two shifts, as `n` may be 0.
        (self.window() >> 1 >> (63 - n)) as u32
    }

    #[inline(always)]
    pub fn get(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.at += n as usize;
        v
    }

    /// The next `n` bits, at most 32, as a two's complement number.
    #[inline(always)]
    pub fn signed(&mut self, n: u32) -> i32 {
        let v = (self.window() as i64 >> 1 >> (63 - n)) as i32;
        self.at += n as usize;
        if n == 0 { 0 } else { v }
    }

    #[inline(always)]
    pub fn flag(&mut self) -> bool {
        self.get(1) != 0
    }

    pub fn skip(&mut self, n: usize) {
        self.at += n;
    }

    /// Go on from the bit `at`, as counted by `at()`.
    pub fn go_to(&mut self, at: usize) {
        self.at = at;
    }

    /// Go on to the next whole 16-bit word.
    pub fn align16(&mut self) {
        self.at = self.at.next_multiple_of(16);
    }

    /// How many bits were passed.
    pub fn at(&self) -> usize {
        self.at
    }

    pub fn left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.at)
    }

    pub fn overran(&self) -> bool {
        self.at > self.data.len() * 8
    }

    /// The bits from here on, for a run of residuals. `go_on_from` takes the place back.
    #[inline(always)]
    pub fn run(&self) -> Run<'a> {
        let mut run = Run { data: self.data, next: self.at / 8, window: 0, have: 0 };
        run.refill();
        run.take((self.at % 8) as u32);
        run
    }

    #[inline(always)]
    pub fn go_on_from(&mut self, run: &Run) {
        self.at = 8 * run.next - (run.have & 63) as usize;
    }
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
    let missing = (from + 8).saturating_sub(data.len());
    if missing >= 8 {
        return 0;
    }
    match data.last_chunk() {
        Some(b) => u64::from_be_bytes(*b) << (8 * missing),
        None => data[from..].iter().fold(0, |v, b| v << 8 | *b as u64) << (8 * missing),
    }
}

/// Bits held in a register while residuals are read. How far to read next depends on what was
/// read last, so that chain is kept short: a table's look-up and one shift for each residual, and
/// two operations for a refill, whose bytes are loaded beforehand.
pub struct Run<'a> {
    data: &'a [u8],
    /// The next byte to load.
    next: usize,
    /// Bits to come, left-aligned. Those after the first `have` are right too, or zero.
    window: u64,
    /// Only the lowest six bits count: a residual takes off its table entry as it is.
    have: u32,
}

impl Run<'_> {
    /// Have 56 bits or more.
    #[inline(always)]
    pub fn refill(&mut self) {
        let have = self.have & 63;
        self.window |= load(self.data, self.next) >> have;
        self.next += (63 - have as usize) >> 3;
        self.have = have | 56;
    }

    /// The next `n` bits of those there are.
    #[inline(always)]
    pub fn take(&mut self, n: u32) -> u32 {
        let v = (self.window >> 1 >> (63 - n)) as u32;
        self.window <<= n;
        self.have = self.have.wrapping_sub(n);
        v
    }

    /// `take` for up to 56 bits.
    #[inline(always)]
    pub fn take_many(&mut self, n: u32) -> u64 {
        let v = self.window >> 1 >> (63 - n);
        self.window <<= n;
        self.have = self.have.wrapping_sub(n);
        v
    }

    /// A residual: its Huffman code's number, with the `low` bits after it added below.
    #[inline(always)]
    pub fn residual(&mut self, table: &Table, low: u32) -> i32 {
        let entry = table[(self.window >> 55) as usize];
        let len = entry as u32 & 63;
        let bits = (self.window << len >> 1 >> (63 - low)) as i32;
        self.window = self.window << low << len;
        self.have = self.have.wrapping_sub(low).wrapping_sub(entry as u32);
        // Atmos's substream has up to 31 low bits.
        ((entry as i32 >> 8) << low).wrapping_add(bits)
    }
}

/// A Huffman table by the next nine bits: the number they begin with in the upper byte, and its
/// code's length in the lower one.
pub type Table = [i16; 512];

/// The tables have one shape. A `1` starts the codes of the smallest numbers, followed by `small`
/// bits that are the number. A `0` starts the others: a sign bit, then up to five zeros closed by
/// a `1`, the number of zeros giving the size. Six zeros make the longest code, nine bits, whose
/// last one is always 1 and isn't looked at.
const fn huffman(positive: i8, small: u32) -> Table {
    let mut table = [0; 512];
    let mut code = 0;
    while code < 512 {
        let bits = code as u32;
        table[code] = if bits & 0x100 != 0 {
            entry((bits >> (8 - small) & ((1 << small) - 1)) as i8, 1 + small as i16)
        } else {
            let rest = bits & 0x7f;
            let zeros = if rest < 2 { 6 } else { rest.leading_zeros() as i8 - 25 };
            let number = if bits & 0x80 != 0 { positive + zeros } else { -1 - zeros };
            entry(number, if zeros == 6 { 9 } else { 3 + zeros as i16 })
        };
        code += 1;
    }
    table
}

const fn entry(number: i8, len: i16) -> i16 {
    (number as i16) << 8 | len
}

/// Kind 0 has no code: its entries take no bits.
pub static TABLES: [Table; 4] = [[0; 512], huffman(4, 2), huffman(2, 1), huffman(1, 0)];

/// The table of a kind of residual, 0 to 3.
#[inline(always)]
pub fn table(kind: usize) -> &'static Table {
    &TABLES[kind & 3]
}

/// The numbers TrueHD's second kind of noise is made of.
#[rustfmt::skip]
pub static DITHER: [i8; 256] = [
    30,  51,  22,  54,   3,   7,  -4,  38,  14,  55,  46,  81,  22,  58,  -3,   2,
    52,  31,  -7,  51,  15,  44,  74,  30,  85, -17,  10,  33,  18,  80,  28,  62,
    10,  32,  23,  69,  72,  26,  35,  17,  73,  60,   8,  56,   2,   6,  -2,  -5,
    51,   4,  11,  50,  66,  76,  21,  44,  33,  47,   1,  26,  64,  48,  57,  40,
    38,  16, -10, -28,  92,  22, -18,  29, -10,   5, -13,  49,  19,  24,  70,  34,
    61,  48,  30,  14,  -6,  25,  58,  33,  42,  60,  67,  17,  54,  17,  22,  30,
    67,  44,  -9,  50, -11,  43,  40,  32,  59,  82,  13,  49, -14,  55,  60,  36,
    48,  49,  31,  47,  15,  12,   4,  65,   1,  23,  29,  39,  45,  -2,  84,  69,
     0,  72,  37,  57,  27,  41, -15, -16,  35,  31,  14,  61,  24,   0,  27,  24,
    16,  41,  55,  34,  53,   9,  56,  12,  25,  29,  53,   5,  20, -20,  -8,  20,
    13,  28,  -3,  78,  38,  16,  11,  62,  46,  29,  21,  24,  46,  65,  43, -23,
    89,  18,  74,  21,  38, -12,  19,  12, -19,   8,  15,  33,   4,  57,   9,  -8,
    36,  35,  26,  28,   7,  83,  63,  79,  75,  11,   3,  87,  37,  47,  34,  40,
    39,  19,  20,  42,  27,  34,  39,  77,  13,  42,  59,  64,  45,  -1,  32,  37,
    45,  -5,  53,  -6,   7,  36,  50,  23,   6,  32,   9, -21,  18,  71,  27,  52,
   -25,  31,  35,  42,  -1,  68,  63,  52,  26,  43,  66,  37,  41,  25,  40,  70,
];

/// MLP's checksums are plain remainders: the data isn't followed by zeros first. Table `n` has the
/// remainder of a byte with `n` + 1 more after it, so that many can be taken in one step.
const fn crc8_tables() -> [[u8; 256]; 16] {
    let mut tables = [[0; 256]; 16];
    let mut n = 0;
    while n < 256 {
        let mut crc = n as u8;
        let mut t = 0;
        while t < 16 {
            let mut bit = 0;
            while bit < 8 {
                crc = crc << 1 ^ if crc & 0x80 != 0 { 0x63 } else { 0 };
                bit += 1;
            }
            tables[t][n] = crc;
            t += 1;
        }
        n += 1;
    }
    tables
}

static REMAINDERS: [[u8; 256]; 16] = crc8_tables();

/// All of a substream's bytes combined by XOR, and its checksum.
pub fn sums(data: &[u8]) -> (u8, u8) {
    let (mut parity, mut crc) = (0u128, 0xa2u8);
    let (blocks, rest) = data.as_chunks::<16>();
    for b in blocks {
        parity ^= u128::from_ne_bytes(*b);
        crc = REMAINDERS[15][crc as usize]
            ^ (REMAINDERS[14][b[0] as usize] ^ REMAINDERS[13][b[1] as usize] ^ REMAINDERS[12][b[2] as usize] ^ REMAINDERS[11][b[3] as usize])
            ^ (REMAINDERS[10][b[4] as usize] ^ REMAINDERS[9][b[5] as usize] ^ REMAINDERS[8][b[6] as usize] ^ REMAINDERS[7][b[7] as usize])
            ^ (REMAINDERS[6][b[8] as usize] ^ REMAINDERS[5][b[9] as usize] ^ REMAINDERS[4][b[10] as usize] ^ REMAINDERS[3][b[11] as usize])
            ^ (REMAINDERS[2][b[12] as usize] ^ REMAINDERS[1][b[13] as usize] ^ REMAINDERS[0][b[14] as usize] ^ b[15]);
    }
    sums_from(parity.to_ne_bytes().iter().fold(0, |p, b| p ^ b), crc, rest)
}

/// `sums` taken further, byte by byte.
#[inline(always)]
pub fn sums_from(mut parity: u8, mut crc: u8, data: &[u8]) -> (u8, u8) {
    for b in data {
        parity ^= b;
        crc = REMAINDERS[0][crc as usize] ^ b;
    }
    (parity, crc)
}

/// The checksum of eight more bytes.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
pub fn remainder(crc: u8, b: [u8; 8]) -> u8 {
    let mut left = REMAINDERS[7][crc as usize] ^ b[7];
    for i in 0..7 {
        left ^= REMAINDERS[6 - i][b[i] as usize];
    }
    left
}

const fn restart_table() -> [u8; 256] {
    let mut table = [0; 256];
    let mut n = 0;
    while n < 256 {
        let (mut crc, mut bit) = (n as u8, 0);
        while bit < 8 {
            crc = crc << 1 ^ if crc & 0x80 != 0 { 0x1d } else { 0 };
            bit += 1;
        }
        table[n] = crc;
        n += 1;
    }
    table
}

/// A restart header's checksum, over the bits from `from` to `to`.
pub fn crc8_bits(bits: &Bits, from: usize, to: usize) -> u8 {
    static TABLE: [u8; 256] = restart_table();
    let mut bits = Bits { data: bits.data, at: from };
    // The bits that make no whole byte go first, as zeros before them would change nothing.
    let mut crc = bits.get(((to - from) % 8) as u32) as u8;
    while bits.at < to {
        crc = TABLE[crc as usize] ^ bits.get(8) as u8;
    }
    crc
}

/// A major sync's checksum.
pub fn crc16(data: &[u8]) -> u16 {
    data.iter().fold(0u16, |crc, b| {
        let mut high = crc & 0xff00;
        for _ in 0..8 {
            high = high << 1 ^ if high & 0x8000 != 0 { 0x2d } else { 0 };
        }
        high ^ crc << 8 ^ *b as u16
    })
}
