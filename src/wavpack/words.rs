//! WavPack 5.9.0 entropy_utils.c, read_words.c and write_words.c
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
use super::short;
use anyhow::{ensure, Result};
const EXP2: [u8; 256] = [
    0x00, 0x01, 0x01, 0x02, 0x03, 0x03, 0x04, 0x05, 0x06, 0x06, 0x07, 0x08, 0x08, 0x09, 0x0a, 0x0b,
    0x0b, 0x0c, 0x0d, 0x0e, 0x0e, 0x0f, 0x10, 0x10, 0x11, 0x12, 0x13, 0x13, 0x14, 0x15, 0x16, 0x16,
    0x17, 0x18, 0x19, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1d, 0x1e, 0x1f, 0x20, 0x20, 0x21, 0x22, 0x23,
    0x24, 0x24, 0x25, 0x26, 0x27, 0x28, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2c, 0x2d, 0x2e, 0x2f, 0x30,
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x3a, 0x3b, 0x3c, 0x3d,
    0x3e, 0x3f, 0x40, 0x41, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x48, 0x49, 0x4a, 0x4b,
    0x4c, 0x4d, 0x4e, 0x4f, 0x50, 0x51, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a,
    0x5b, 0x5c, 0x5d, 0x5e, 0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79,
    0x7a, 0x7b, 0x7c, 0x7d, 0x7e, 0x7f, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x87, 0x88, 0x89, 0x8a,
    0x8b, 0x8c, 0x8d, 0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b,
    0x9c, 0x9d, 0x9f, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad,
    0xaf, 0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xbc, 0xbd, 0xbe, 0xbf, 0xc0,
    0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc8, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf, 0xd0, 0xd2, 0xd3, 0xd4,
    0xd6, 0xd7, 0xd8, 0xd9, 0xdb, 0xdc, 0xdd, 0xde, 0xe0, 0xe1, 0xe2, 0xe4, 0xe5, 0xe6, 0xe8, 0xe9,
    0xea, 0xec, 0xed, 0xee, 0xf0, 0xf1, 0xf2, 0xf4, 0xf5, 0xf6, 0xf8, 0xf9, 0xfa, 0xfc, 0xfd, 0xff,
];
pub(super) const LOG2: [u8; 256] = [
    0x00, 0x01, 0x03, 0x04, 0x06, 0x07, 0x09, 0x0a, 0x0b, 0x0d, 0x0e, 0x10, 0x11, 0x12, 0x14, 0x15,
    0x16, 0x18, 0x19, 0x1a, 0x1c, 0x1d, 0x1e, 0x20, 0x21, 0x22, 0x24, 0x25, 0x26, 0x28, 0x29, 0x2a,
    0x2c, 0x2d, 0x2e, 0x2f, 0x31, 0x32, 0x33, 0x34, 0x36, 0x37, 0x38, 0x39, 0x3b, 0x3c, 0x3d, 0x3e,
    0x3f, 0x41, 0x42, 0x43, 0x44, 0x45, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x4d, 0x4e, 0x4f, 0x50, 0x51,
    0x52, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x5c, 0x5d, 0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63,
    0x64, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0x70, 0x71, 0x72, 0x74, 0x75,
    0x76, 0x77, 0x78, 0x79, 0x7a, 0x7b, 0x7c, 0x7d, 0x7e, 0x7f, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85,
    0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95,
    0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4,
    0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf, 0xb0, 0xb1, 0xb2, 0xb2,
    0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xb9, 0xba, 0xbb, 0xbc, 0xbd, 0xbe, 0xbf, 0xc0, 0xc0,
    0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xcb, 0xcb, 0xcc, 0xcd, 0xce,
    0xcf, 0xd0, 0xd0, 0xd1, 0xd2, 0xd3, 0xd4, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd8, 0xd9, 0xda, 0xdb,
    0xdc, 0xdc, 0xdd, 0xde, 0xdf, 0xe0, 0xe0, 0xe1, 0xe2, 0xe3, 0xe4, 0xe4, 0xe5, 0xe6, 0xe7, 0xe7,
    0xe8, 0xe9, 0xea, 0xea, 0xeb, 0xec, 0xed, 0xee, 0xee, 0xef, 0xf0, 0xf1, 0xf1, 0xf2, 0xf3, 0xf4,
    0xf4, 0xf5, 0xf6, 0xf7, 0xf7, 0xf8, 0xf9, 0xf9, 0xfa, 0xfb, 0xfc, 0xfc, 0xfd, 0xfe, 0xff, 0xff,
];
pub(super) fn log(x: u32) -> u32 {
    let x = x.wrapping_add(x >> 9);
    let n = 32 - x.leading_zeros();
    (n << 8) + LOG2[(((x as u64) << 9 >> n) & 255) as usize] as u32
}
/// What `exp` shifts, by a 256th of `n` less 9.
#[inline(always)]
pub(super) const fn exp_part(n: u32) -> u64 {
    256 + EXP2[n as usize & 255] as u64
}
pub(super) fn exp(log: i32) -> i32 {
    let n = log.unsigned_abs();
    let v = 256 + EXP2[n as usize & 255] as u32;
    let x = if n >> 8 <= 9 {
        v >> (9 - (n >> 8))
    } else {
        v.wrapping_shl((n >> 8) - 9)
    } as i32;
    if log < 0 {
        x.wrapping_neg()
    } else {
        x
    }
}
pub(super) fn sample(data: &mut &[u8]) -> Result<i32> {
    Ok(exp(short(data)? as i16 as i32))
}
pub(super) struct Bits<'a> {
    bytes: &'a [u8],
    cache: u64,
    left: u32,
}
impl<'a> Bits<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            cache: 0,
            left: 0,
        }
    }
    // Up to 32 cached bits remain when we refill. A short final word
    // contributes only its real bits, never implicit zero padding.
    #[inline]
    fn refill(&mut self) {
        if let Some((word, rest)) = self.bytes.split_first_chunk::<4>() {
            self.cache |= (u32::from_le_bytes(*word) as u64) << self.left;
            self.left += 32;
            self.bytes = rest;
        } else {
            self.cache |= (super::le(self.bytes) as u64) << self.left;
            self.left += self.bytes.len() as u32 * 8;
            self.bytes = &[];
        }
    }
    #[inline]
    fn consume(&mut self, n: u32) -> Result<()> {
        ensure!(self.left >= n, "truncated WavPack bitstream");
        self.left -= n;
        self.cache >>= n;
        Ok(())
    }
    #[inline]
    pub fn get(&mut self, n: u32) -> Result<u32> {
        if self.left < n {
            self.refill();
        }
        let x = self.cache & ((1u64 << n) - 1);
        self.consume(n)?;
        Ok(x as u32)
    }
}
#[derive(Default)]
struct Channel {
    median: [u32; 3],
}
#[cfg(test)]
impl Channel {
    /// `step` as WavPack's source has it.
    fn range(&mut self, count: u32) -> (u32, u32) {
        let mut low = 0u32;
        for (i, m) in self.median.iter_mut().enumerate() {
            let width = (*m >> 4) + 1;
            let div = 128 >> i;
            if count == i as u32 {
                *m -= m.wrapping_add(div - 2) / div * 2;
                return (low, width);
            }
            *m = m.wrapping_add(m.wrapping_add(div) / div * 5);
            if i == 2 {
                return (low.wrapping_add(width.wrapping_mul(count - 2)), width);
            }
            low += width;
        }
        unreachable!()
    }
}
/// How each median moves for a sample of class 0, 1, 2 and above: what to add before the
/// division by 128, 64 or 32, and what to multiply by after it. Down by two parts, up by five.
pub(super) const MOVES: [[(u32, u32); 3]; 4] = {
    const DOWN: u32 = 2u32.wrapping_neg();
    [
        [(126, DOWN), (0, 0), (0, 0)],
        [(128, 5), (62, DOWN), (0, 0)],
        [(128, 5), (64, 5), (30, DOWN)],
        [(128, 5), (64, 5), (32, 5)],
    ]
};
/// The medians' next values for a sample of class `count`, the class's lowest value and its
/// highest less that. Without branches: which class comes next can't be predicted.
#[inline(always)]
pub(super) fn step(m: &mut [u32; 3], count: u32) -> (u32, u32) {
    let [a, b, c] = m.map(|m| m >> 4);
    let class = count.min(2);
    let max = select(class > 1, c, select(class > 0, b, a));
    let low = select(class > 1, a.wrapping_add(b).wrapping_add(2), select(class > 0, a + 1, 0));
    let low = low.wrapping_add((c + 1).wrapping_mul(count - class));
    let moves = &MOVES[count.min(3) as usize];
    for i in 0..3 {
        m[i] = m[i].wrapping_add((m[i].wrapping_add(moves[i].0) >> (7 - i)).wrapping_mul(moves[i].1));
    }
    (low, max)
}
#[inline(always)]
pub(super) fn select(which: bool, a: u32, b: u32) -> u32 {
    std::hint::select_unpredictable(which, a, b)
}

