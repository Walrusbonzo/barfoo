//! `vector::read` for the loops in assembly: puts eight blocks' numbers where those want them, and
//! their results where they belong.

use super::assembly::lanes::{place, run};
use super::vector::L;
use super::{Filter, HighReader, DOWN, ONE, UP};

/// How many bytes of each channel are decoded before they are put in their places.
const RUN: usize = 512;
/// Bytes from one lane's table to the next one's. At 1024 the fifth's would be where the CPU can't
/// tell it from the first's when it looks for a store that a load depends on.
pub(super) const STRIDE: usize = 1088;

/// What the loop works on.
#[repr(C, align(64))]
pub(super) struct Work {
    pub tables: [[i32; STRIDE / 4]; L],
    pub slots: [i32; L],
    pub left: [i32; L],
    pub coming: [i32; L],
    /// Where each block goes on, and the last place that has bytes, or zeros after them.
    pub next: [*const u8; L],
    pub end: [*const u8; L],
    /// `low`, `range`, `value`.
    pub coder: [[i32; L]; 3],
    /// By channel, each number of `Filter` at its `place`.
    pub filters: [[i32; 8 * L]; 2],
    pub down: [i32; L],
    /// From `down` to `up`.
    pub more: [i32; L],
    pub one: [i32; L],
    pub half: [i32; L],
    pub last: [i32; L],
    pub sign: [i32; L],
    pub four: [i32; L],
    /// The channels' bytes so far, for the loop that hasn't the registers.
    pub begun: [[i32; L]; 2],
    pub up: i32,
    /// The channels' bytes, a pair of eight after the other.
    pub bytes: [[u8; L]; 2 * RUN],
}

/// Decodes the first `len` bytes of each of `N` channels.
///
/// # Safety
/// As for `run`.
pub(super) unsafe fn read<const N: usize>(blocks: &mut [HighReader; L], outs: &mut [&mut [u8]; L], len: usize) {
    assert!(outs.iter().all(|o| o.len() >= len * N) && (N == 1 || N == 2));
    // The blocks' bytes, with zeros after each: they are read past their ends.
    let mut src = Vec::with_capacity(blocks.iter().map(|b| b.r.src.len() + 8).sum());
    let places = blocks.each_ref().map(|b| {
        let start = src.len();
        src.extend_from_slice(b.r.src);
        src.extend_from_slice(&[0; 8]);
        start
    });
    let mut w: Box<Work> = Box::new(std::mem::zeroed());
    (w.down, w.more, w.up) = ([DOWN; L], [UP - DOWN; L], UP);
    (w.one, w.half, w.last, w.sign, w.four) = ([ONE; L], [512; L], [255; L], [1; L], [4; L]);
    let mut crcs = [0u32; L];
    for (l, b) in blocks.iter().enumerate() {
        w.tables[l][..256].copy_from_slice(&b.table);
        w.end[l] = src.as_ptr().add(places[l] + b.r.src.len());
        w.next[l] = src.as_ptr().add(places[l] + b.r.at.min(b.r.src.len()));
        w.coming[l] = i32::from_be_bytes(w.next[l].cast::<[u8; 4]>().read());
        w.left[l] = 4;
        (w.coder[0][l], w.coder[1][l], w.coder[2][l]) = (b.r.low as i32, b.r.range as i32, b.r.value as i32);
        for (f, w) in b.filters.iter().zip(&mut w.filters) {
            for (i, v) in [f.f1, f.f2, f.f3, f.f4, f.f5, f.slope, f.factor, f.value].into_iter().enumerate() {
                w[place(i, l)] = v;
            }
        }
        crcs[l] = b.crc;
    }
    let mut done = 0;
    while done < len {
        let n = RUN.min(len - done);
        run::<N>(&mut w, n);
        for (l, (out, crc)) in outs.iter_mut().zip(&mut crcs).enumerate() {
            for (pair, out) in w.bytes[..2 * n].as_chunks::<2>().0.iter().zip(out[done * N..].as_chunks_mut::<N>().0) {
                for c in 0..N {
                    out[c] = pair[c][l];
                    *crc = crc.wrapping_mul(3).wrapping_add(pair[c][l] as u32);
                }
            }
        }
        done += n;
    }
    for (l, b) in blocks.iter_mut().enumerate() {
        b.table.copy_from_slice(&w.tables[l][..256]);
        b.r.at = w.next[l].offset_from(src.as_ptr()) as usize - places[l] + 4 - w.left[l] as usize;
        (b.r.low, b.r.range, b.r.value, b.crc) = (w.coder[0][l] as u32, w.coder[1][l] as u32, w.coder[2][l] as u32, crcs[l]);
        for (f, w) in b.filters.iter_mut().zip(&w.filters) {
            let [f1, f2, f3, f4, f5, slope, factor, value] = std::array::from_fn(|i| w[place(i, l)]);
            *f = Filter { f1, f2, f3, f4, f5, slope, factor, value };
        }
    }
}
