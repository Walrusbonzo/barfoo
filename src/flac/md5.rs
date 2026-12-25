// MD5 as in RFC 1321. The way audio samples are turned into bytes follows libFLAC's
// src/libFLAC/md5.c, which is in the public domain (Colin Plumb, 1993; changes for FLAC by
// Josh Coalson and Xiph.Org).

//! The MD5 of the unencoded audio that a FLAC stream carries in its stream info block.
//!
//! The audio is hashed as interleaved little-endian samples, each `ceil(bits / 8)` bytes wide.
//! The decoder and the encoder pack their samples into bytes themselves; the decoder calls
//! [`Md5::update`], the encoder [`Md5::defer`].
//!
//! MD5 is one long chain of additions and rotations: each of a block's 64 steps needs the
//! result of the one before, so a processor that could run six instructions at a time runs
//! about two. Two things here are for that. On x86-64 and ARM the steps are written in assembly
//! ([`groups`]), in the order that keeps the chain shortest, which the compiler does not find.
//! And a caller with other work that is just as chained, such as the encoder's
//! autocorrelation, can take the hashing of a frame as a [`Deferred`] and do it a few steps
//! at a time between its own: the processor then runs both chains at once.

#[cfg(target_arch = "x86_64")]
mod many;

static K: [u32; 64] = [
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
    pub fn update(&mut self, data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        self.absorb(data);
    }

    /// Hashes bytes whose length has been counted already.
    fn absorb(&mut self, mut data: &[u8]) {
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

    /// Takes `data` as the next bytes to hash, as [`update`](Md5::update) does, but leaves
    /// the work to whoever holds the result: see [`Deferred`]. Whatever is still waiting when
    /// that is dropped is hashed then, so the hash is the same either way.
    pub fn defer<'a>(&'a mut self, data: &'a [u8]) -> Deferred<'a> {
        self.length = self.length.wrapping_add(data.len() as u64);
        // Finish the block the earlier bytes began, so that what waits starts on a block.
        let head = if self.pending_len > 0 { (64 - self.pending_len).min(data.len()) } else { 0 };
        self.absorb(&data[..head]);
        Deferred { md5: self, rest: &data[head..] }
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

/// How many hashes [`update_all`] is best called with.
pub const ABREAST: usize = 8;

/// Hashes the same number of bytes, whole 64-byte blocks, from the front of each input: as many as
/// the shortest has. Returns how many. With several inputs, of up to [`ABREAST`], this is much
/// faster than one after the other on processors with AVX2.
///
/// The hashes must have had nothing but whole blocks so far.
pub fn update_all(hashes: &mut [(&mut Md5, &[u8])]) -> usize {
    let count = hashes.iter().map(|h| h.1.len() / 64).min().unwrap_or(0);
    assert!(hashes.iter().all(|h| h.0.pending_len == 0));
    #[cfg(target_arch = "x86_64")]
    if hashes.len() > 1 && many::available() {
        for some in hashes.chunks_mut(many::LANES) {
            // A lane without a hash of its own does the first one's again.
            let at = |lane: usize| if lane < some.len() { lane } else { 0 };
            let mut states = std::array::from_fn(|lane| some[at(lane)].0.state);
            many::transform(&mut states, &std::array::from_fn(|lane| some[at(lane)].1.as_chunks::<64>().0), count);
            for ((md5, _), state) in some.iter_mut().zip(states) {
                md5.state = state;
                md5.length = md5.length.wrapping_add(64 * count as u64);
            }
        }
        return 64 * count;
    }
    for (md5, data) in hashes {
        md5.update(&data[..64 * count]);
    }
    64 * count
}

/// Bytes that an [`Md5`] has been given but has not hashed yet ([`Md5::defer`]).
///
/// They start on a block boundary of the hash. Code that can run a block's steps between its
/// own work takes blocks off the front with [`waiting`](Deferred::waiting) and
/// [`taken`](Deferred::taken); dropping this hashes the rest.
pub struct Deferred<'a> {
    md5: &'a mut Md5,
    /// Not hashed yet. If it is not empty, the hash has no partial block pending.
    rest: &'a [u8],
}

impl<'a> Deferred<'a> {
    /// How many whole blocks are waiting.
    #[cfg_attr(not(any(target_arch = "x86_64", target_arch = "aarch64")), allow(dead_code))]
    pub fn blocks(&self) -> usize {
        self.rest.len() / 64
    }

    /// The whole blocks that are waiting, and the hash's four words as they stand before the
    /// first of them: for a caller that runs the blocks' steps itself. For each block in
    /// turn it runs the eight groups of [`groups`], in order, on a copy of the words, and adds
    /// the outcome to the words. Then it says how far it got with [`taken`](Deferred::taken).
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline(always)]
    pub(crate) fn waiting(&self) -> (&'a [[u8; 64]], [u32; 4]) {
        debug_assert!(self.rest.len() < 64 || self.md5.pending_len == 0);
        (self.rest.as_chunks::<64>().0, self.md5.state)
    }

    /// Takes the first `count` waiting blocks as hashed, with `words` what they made of the
    /// hash's four words.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline(always)]
    pub(crate) fn taken(&mut self, count: usize, words: [u32; 4]) {
        debug_assert!(count <= self.blocks());
        self.md5.state = words;
        self.rest = self.rest.get(64 * count..).unwrap_or_default();
    }
}

impl Drop for Deferred<'_> {
    fn drop(&mut self) {
        self.md5.absorb(self.rest);
    }
}