/// Bytes that must be readable after a bitstream.
pub(super) const SLACK: usize = 8;

pub(super) struct Words<'a> {
    /// The bitstream and `SLACK` bytes more, whatever they are.
    pub(super) bytes: &'a [u8],
    /// The next byte to load, the bits loaded and not used, and how many of them count.
    pub(super) at: usize,
    pub(super) cache: u64,
    pub(super) left: u32,
    pub(super) medians: [[u32; 3]; 2],
    // A unary code carries one bit of the following code as well.
    pub(super) held: Option<u32>,
    pub(super) zeros: u32,
}
impl<'a> Words<'a> {
    pub fn new(n: usize, mut entropy: &[u8], bytes: &'a [u8]) -> Result<Self> {
        let mut medians = [[0; 3]; 2];
        for m in medians[..n].iter_mut().flatten() {
            *m = exp(short(&mut entropy)? as i32) as u32;
        }
        ensure!(entropy.is_empty(), "invalid WavPack entropy metadata");
        const _: () = assert!(SLACK >= 8);
        ensure!(bytes.len() >= SLACK, "truncated WavPack bitstream");
        Ok(Self { bytes, at: 0, cache: 0, left: 0, medians, held: None, zeros: 0 })
    }
    /// A run length: unary for its bits, then all of them but the first.
    #[cold]
    pub(super) fn run(&mut self) -> Result<u32> {
        self.refill();
        let n = self.cache.trailing_ones();
        ensure!(n <= 32, "invalid WavPack unary code");
        self.consume(n + 1);
        self.refill();
        if n < 2 {
            return Ok(n);
        }
        let low = self.cache as u32 & ((1 << (n - 1)) - 1);
        self.consume(n - 1);
        Ok(1 << (n - 1) | low)
    }
    /// Tops the cache up to 56 bits or more. Past the end it repeats the last bytes: `check`
    /// finds that out.
    #[inline(always)]
    pub(super) fn refill(&mut self) {
        let at = self.at.min(self.bytes.len() - 8);
        // SAFETY: `new` made sure of eight bytes, and these are the last ones or some before.
        let word = u64::from_le(unsafe { self.bytes.as_ptr().add(at).cast::<u64>().read_unaligned() });
        self.cache |= word << self.left;
        self.at += ((63 - self.left) >> 3) as usize;
        self.left |= 56;
    }
    #[inline(always)]
    pub(super) fn consume(&mut self, n: u32) {
        self.cache >>= n;
        self.left -= n;
    }
    /// Whether everything used so far was in the bitstream.
    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            self.at * 8 - self.left as usize <= (self.bytes.len() - SLACK) * 8,
            "truncated WavPack bitstream"
        );
        Ok(())
    }

    /// The next frames' residuals, for `N` channels.
    pub fn read<const N: usize>(&mut self, frames: &mut [[i32; 2]]) -> Result<()> {
        #[cfg(target_arch = "x86_64")]
        if super::x86::avx2() {
            // SAFETY: the processor has what it is compiled for.
            return unsafe { super::x86::read_words::<N>(self, frames) };
        }
        #[cfg(target_arch = "aarch64")]
        if super::arm::neon() {
            return super::arm::read_words::<N>(self, frames);
        }
        #[cfg(target_arch = "arm")]
        if super::arm32::usable() {
            return super::arm32::words::read_words::<N>(self, frames);
        }
        self.read_any::<N>(frames, 0)
    }
    /// `read`, of whose first frame `have` samples are there already.
    #[inline(always)]
    pub(super) fn read_any<const N: usize>(&mut self, frames: &mut [[i32; 2]], mut have: usize) -> Result<()> {
        // Everything in local variables, which the compiler can keep in registers.
        let mut w = Self { bytes: self.bytes, ..*self };
        // `idle`: the sample before this one's code said that this is of class 0.
        // `more`: it said that this one's class is one higher.
        let (mut idle, mut more) = match w.held {
            None => (0, 0),
            Some(b) => (1 - b, b),
        };
        for frame in frames {
            for c in std::mem::take(&mut have)..N {
                if w.medians[0][0] < 2 && w.medians[1][0] < 2 && idle | more == 0 && w.silent()? {
                    frame[c] = 0;
                    continue;
                }
                // A word is at most 17 bits of class, 32 of value and the sign.
                w.refill();
                let ones = (!w.cache).trailing_zeros();
                let read = idle.wrapping_sub(1);
                let mut count = ((ones >> 1) + more) & read;
                if ones >= 16 && idle == 0 {
                    ensure!(ones == 16, "invalid WavPack unary code");
                    w.consume(17);
                    let ones = w.run()?.wrapping_add(16);
                    w.refill();
                    count = (ones >> 1).wrapping_add(more);
                    more = ones & 1;
                    idle = 1 - more;
                } else {
                    w.consume((ones + 1) & read);
                    more = ones & read & 1;
                    idle = !ones & read & 1;
                }
                let (low, max) = step(&mut w.medians[c], count);
                // The value in its class takes n - 1 or n bits: the `n - 1` bits
                // are enough where they are under `extra`.
                let short = 31 - (max | 1).leading_zeros();
                let bits = w.cache;
                let x = bits as u32 & ((1 << short) - 1);
                let extra = (2u32 << short).wrapping_sub(max + 1);
                let long = (x >= extra) as u32;
                let next = (bits >> short) as u32;
                let code = select(long != 0, (2 * x + (next & 1)).wrapping_sub(extra), x);
                let sign = ((next >> long) & 1).wrapping_neg();
                w.consume(short + 1 + long);
                frame[c] = (low.wrapping_add(code) ^ sign) as i32;
            }
        }
        w.held = (idle | more != 0).then_some(more);
        *self = w;
        self.check()
    }
    /// With both channels' first medians at the bottom, zeros come in runs. Whether this
    /// sample is one.
    #[cold]
    pub(super) fn silent(&mut self) -> Result<bool> {
        if self.zeros != 0 {
            self.zeros -= 1;
        } else {
            self.zeros = self.run()?;
            if self.zeros != 0 {
                self.medians = [[0; 3]; 2];
            }
        }
        Ok(self.zeros != 0)
    }
}

