// MD5 as in RFC 1321. The way audio samples are turned into bytes follows libFLAC's
// src/libFLAC/md5.c, which is in the public domain (Colin Plumb, 1993; changes for FLAC by
// Josh Coalson and Xiph.Org).

//! The MD5 of the unencoded audio that a FLAC stream carries in its stream info block.
//!
//! The audio is hashed as interleaved little-endian samples, each `ceil(bits / 8)` bytes wide.
//! The decoder and the encoder pack their samples into bytes themselves and call [`Md5::update`].

const K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// A running MD5.
#[derive(Clone)]
pub struct Md5 {
    state: [u32; 4],
    /// Bytes hashed so far.
    length: u64,
    /// Input not yet making up a whole 64-byte block.
    pending: [u8; 64],
    pending_len: usize,
}

impl Default for Md5 {
    fn default() -> Self {
        Md5::new()
    }
}

impl Md5 {
    pub fn new() -> Md5 {
        Md5 {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            length: 0,
            pending: [0; 64],
            pending_len: 0,
        }
    }

    /// Hashes more bytes.
    pub fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        if self.pending_len > 0 {
            let take = (64 - self.pending_len).min(data.len());
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&data[..take]);
            self.pending_len += take;
            data = &data[take..];
            if self.pending_len < 64 {
                return;
            }
            let block = self.pending;
            transform(&mut self.state, &block);
            self.pending_len = 0;
        }
        let mut blocks = data.chunks_exact(64);
        for block in &mut blocks {
            transform(&mut self.state, block.try_into().unwrap());
        }
        let rest = blocks.remainder();
        self.pending[..rest.len()].copy_from_slice(rest);
        self.pending_len = rest.len();
    }

    /// Finishes the hash.
    pub fn finalize(mut self) -> [u8; 16] {
        let bits = self.length.wrapping_mul(8);
        let mut tail = [0u8; 72];
        tail[0] = 0x80;
        let pad = if self.pending_len < 56 { 56 - self.pending_len } else { 120 - self.pending_len };
        self.update(&tail[..pad]);
        self.update(&bits.to_le_bytes());
        let mut out = [0u8; 16];
        for (o, s) in out.chunks_exact_mut(4).zip(self.state) {
            o.copy_from_slice(&s.to_le_bytes());
        }
        out
    }
}

#[inline(always)]
fn step(f: u32, a: u32, b: u32, m: u32, k: u32, s: u32) -> u32 {
    a.wrapping_add(f).wrapping_add(m).wrapping_add(k).rotate_left(s).wrapping_add(b)
}

fn transform(state: &mut [u32; 4], block: &[u8; 64]) {
    let mut m = [0u32; 16];
    for (w, b) in m.iter_mut().zip(block.chunks_exact(4)) {
        *w = u32::from_le_bytes(b.try_into().unwrap());
    }
    // The constants are read through an opaque reference so that the compiler sees them as
    // loads, not immediates. With immediates it moves each constant to the end of its step's
    // sum, after the round function, which lengthens the chain from step to step; this way it
    // adds the constant to the message word first. Measured: 14% faster (Zen 4).
    let k: &[u32; 64] = std::hint::black_box(&K);
    let [mut a, mut b, mut c, mut d] = *state;

    macro_rules! round {
        ($f:expr, $index:expr, $shifts:expr, $base:expr) => {
            let mut i = 0;
            while i < 16 {
                let s: [u32; 4] = $shifts;
                a = step($f(b, c, d), a, b, m[$index(i)], k[$base + i], s[0]);
                d = step($f(a, b, c), d, a, m[$index(i + 1)], k[$base + i + 1], s[1]);
                c = step($f(d, a, b), c, d, m[$index(i + 2)], k[$base + i + 2], s[2]);
                b = step($f(c, d, a), b, c, m[$index(i + 3)], k[$base + i + 3], s[3]);
                i += 4;
            }
        };
    }
    round!(|x: u32, y: u32, z: u32| z ^ (x & (y ^ z)), |i: usize| i, [7, 12, 17, 22], 0);
    round!(|x: u32, y: u32, z: u32| y ^ (z & (x ^ y)), |i: usize| (5 * i + 1) & 15, [5, 9, 14, 20], 16);
    round!(|x: u32, y: u32, z: u32| x ^ y ^ z, |i: usize| (3 * i + 5) & 15, [4, 11, 16, 23], 32);
    round!(|x: u32, y: u32, z: u32| y ^ (x | !z), |i: usize| (7 * i) & 15, [6, 10, 15, 21], 48);

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(d: [u8; 16]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn md5(data: &[u8]) -> String {
        let mut h = Md5::new();
        h.update(data);
        hex(h.finalize())
    }

    #[test]
    fn rfc_1321_test_suite() {
        assert_eq!(md5(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
        assert_eq!(md5(b"abcdefghijklmnopqrstuvwxyz"), "c3fcd3d76192e4007dfb496cca67e13b");
        assert_eq!(
            md5(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn any_split_gives_the_same_hash() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let whole = md5(&data);
        for cut in [0, 1, 55, 56, 63, 64, 65, 119, 120, 128, 999, 1000] {
            let mut h = Md5::new();
            h.update(&data[..cut]);
            h.update(&data[cut..]);
            assert_eq!(hex(h.finalize()), whole, "cut at {cut}");
        }
    }
}