#[cfg(target_arch = "aarch64")]
pub(crate) use arm as groups;
#[cfg(target_arch = "x86_64")]
pub(crate) use x86 as groups;

#[inline(always)]
fn step(f: u32, a: u32, b: u32, m: u32, k: u32, s: u32) -> u32 {
    a.wrapping_add(f).wrapping_add(m).wrapping_add(k).rotate_left(s).wrapping_add(b)
}

/// One block, on x86-64 and ARM: the eight groups of steps one after the other.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn transform(state: &mut [u32; 4], block: &[u8; 64]) {
    let mut words = *state;
    groups::group_0(&mut words, block);
    groups::group_1(&mut words, block);
    groups::group_2(&mut words, block);
    groups::group_3(&mut words, block);
    groups::group_4(&mut words, block);
    groups::group_5(&mut words, block);
    groups::group_6(&mut words, block);
    groups::group_7(&mut words, block);
    for (state, word) in state.iter_mut().zip(words) {
        *state = state.wrapping_add(word);
    }
}

/// One block, on any other processor.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn transform(state: &mut [u32; 4], block: &[u8; 64]) {
    transform_portable(state, block)
}

/// One block in plain Rust.
#[cfg_attr(any(target_arch = "x86_64", target_arch = "aarch64"), allow(dead_code))]
fn transform_portable(state: &mut [u32; 4], block: &[u8; 64]) {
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

/// The 64 steps of a block in assembly, as eight groups of eight to be run in order.
///
/// A step is `a = b + rotl(a + f(b, c, d) + message word + constant, s)`, and `b` is the
/// result of the step before, so what counts is how many instructions lie between `b` and
/// the new `a`. Everything that does not need `b` is added to `a` first. The second round's
/// function, `(b & d) | (c & !d)`, is two terms with no bits in common: they are added one
/// after the other, and only the first waits for `b`. That leaves five instructions in the
/// chain in the first and last rounds and four in the middle two, 288 cycles a block where
/// the compiler's code takes about 346 (Zen 4).
///
/// The groups exist so that a caller can put work of its own between them; each begins and
/// ends with the four words in their usual places.
#[cfg(target_arch = "x86_64")]
pub(crate) mod x86 {
    use std::arch::asm;

    // One step of each round. The arguments are the names of the registers in the roles of
    // a, b, c and d, the offset of the message word in the block, the constant and the
    // rotation. `t` and `u` are scratch registers, `p` points at the block.
    macro_rules! f {
        ($a:literal $b:literal $c:literal $d:literal, $m:literal, $k:literal, $s:literal) => {
            concat!(
                "mov {t:e}, {", $c, ":e}\n",
                "add {", $a, ":e}, dword ptr [{p} + ", $m, "]\n",
                "xor {t:e}, {", $d, ":e}\n",
                "add {", $a, ":e}, ", $k, "\n",
                "and {t:e}, {", $b, ":e}\n",
                "xor {t:e}, {", $d, ":e}\n",
                "add {", $a, ":e}, {t:e}\n",
                "rol {", $a, ":e}, ", $s, "\n",
                "add {", $a, ":e}, {", $b, ":e}\n",
            )
        };
    }
    macro_rules! g {
        ($a:literal $b:literal $c:literal $d:literal, $m:literal, $k:literal, $s:literal) => {
            concat!(
                "mov {t:e}, {", $d, ":e}\n",
                "add {", $a, ":e}, dword ptr [{p} + ", $m, "]\n",
                "not {t:e}\n",
                "add {", $a, ":e}, ", $k, "\n",
                "and {t:e}, {", $c, ":e}\n",
                "mov {u:e}, {", $d, ":e}\n",
                "add {", $a, ":e}, {t:e}\n",
                "and {u:e}, {", $b, ":e}\n",
                "add {", $a, ":e}, {u:e}\n",
                "rol {", $a, ":e}, ", $s, "\n",
                "add {", $a, ":e}, {", $b, ":e}\n",
            )
        };
    }
    macro_rules! h {
        ($a:literal $b:literal $c:literal $d:literal, $m:literal, $k:literal, $s:literal) => {
            concat!(
                "mov {t:e}, {", $c, ":e}\n",
                "add {", $a, ":e}, dword ptr [{p} + ", $m, "]\n",
                "xor {t:e}, {", $d, ":e}\n",
                "add {", $a, ":e}, ", $k, "\n",
                "xor {t:e}, {", $b, ":e}\n",
                "add {", $a, ":e}, {t:e}\n",
                "rol {", $a, ":e}, ", $s, "\n",
                "add {", $a, ":e}, {", $b, ":e}\n",
            )
        };
    }
    macro_rules! i {
        ($a:literal $b:literal $c:literal $d:literal, $m:literal, $k:literal, $s:literal) => {
            concat!(
                "mov {t:e}, {", $d, ":e}\n",
                "add {", $a, ":e}, dword ptr [{p} + ", $m, "]\n",
                "not {t:e}\n",
                "add {", $a, ":e}, ", $k, "\n",
                "or {t:e}, {", $b, ":e}\n",
                "xor {t:e}, {", $c, ":e}\n",
                "add {", $a, ":e}, {t:e}\n",
                "rol {", $a, ":e}, ", $s, "\n",
                "add {", $a, ":e}, {", $b, ":e}\n",
            )
        };
    }

    // Four steps of one round: the four words take turns as `a`. Each step is given as the
    // offset of its message word and its constant.
    macro_rules! four {
        ($round:ident, [$s0:literal, $s1:literal, $s2:literal, $s3:literal],
         $m0:literal $k0:literal, $m1:literal $k1:literal, $m2:literal $k2:literal, $m3:literal $k3:literal) => {
            concat!(
                $round!("a" "b" "c" "d", $m0, $k0, $s0),
                $round!("d" "a" "b" "c", $m1, $k1, $s1),
                $round!("c" "d" "a" "b", $m2, $k2, $s2),
                $round!("b" "c" "d" "a", $m3, $k3, $s3),
            )
        };
    }

    // Eight steps as a function over the four words.
    macro_rules! group {
        ($name:ident, $first:expr, $second:expr) => {
            #[inline(always)]
            pub fn $name(words: &mut [u32; 4], block: &[u8; 64]) {
                let [mut a, mut b, mut c, mut d] = *words;
                // SAFETY: the instructions read message words at offsets 0 to 60 from `p`,
                // which points at 64 readable bytes, and otherwise touch only the registers
                // named here. They are in the x86-64 baseline and use no stack.
                unsafe {
                    asm!(
                        $first,
                        $second,
                        "/* {u} */",
                        p = in(reg) block.as_ptr(),
                        a = inout(reg) a,
                        b = inout(reg) b,
                        c = inout(reg) c,
                        d = inout(reg) d,
                        t = out(reg) _,
                        u = out(reg) _,
                        options(pure, readonly, nostack),
                    );
                }
                *words = [a, b, c, d];
            }
        };
    }

    // The sixteen fours of a block, for assembly that has the operands `a`, `b`, `c`, `d`, `p`,
    // `t` and `u` as above.
    macro_rules! quarter {
        (0) => { four!(f, [7, 12, 17, 22], 0 0xd76aa478, 4 0xe8c7b756, 8 0x242070db, 12 0xc1bdceee) };
        (1) => { four!(f, [7, 12, 17, 22], 16 0xf57c0faf, 20 0x4787c62a, 24 0xa8304613, 28 0xfd469501) };
        (2) => { four!(f, [7, 12, 17, 22], 32 0x698098d8, 36 0x8b44f7af, 40 0xffff5bb1, 44 0x895cd7be) };
        (3) => { four!(f, [7, 12, 17, 22], 48 0x6b901122, 52 0xfd987193, 56 0xa679438e, 60 0x49b40821) };
        (4) => { four!(g, [5, 9, 14, 20], 4 0xf61e2562, 24 0xc040b340, 44 0x265e5a51, 0 0xe9b6c7aa) };
        (5) => { four!(g, [5, 9, 14, 20], 20 0xd62f105d, 40 0x02441453, 60 0xd8a1e681, 16 0xe7d3fbc8) };
        (6) => { four!(g, [5, 9, 14, 20], 36 0x21e1cde6, 56 0xc33707d6, 12 0xf4d50d87, 32 0x455a14ed) };
        (7) => { four!(g, [5, 9, 14, 20], 52 0xa9e3e905, 8 0xfcefa3f8, 28 0x676f02d9, 48 0x8d2a4c8a) };
        (8) => { four!(h, [4, 11, 16, 23], 20 0xfffa3942, 32 0x8771f681, 44 0x6d9d6122, 56 0xfde5380c) };
        (9) => { four!(h, [4, 11, 16, 23], 4 0xa4beea44, 16 0x4bdecfa9, 28 0xf6bb4b60, 40 0xbebfbc70) };
        (10) => { four!(h, [4, 11, 16, 23], 52 0x289b7ec6, 0 0xeaa127fa, 12 0xd4ef3085, 24 0x04881d05) };
        (11) => { four!(h, [4, 11, 16, 23], 36 0xd9d4d039, 48 0xe6db99e5, 60 0x1fa27cf8, 8 0xc4ac5665) };
        (12) => { four!(i, [6, 10, 15, 21], 0 0xf4292244, 28 0x432aff97, 56 0xab9423a7, 20 0xfc93a039) };
        (13) => { four!(i, [6, 10, 15, 21], 48 0x655b59c3, 12 0x8f0ccc92, 40 0xffeff47d, 4 0x85845dd1) };
        (14) => { four!(i, [6, 10, 15, 21], 32 0x6fa87e4f, 60 0xfe2ce6e0, 24 0xa3014314, 52 0x4e0811a1) };
        (15) => { four!(i, [6, 10, 15, 21], 16 0xf7537e82, 44 0xbd3af235, 8 0x2ad7d2bb, 36 0xeb86d391) };
    }
    pub(crate) use {f, four, g, h, i, quarter};

    group!(group_0, quarter!(0), quarter!(1));
    group!(group_1, quarter!(2), quarter!(3));
    group!(group_2, quarter!(4), quarter!(5));
    group!(group_3, quarter!(6), quarter!(7));
    group!(group_4, quarter!(8), quarter!(9));
    group!(group_5, quarter!(10), quarter!(11));
    group!(group_6, quarter!(12), quarter!(13));
    group!(group_7, quarter!(14), quarter!(15));
}

/// The same eight groups for ARM's 64-bit processors, with as many instructions in the chain.
#[cfg(target_arch = "aarch64")]
pub(crate) mod arm {
    use std::arch::asm;

    // `$m` is there only to say whether there is a next step.
    macro_rules! sum {
        ($y:literal $m:literal) => { concat!("add {", $y, ":w}, {", $y, ":w}, {v:w}\n") };
    }
    // One step of each round, as in `x86`: the registers in the roles of a, b, c and d, and 32
    // less the rotation, as ARM rotates to the right. `$x` holds the step's message word and
    // constant, added up. Meanwhile the next step's, at offsets `$m` in the block
    // and `$k` in `K`, gets ready in `$y`: processors that
    // keep to the order of the code would wait for the loads otherwise.
    macro_rules! f {
        ($a:literal $b:literal $c:literal $d:literal, $s:literal, $x:literal, $y:literal $($m:literal $k:literal)?) => {
            concat!(
                "eor {t:w}, {", $c, ":w}, {", $d, ":w}\n", $("ldr {", $y, ":w}, [{p}, #", $m, "]\n",)?
                "and {t:w}, {t:w}, {", $b, ":w}\n", $("ldr {v:w}, [{k}, #", $k, "]\n",)?
                "eor {t:w}, {t:w}, {", $d, ":w}\n", "add {", $a, ":w}, {", $a, ":w}, {", $x, ":w}\n",
                "add {", $a, ":w}, {", $a, ":w}, {t:w}\n",
                "ror {", $a, ":w}, {", $a, ":w}, #", $s, "\n", $(sum!($y $m),)?
                "add {", $a, ":w}, {", $a, ":w}, {", $b, ":w}\n",
            )
        };
    }
    macro_rules! g {
        ($a:literal $b:literal $c:literal $d:literal, $s:literal, $x:literal, $y:literal $($m:literal $k:literal)?) => {
            concat!(
                "bic {t:w}, {", $c, ":w}, {", $d, ":w}\n", "add {", $a, ":w}, {", $a, ":w}, {", $x, ":w}\n",
                "and {", $x, ":w}, {", $b, ":w}, {", $d, ":w}\n", "add {", $a, ":w}, {", $a, ":w}, {t:w}\n",
                $("ldr {", $y, ":w}, [{p}, #", $m, "]\n",)? "add {", $a, ":w}, {", $a, ":w}, {", $x, ":w}\n",
                $("ldr {v:w}, [{k}, #", $k, "]\n",)? "ror {", $a, ":w}, {", $a, ":w}, #", $s, "\n",
                "add {", $a, ":w}, {", $a, ":w}, {", $b, ":w}\n", $(sum!($y $m),)?
            )
        };
    }
    macro_rules! h {
        ($a:literal $b:literal $c:literal $d:literal, $s:literal, $x:literal, $y:literal $($m:literal $k:literal)?) => {
            concat!(
                "eor {t:w}, {", $c, ":w}, {", $d, ":w}\n", $("ldr {", $y, ":w}, [{p}, #", $m, "]\n",)?
                "add {", $a, ":w}, {", $a, ":w}, {", $x, ":w}\n", "eor {t:w}, {t:w}, {", $b, ":w}\n",
                $("ldr {v:w}, [{k}, #", $k, "]\n",)? "add {", $a, ":w}, {", $a, ":w}, {t:w}\n",
                "ror {", $a, ":w}, {", $a, ":w}, #", $s, "\n",
                "add {", $a, ":w}, {", $a, ":w}, {", $b, ":w}\n", $(sum!($y $m),)?
            )
        };
    }
    macro_rules! i {
        ($a:literal $b:literal $c:literal $d:literal, $s:literal, $x:literal, $y:literal $($m:literal $k:literal)?) => {
            concat!(
                "orn {t:w}, {", $b, ":w}, {", $d, ":w}\n", $("ldr {", $y, ":w}, [{p}, #", $m, "]\n",)?
                "eor {t:w}, {t:w}, {", $c, ":w}\n", "add {", $a, ":w}, {", $a, ":w}, {", $x, ":w}\n",
                $("ldr {v:w}, [{k}, #", $k, "]\n",)? "add {", $a, ":w}, {", $a, ":w}, {t:w}\n",
                "ror {", $a, ":w}, {", $a, ":w}, #", $s, "\n",
                "add {", $a, ":w}, {", $a, ":w}, {", $b, ":w}\n", $(sum!($y $m),)?
            )
        };
    }
    // Eight steps of one round: the four words take turns as `a`.
    macro_rules! eight {
        ($round:ident, [$s0:literal, $s1:literal, $s2:literal, $s3:literal],
         $m0:literal $k0:literal, $m1:literal $k1:literal, $m2:literal $k2:literal, $m3:literal $k3:literal,
         $m4:literal $k4:literal, $m5:literal $k5:literal, $m6:literal $k6:literal, $m7:literal $k7:literal) => {
            concat!(
                "ldr {x:w}, [{p}, #", $m0, "]\n",
                "ldr {v:w}, [{k}, #", $k0, "]\n",
                "add {x:w}, {x:w}, {v:w}\n",
                $round!("a" "b" "c" "d", $s0, "x", "y" $m1 $k1),
                $round!("d" "a" "b" "c", $s1, "y", "x" $m2 $k2),
                $round!("c" "d" "a" "b", $s2, "x", "y" $m3 $k3),
                $round!("b" "c" "d" "a", $s3, "y", "x" $m4 $k4),
                $round!("a" "b" "c" "d", $s0, "x", "y" $m5 $k5),
                $round!("d" "a" "b" "c", $s1, "y", "x" $m6 $k6),
                $round!("c" "d" "a" "b", $s2, "x", "y" $m7 $k7),
                $round!("b" "c" "d" "a", $s3, "y", "x"),
            )
        };
    }
    macro_rules! group {
        ($name:ident, $steps:expr) => {
            #[inline(always)]
            pub fn $name(words: &mut [u32; 4], block: &[u8; 64]) {
                let [mut a, mut b, mut c, mut d] = *words;
                // SAFETY: the instructions read message words at offsets 0 to 60 from `p`,
                // which points at 64 readable bytes, and constants inside `K`, and otherwise
                // touch only the registers named here. They use no stack.
                unsafe {
                    asm!(
                        $steps,
                        p = in(reg) block.as_ptr(),
                        k = in(reg) super::K.as_ptr(),
                        a = inout(reg) a,
                        b = inout(reg) b,
                        c = inout(reg) c,
                        d = inout(reg) d,
                        t = out(reg) _,
                        v = out(reg) _,
                        x = out(reg) _,
                        y = out(reg) _,
                        options(pure, readonly, nostack, preserves_flags),
                    );
                }
                *words = [a, b, c, d];
            }
        };
    }

    // The offsets of each step's message word and constant.
    group!(group_0, eight!(f, [25, 20, 15, 10], 0 0, 4 4, 8 8, 12 12, 16 16, 20 20, 24 24, 28 28));
    group!(group_1, eight!(f, [25, 20, 15, 10], 32 32, 36 36, 40 40, 44 44, 48 48, 52 52, 56 56, 60 60));
    group!(group_2, eight!(g, [27, 23, 18, 12], 4 64, 24 68, 44 72, 0 76, 20 80, 40 84, 60 88, 16 92));
    group!(group_3, eight!(g, [27, 23, 18, 12], 36 96, 56 100, 12 104, 32 108, 52 112, 8 116, 28 120, 48 124));
    group!(group_4, eight!(h, [28, 21, 16, 9], 20 128, 32 132, 44 136, 56 140, 4 144, 16 148, 28 152, 40 156));
    group!(group_5, eight!(h, [28, 21, 16, 9], 52 160, 0 164, 12 168, 24 172, 36 176, 48 180, 60 184, 8 188));
    group!(group_6, eight!(i, [26, 22, 17, 11], 0 192, 28 196, 56 200, 20 204, 48 208, 12 212, 40 216, 4 220));
    group!(group_7, eight!(i, [26, 22, 17, 11], 32 224, 60 228, 24 232, 52 236, 16 240, 44 244, 8 248, 36 252));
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

    #[test]
    fn several_at_once_give_the_same_hashes() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * i >> 3) as u8).collect();
        for count in 1..=11 {
            let mut hashes = vec![Md5::new(); count];
            let mut at = 0;
            for len in [64, 0, 130, 1000] {
                let mut work: Vec<_> = hashes.iter_mut().enumerate().map(|(i, h)| (h, &data[at + i * 100..][..len + i])).collect();
                at += update_all(&mut work);
            }
            assert_eq!(at, 64 + 128 + 960);
            for (i, mut h) in hashes.into_iter().enumerate() {
                h.update(b"the end");
                assert_eq!(hex(h.finalize()), md5(&[&data[i * 100..][..at], b"the end"].concat()), "{i} of {count}");
            }
        }
    }

    /// The same blocks through the plain Rust and through whatever `transform` is here.
    #[test]
    fn the_portable_transform_agrees() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut one = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
        let mut other = one;
        for _ in 0..200 {
            let mut block = [0u8; 64];
            for b in block.iter_mut() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
            transform(&mut one, &block);
            transform_portable(&mut other, &block);
            assert_eq!(one, other);
        }
    }

    #[test]
    fn deferred_bytes_give_the_same_hash() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 13 + 5) as u8).collect();
        let whole = md5(&data);
        for before in [0, 1, 63, 64, 65, 100] {
            for len in [0, 1, 27, 63, 64, 65, 128, 300, 640] {
                // Dropped at once.
                let mut h = Md5::new();
                h.update(&data[..before]);
                drop(h.defer(&data[before..before + len]));
                h.update(&data[before + len..]);
                assert_eq!(hex(h.finalize()), whole, "{before} bytes, then {len} deferred");

                // Some blocks taken one at a time first, as a kernel would.
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                for taken in 0..3usize {
                    let mut h = Md5::new();
                    h.update(&data[..before]);
                    let mut deferred = h.defer(&data[before..before + len]);
                    let (blocks, mut state) = deferred.waiting();
                    let taken = taken.min(blocks.len());
                    for block in &blocks[..taken] {
                        let mut words = state;
                        groups::group_0(&mut words, block);
                        groups::group_1(&mut words, block);
                        groups::group_2(&mut words, block);
                        groups::group_3(&mut words, block);
                        groups::group_4(&mut words, block);
                        groups::group_5(&mut words, block);
                        groups::group_6(&mut words, block);
                        groups::group_7(&mut words, block);
                        for (state, word) in state.iter_mut().zip(words) {
                            *state = state.wrapping_add(word);
                        }
                    }
                    deferred.taken(taken, state);
                    drop(deferred);
                    h.update(&data[before + len..]);
                    assert_eq!(hex(h.finalize()), whole, "{before} bytes, then {len} deferred, {taken} blocks taken");
                }
            }
        }
    }
}