#[derive(Default)]
pub(super) struct Writer {
    data: Vec<u8>,
    bits: u64,
    used: u32,
}
impl Writer {
    // At most 31 pending bits and up to 32 more per call fit in u64.
    #[inline]
    pub fn put(&mut self, x: u32, n: u32) {
        debug_assert!(n <= 32);
        self.bits |= ((x as u64) & ((1u64 << n) - 1)) << self.used;
        self.used += n;
        if self.used >= 32 {
            self.data
                .extend_from_slice(&(self.bits as u32).to_le_bytes());
            self.used -= 32;
            self.bits >>= 32;
        }
    }
    pub fn run(&mut self, x: u32) {
        let n = 32 - x.leading_zeros();
        self.put(!0, n);
        self.put(0, 1);
        self.put(x, n.saturating_sub(1));
    }
    /// Leaves fewer than eight bits waiting.
    fn settle(&mut self) {
        let bytes = self.used / 8;
        self.data.extend_from_slice(&self.bits.to_le_bytes()[..bytes as usize]);
        self.bits >>= bytes * 8;
        self.used -= bytes * 8;
    }
    pub fn finish(mut self) -> Vec<u8> {
        // The stream ends on a 16-bit boundary with ones for padding.
        let mut bytes = self.used.div_ceil(8) as usize;
        bytes += (self.data.len() + bytes) % 2;
        let tail = self.bits | (u64::MAX << self.used);
        self.data.extend_from_slice(&tail.to_le_bytes()[..bytes]);
        self.data
    }
}
/// The class `x` is in with these medians. Only the higher classes, two or three in a hundred,
/// take a branch.
#[inline(always)]
pub(super) fn class(m: &[u32; 3], x: u32) -> u32 {
    let [a, b, c] = m.map(|v| (v >> 4) + 1);
    let high = a.wrapping_add(b);
    let count = (x >= a) as u32 + (x >= high) as u32;
    if x >= high.wrapping_add(c) && count == 2 {
        return 2 + (x - high) / c;
    }
    count
}

compiled! {
    fn scan_1(medians: &mut [[u32; 3]; 2], samples: &[[i32; 2]]) as scan::<1>
}
compiled! {
    fn scan_2(medians: &mut [[u32; 3]; 2], samples: &[[i32; 2]]) as scan::<2>
}
/// The medians after the samples, seen from the end.
#[inline(always)]
fn scan<const N: usize>(medians: &mut [[u32; 3]; 2], samples: &[[i32; 2]]) {
    let [mut one, mut two] = *medians;
    for frame in samples.iter().rev() {
        let count = class(&one, frame[0].unsigned_abs());
        step(&mut one, count);
        if N == 2 {
            let count = class(&two, frame[1].unsigned_abs());
            step(&mut two, count);
        }
    }
    *medians = [one, two];
}

/// The channels, and the memory for what is written: new for every block, it costs time.
#[derive(Default)]
pub(super) struct Entropy([Channel; 2], Vec<u8>);
impl Entropy {
    pub fn scan(&mut self, samples: &[[i32; 2]], n: usize) {
        let mut medians = [[0; 3]; 2];
        for _ in 0..2048usize.div_ceil(samples.len()) {
            if n == 1 { scan_1(&mut medians, samples) } else { scan_2(&mut medians, samples) }
        }
        self.0 = medians.map(|median| Channel { median });
    }
    pub fn medians(&self) -> [[u32; 3]; 2] {
        [self.0[0].median, self.0[1].median]
    }
    pub fn set_medians(&mut self, medians: [[u32; 3]; 2]) {
        self.0 = medians.map(|median| Channel { median });
    }
    pub fn metadata(&mut self, n: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for c in &mut self.0[..n] {
            for m in &mut c.median {
                let code = log(*m);
                *m = exp(code as i32) as u32;
                data.extend_from_slice(&(code as u16).to_le_bytes());
            }
        }
        data
    }
    /// Gives back what `encode` returned, for the next block.
    pub fn done_with(&mut self, bytes: Vec<u8>) {
        self.1 = bytes;
    }
    pub fn encode(&mut self, frames: &[[i32; 2]], n: usize) -> Vec<u8> {
        #[cfg(target_arch = "x86_64")]
        if super::x86::avx2() {
            // SAFETY: the processor has what it is compiled for.
            return unsafe {
                if n == 1 { super::x86::write_one(self, frames) } else { super::x86::write_two(self, frames) }
            };
        }
        #[cfg(target_arch = "aarch64")]
        if n == 2 && super::arm::neon() {
            return super::arm::write_two(self, frames);
        }
        if n == 1 { self.write::<1, [[u32; 3]; 2]>(frames) } else { self.write::<2, [[u32; 3]; 2]>(frames) }
    }
    #[inline(always)]
    pub(super) fn write<const N: usize, M: Medians>(&mut self, frames: &[[i32; 2]]) -> Vec<u8> {
        /// Frames, and the bytes they can take: 7 a sample, and 8 are written at a time.
        const PART: usize = 128;
        const ROOM: usize = PART * 2 * 7 + 8;
        let mut data = std::mem::take(&mut self.1);
        data.clear();
        data.reserve(frames.len() * N * 2);
        let mut out = Writer { data, ..Writer::default() };
        let mut medians = M::new([self.0[0].median, self.0[1].median]);
        let mut p = Put::default();
        let mut zeros = 0;
        let mut bytes = [0u8; ROOM];
        for part in frames.chunks(PART) {
            let mut done = 0;
            let mut slow = 0;
            while done < part.len() {
                if slow == 0 {
                    let n = if N == 2 { medians.write(&part[done..], &mut p, &mut bytes) } else { 0 };
                    done += n;
                    // Whatever stopped it, and where it is stopped at once, a few frames more.
                    slow = if n == 0 && p.ones < 8 { 8 } else { 1 };
                    continue;
                }
                slow -= 1;
                let frame = part[done];
                done += 1;
                let mut m = medians.get();
                for c in 0..N {
                    let x = frame[c];
                    if m[0][0] < 2 && m[1][0] < 2 && p.unary == 0 {
                        if x == 0 {
                            if zeros == 0 {
                                m = [[0; 3]; 2];
                            }
                            zeros += 1;
                            continue;
                        }
                        p = p.end(&mut out, &bytes);
                        out.run(zeros);
                        p = p.go_on(&mut out);
                        zeros = 0;
                    }
                    let count = class(&m[c], (x ^ (x >> 31)) as u32);
                    let (low, max) = step(&mut m[c], count);
                    p.word(x, (count, low, max), &mut out, &mut bytes);
                }
                medians = M::new(m);
            }
            p.save(&mut out, &bytes);
        }
        p.end(&mut out, &bytes);
        if zeros != 0 {
            out.run(zeros);
        }
        for (c, median) in self.0.iter_mut().zip(medians.get()) {
            c.median = median;
        }
        out.finish()
    }
}

/// Both channels' medians, as the processor likes to hold them.
pub(super) trait Medians: Copy {
    fn new(m: [[u32; 3]; 2]) -> Self;
    fn get(self) -> [[u32; 3]; 2];
    /// Writes frames of two samples up to one it leaves to the caller, and says how many: none for
    /// one channel. A run of zeros could begin in that frame, or a class is above 3, or two words
    /// are too long for one go.
    fn write(&mut self, frames: &[[i32; 2]], p: &mut Put, bytes: &mut [u8]) -> usize;
}
impl Medians for [[u32; 3]; 2] {
    #[inline(always)]
    fn new(m: [[u32; 3]; 2]) -> Self {
        m
    }
    #[inline(always)]
    fn get(self) -> [[u32; 3]; 2] {
        self
    }
    #[inline(always)]
    fn write(&mut self, _: &[[i32; 2]], _: &mut Put, _: &mut [u8]) -> usize {
        0
    }
}

/// Where the writing is. The last sample's word waits until the next one's class is known, as
/// its unary code tells whether that is 0. `unary` is 0 for a word without the code, as the one
/// before said it all; then the next one has it.
///
/// Passed by value to what is seldom done, so that the compiler can keep it in registers.
#[derive(Clone, Copy, Default)]
pub(super) struct Put {
    /// Fewer than eight bits, and the bytes before them.
    pub(super) bits: u64,
    pub(super) used: u32,
    pub(super) at: usize,
    pub(super) ones: u32,
    pub(super) body: u32,
    pub(super) len: u32,
    pub(super) unary: u32,
}
impl Put {
    /// Writes the last word, and holds `x`'s back.
    #[inline(always)]
    fn word(&mut self, x: i32, (count, low, max): (u32, u32, u32), out: &mut Writer, bytes: &mut [u8]) {
        // `short` bits, or one more for the higher values.
        let code = ((x ^ (x >> 31)) as u32).wrapping_sub(low);
        let short = 31 - (max | 1).leading_zeros();
        let extra = (2u32 << short).wrapping_sub(max + 1);
        let long = (code >= extra) as u32;
        let far = code.wrapping_add(extra);
        let value = select(long != 0, (far >> 1) | (far & 1) << short, code);
        self.push(count, value | (x as u32 >> 31) << (short + long), short + long + 1, out, bytes);
    }
    /// The same with the value and the sign as they are to be written: `len` bits.
    #[inline(always)]
    pub(super) fn push(&mut self, count: u32, body: u32, len: u32, out: &mut Writer, bytes: &mut [u8]) {
        let some = (count != 0) as u32;
        let more = some & self.unary;
        let n = self.ones + more;
        if n < 16 {
            let start = (n + 1) * self.unary;
            let word = ((1u64 << n) - 1) | (self.body as u64) << start;
            self.bits |= word << self.used;
            self.used += start + self.len;
            bytes[self.at..self.at + 8].copy_from_slice(&self.bits.to_le_bytes());
            self.at += (self.used >> 3) as usize;
            self.bits >>= self.used & 56;
            self.used &= 7;
        } else {
            *self = self.long(more, out, bytes);
        }
        self.ones = 2 * (count - more);
        self.len = len;
        self.body = body;
        self.unary = some | (self.unary ^ 1);
    }
    /// The bytes so far to `out`, without the last word.
    #[inline(always)]
    pub(super) fn save(&mut self, out: &mut Writer, bytes: &[u8]) {
        out.data.extend_from_slice(&bytes[..self.at]);
        self.at = 0;
    }
    /// The last word, when its unary code is a long one.
    #[cold]
    #[inline(never)]
    fn long(self, more: u32, out: &mut Writer, bytes: &[u8]) -> Self {
        out.data.extend_from_slice(&bytes[..self.at]);
        (out.bits, out.used) = (self.bits, self.used);
        flush(out, (self.ones, self.body, self.len), more != 0);
        self.go_on(out)
    }
    /// Everything so far to `out`, the last word too.
    #[cold]
    #[inline(never)]
    pub(super) fn end(self, out: &mut Writer, bytes: &[u8]) -> Self {
        out.data.extend_from_slice(&bytes[..self.at]);
        (out.bits, out.used) = (self.bits, self.used);
        if self.unary != 0 {
            flush(out, (self.ones, self.body, self.len), false);
        } else {
            out.put(self.body, self.len);
        }
        Self::default()
    }
    /// From where `out` is.
    pub(super) fn go_on(mut self, out: &mut Writer) -> Self {
        out.settle();
        (self.bits, self.used, self.at) = (out.bits, out.used, 0);
        self
    }
}
/// The most bits `Medians::write` adds in one go: with up to 7 that wait they fit in 64.
pub(super) const MOST: u32 = 56;
/// What the unary codes of two words are, the one held back and the next, when two more samples'
/// classes are known, none above 3. By the held word's state (0 without a code, else half its ones
/// and 1), then the classes. The codes' ones, both codes' lengths, and the second sample's state
/// times 16.
pub(super) const CODES: [[u8; 8]; 80] = {
    let mut all = [[0; 8]; 80];
    let mut i = 0;
    while i < 80 {
        let (state, first, second) = (i as u32 / 16, i as u32 / 4 % 4, i as u32 % 4);
        // As `Put::word` does it.
        let unary = (state != 0) as u32;
        let more = (first != 0) as u32 & unary;
        let n = state.saturating_sub(1) * 2 + more;
        let start = (n + 1) * unary;
        let ones = 2 * (first - more);
        let next = (first != 0) as u32 | (unary ^ 1);
        let more = (second != 0) as u32 & next;
        let m = ones + more;
        let ones = 2 * (second - more);
        let last = (second != 0) as u32 | (next ^ 1);
        let code = [(1u32 << n) - 1, (1 << m) - 1, start, (m + 1) * next, last * (ones / 2 + 1) * 16];
        let mut k = 0;
        while k < 5 {
            all[i][k] = code[k] as u8;
            k += 1;
        }
        i += 1;
    }
    all
};

fn flush(bits: &mut Writer, (ones, body, len): (u32, u32, u32), more: bool) {
    let n = ones + more as u32;
    // Most words fit the prefix, terminator, value and sign in one write.
    if n < 16 && n + 1 + len <= 32 {
        bits.put(((1 << n) - 1) | (body << (n + 1)), n + 1 + len);
    } else {
        let ones = n.min(16);
        bits.put((1 << ones) - 1, ones + 1);
        if n >= 16 {
            bits.run(n - 16);
        }
        bits.put(body, len);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{Channel, Entropy, Words, SLACK};

    /// Compares a way of writing two channels with the plain loop: the bytes, and the medians after.
    pub fn same_words(write: impl Fn(&mut Entropy, &[[i32; 2]]) -> Vec<u8>) {
        let mut x = 1u32;
        let mut next = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x >> 1
        };
        for size in 0..32 {
            for other in [size, 0, 3, 16] {
                // How often a sample is `far` bits larger: never, now and then, or half the time.
                for often in [0, 20, 64] {
                    let far = next() >> 28;
                    let frames: Vec<[i32; 2]> = (0..1500)
                        .map(|i| {
                            [size, other].map(|size| {
                                let bits = if next() >> 24 < often { (size + far).min(31) } else { size };
                                let v = (next() as u64 >> (31 - bits)) as i32;
                                // stretches of nothing, and the largest there are
                                match i % 500 {
                                    400..450 => 0,
                                    490.. if size == 31 => i32::MIN,
                                    _ if next() & 1 << 20 == 0 => v,
                                    _ => !v,
                                }
                            })
                        })
                        .collect();
                    let mut plain = Entropy::default();
                    // From medians too low, and from what fits.
                    if often != 20 {
                        plain.scan(&frames, 2);
                    }
                    let mut fast = Entropy([0, 1].map(|c| Channel { median: plain.0[c].median }), Vec::new());
                    for part in frames.chunks(777) {
                        let want = plain.write::<2, [[u32; 3]; 2]>(part);
                        assert!(write(&mut fast, part) == want, "{size} and {other} bits, {often} of 128 with {far} more");
                        assert_eq!(fast.0[0].median, plain.0[0].median);
                        assert_eq!(fast.0[1].median, plain.0[1].median);
                    }
                }
            }
        }
    }

    /// Reads back what `Entropy` writes, for sizes from silence to 31 bits.
    #[test]
    fn words_come_back() {
        let mut x = 1u32;
        let mut next = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x
        };
        for n in [1, 2] {
            for size in 0..31 {
                let frames: Vec<_> = (0..3000)
                    .map(|i| {
                        let mut v = || {
                            // Now and then far more than the medians expect, and stretches of nothing.
                            let bits = if next() >> 25 == 0 { 30 } else { size };
                            let v = (next() >> 1 >> (31 - bits)) as i32;
                            if next() & 1 << 20 == 0 || i % 1000 > 800 { v } else { !v }
                        };
                        let v = if i % 1000 > 900 { [0; 2] } else { [v(), v()] };
                        if n == 1 { [v[0], 0] } else { v }
                    })
                    .collect();
                let mut e = Entropy::default();
                e.scan(&frames, n);
                let medians = e.metadata(n);
                let mut bytes = e.encode(&frames, n);
                let len = bytes.len();
                bytes.extend([0xff; SLACK]);
                let read = |bytes: &[u8]| {
                    let mut got = vec![[0; 2]; frames.len()];
                    let mut w = Words::new(n, &medians, bytes)?;
                    for part in got.chunks_mut(701) {
                        if n == 1 { w.read::<1>(part)? } else { w.read::<2>(part)? }
                    }
                    anyhow::Ok(got)
                };
                assert!(read(&bytes).unwrap() == frames, "{n} channels, {size} bits");
                // Short of its last bytes, it is found to be.
                assert!(read(&bytes[..len / 2 + SLACK]).is_err());
            }
        }
    }

    #[test]
    fn classes_step_as_wavpack_does() {
        for m in (0..4096u32).chain([65535, 1 << 20, 1 << 27]) {
            for count in 0..40 {
                let mut a = Channel { median: [m, m / 2 + 1, m ^ 5] };
                let mut b = a.median;
                let (low, width) = a.range(count);
                assert_eq!((low, width - 1), super::step(&mut b, count));
                assert_eq!(a.median, b);
            }
        }
    }
}
