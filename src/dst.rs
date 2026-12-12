//! DST (Direct Stream Transfer) decoder: lossless decompression of a DST frame back to the
//! original DSD bits. Ported from libdstdec (ISO/IEC 14496-3 Subpart 10 reference structure).
//! Output is one frame of DSD, bytes interleaved by channel, most significant bit first.

use anyhow::{bail, Result};

const SIZE_CODEDPREDORDER: u32 = 7;
const SIZE_PREDCOEF: u32 = 9;
const AC_BITS: u32 = 8;
const AC_HISBITS: u32 = 6;
const AC_HISMAX: usize = 1 << AC_HISBITS;
const AC_QSTEP: u32 = SIZE_PREDCOEF - AC_HISBITS;
const SIZE_RICEMETHOD: u32 = 2;
const SIZE_RICEM: u32 = 3;
const MAXNROF_FSEGS: usize = 4;
const MAXNROF_PSEGS: usize = 8;
const MIN_FSEG_LEN: u32 = 1024;
const MIN_PSEG_LEN: u32 = 32;
const MAX_SEGS: usize = 8;

/// Prediction of coefficients / table entries from earlier ones, per Rice method.
const F_PRED: [&[i32]; 3] = [&[-8], &[-16, 8], &[-9, -5, 6]];
const P_PRED: [&[i32]; 3] = [&[-8], &[-16, 8], &[-24, 24, -8]];

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    overrun: bool,
}

impl Bits<'_> {
    fn bit(&mut self) -> u32 {
        if self.pos >= self.data.len() * 8 {
            self.overrun = true;
            return 0;
        }
        let v = (self.data[self.pos >> 3] >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        v as u32
    }
    fn uint(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, _| (v << 1) | self.bit())
    }
    fn sint(&mut self, n: u32) -> i32 {
        let v = self.uint(n) as i32;
        if v >= 1 << (n - 1) { v - (1 << n) } else { v }
    }
    fn rice(&mut self, m: u32) -> i32 {
        let mut run = 0;
        while self.bit() == 0 {
            run += 1;
            if self.overrun {
                return 0;
            }
        }
        let nr = (run << m) + self.uint(m) as i32;
        if nr != 0 && self.bit() == 1 { -nr } else { nr }
    }
}

fn log2_round_up(x: u32) -> u32 {
    let mut y = 0;
    while x >= (1u32 << y) {
        y += 1;
    }
    y
}

#[derive(Clone, Default)]
struct Segments {
    resolution: u32,
    length: Vec<[u32; MAX_SEGS]>,
    count: Vec<usize>,
    table: Vec<[u32; MAX_SEGS]>,
}

pub struct DstDecoder {
    channels: usize,
    /// Bytes per channel per frame (4704 for DSD64).
    frame_len: usize,
    fseg: Segments,
    pseg: Segments,
    filter4bit: Vec<Vec<u8>>,
    ptable4bit: Vec<Vec<u8>>,
    pred_order: Vec<usize>,
    coef: Vec<[i16; 128]>,
    ptable_len: Vec<usize>,
    p_one: Vec<[u32; AC_HISMAX]>,
    half_prob: Vec<bool>,
    lut: Vec<[[i16; 256]; 16]>,
}

impl DstDecoder {
    pub fn new(channels: usize, frame_len: usize) -> Self {
        let seg = Segments {
            resolution: 1,
            length: vec![[0; MAX_SEGS]; channels],
            count: vec![1; channels],
            table: vec![[0; MAX_SEGS]; channels],
        };
        DstDecoder {
            channels,
            frame_len,
            fseg: seg.clone(),
            pseg: seg,
            filter4bit: vec![vec![0; frame_len * 8]; channels],
            ptable4bit: vec![vec![0; frame_len * 8]; channels],
            pred_order: vec![0; 2 * channels],
            coef: vec![[0; 128]; 2 * channels],
            ptable_len: vec![0; 2 * channels],
            p_one: vec![[0; AC_HISMAX]; 2 * channels],
            half_prob: vec![false; channels],
            lut: vec![[[0; 256]; 16]; 2 * channels],
        }
    }

    pub fn frame_bytes(&self) -> usize {
        self.frame_len * self.channels
    }

    fn read_segmentation(&self, b: &mut Bits, max_segs: usize, min_len: u32, seg: &mut Segments) -> Result<()> {
        let frame = self.frame_len as u32;
        let limit = frame - min_len / 8;
        let mut resolution_read = false;
        let mut read_one = |b: &mut Bits, seg: &mut Segments, ch: usize, nr: usize, defined: &mut u32, max_size: &mut u32| -> Result<()> {
            if !resolution_read {
                seg.resolution = b.uint(log2_round_up(limit));
                if seg.resolution == 0 || seg.resolution > limit {
                    bail!("DST: invalid segment resolution");
                }
                resolution_read = true;
            }
            let len = b.uint(log2_round_up(*max_size / seg.resolution));
            let bits = seg.resolution * 8 * len;
            if bits < min_len || bits > frame * 8 - *defined - min_len {
                bail!("DST: invalid segment length");
            }
            seg.length[ch][nr] = len;
            *defined += bits;
            *max_size -= seg.resolution * len;
            Ok(())
        };
        let same = b.bit() == 1;
        if same {
            let (mut nr, mut defined, mut max_size) = (0usize, 0u32, limit);
            while b.bit() == 0 {
                if nr >= max_segs || b.overrun {
                    bail!("DST: too many segments");
                }
                read_one(b, seg, 0, nr, &mut defined, &mut max_size)?;
                nr += 1;
            }
            seg.count[0] = nr + 1;
            seg.length[0][nr] = 0;
            for ch in 1..self.channels {
                seg.count[ch] = seg.count[0];
                seg.length[ch] = seg.length[0];
            }
        } else {
            let (mut ch, mut nr, mut defined, mut max_size) = (0usize, 0usize, 0u32, limit);
            while ch < self.channels {
                if nr >= max_segs || b.overrun {
                    bail!("DST: too many segments");
                }
                if b.bit() == 0 {
                    read_one(b, seg, ch, nr, &mut defined, &mut max_size)?;
                    nr += 1;
                } else {
                    seg.count[ch] = nr + 1;
                    seg.length[ch][nr] = 0;
                    nr = 0;
                    defined = 0;
                    max_size = limit;
                    ch += 1;
                }
            }
        }
        if !resolution_read {
            seg.resolution = 1;
        }
        Ok(())
    }

    /// Which table each segment uses; returns the number of tables.
    fn read_mapping(&self, b: &mut Bits, seg: &mut Segments, max_tables: usize) -> Result<usize> {
        let mut count = 1u32;
        seg.table[0][0] = 0;
        let element = |b: &mut Bits, count: &mut u32| -> Result<u32> {
            let v = b.uint(log2_round_up(*count));
            if v == *count {
                *count += 1;
            } else if v > *count {
                bail!("DST: invalid table number for segment");
            }
            Ok(v)
        };
        if b.bit() == 1 {
            for nr in 1..seg.count[0] {
                seg.table[0][nr] = element(b, &mut count)?;
            }
            for ch in 1..self.channels {
                if seg.count[ch] != seg.count[0] {
                    bail!("DST: mapping cannot be shared across channels");
                }
                seg.table[ch] = seg.table[0];
            }
        } else {
            for ch in 0..self.channels {
                for nr in 0..seg.count[ch] {
                    if ch != 0 || nr != 0 {
                        seg.table[ch][nr] = element(b, &mut count)?;
                    }
                }
            }
        }
        if count as usize > max_tables {
            bail!("DST: too many tables");
        }
        Ok(count as usize)
    }

    fn fill_table4bit(seg: &Segments, out: &mut [Vec<u8>]) {
        for (ch, bits) in out.iter_mut().enumerate() {
            let mut start = 0usize;
            let last = seg.count[ch] - 1;
            for nr in 0..last {
                let end = (start + (seg.resolution * 8 * seg.length[ch][nr]) as usize).min(bits.len());
                bits[start..end].fill(seg.table[ch][nr] as u8);
                start = end;
            }
            bits[start..].fill(seg.table[ch][last] as u8);
        }
    }

    /// Decode one DST frame into `out` (`frame_bytes()` long).
    pub fn decode(&mut self, data: &[u8], out: &mut [u8]) -> Result<()> {
        let total = self.frame_bytes();
        if out.len() < total {
            bail!("DST: output buffer too small");
        }
        let mut b = Bits { data, pos: 0, overrun: false };
        if b.bit() == 0 {
            // Frame stored as plain DSD.
            if b.uint(7) != 0 {
                bail!("DST: illegal stuffing in frame");
            }
            if data.len() < 1 + total {
                bail!("DST: short plain-DSD frame");
            }
            out[..total].copy_from_slice(&data[1..1 + total]);
            return Ok(());
        }
        let ch_count = self.channels;
        let max_tables = 2 * ch_count;

        // Segmentation
        let same_seg = b.bit() == 1;
        let mut fseg = std::mem::take(&mut self.fseg);
        let mut pseg = std::mem::take(&mut self.pseg);
        let parsed = (|| -> Result<(usize, usize)> {
            self.read_segmentation(&mut b, MAXNROF_FSEGS, MIN_FSEG_LEN, &mut fseg)?;
            if same_seg {
                pseg.resolution = fseg.resolution;
                pseg.count.clone_from(&fseg.count);
                pseg.length.clone_from(&fseg.length);
                if pseg.count.iter().any(|c| *c > MAXNROF_PSEGS) {
                    bail!("DST: too many segments");
                }
            } else {
                self.read_segmentation(&mut b, MAXNROF_PSEGS, MIN_PSEG_LEN, &mut pseg)?;
            }
            // Mapping
            let same_map = b.bit() == 1;
            let filters = self.read_mapping(&mut b, &mut fseg, max_tables)?;
            let ptables = if same_map {
                if pseg.count != fseg.count {
                    bail!("DST: filter and ptable segment counts differ");
                }
                pseg.table.clone_from(&fseg.table);
                filters
            } else {
                self.read_mapping(&mut b, &mut pseg, max_tables)?
            };
            Ok((filters, ptables))
        })();
        self.fseg = fseg;
        self.pseg = pseg;
        let (filters, ptables) = parsed?;
        for ch in 0..ch_count {
            self.half_prob[ch] = b.bit() == 1;
        }

        // Filter coefficient sets
        for f in 0..filters {
            let order = b.uint(SIZE_CODEDPREDORDER) as usize + 1;
            self.pred_order[f] = order;
            let c = &mut self.coef[f];
            if b.bit() == 0 {
                for v in c.iter_mut().take(order) {
                    *v = b.sint(SIZE_PREDCOEF) as i16;
                }
            } else {
                let pred = *F_PRED.get(b.uint(SIZE_RICEMETHOD) as usize).ok_or_else(|| anyhow::anyhow!("DST: bad filter method"))?;
                if pred.len() >= order {
                    bail!("DST: invalid coefficient coding method");
                }
                for v in c.iter_mut().take(pred.len()) {
                    *v = b.sint(SIZE_PREDCOEF) as i16;
                }
                let m = b.uint(SIZE_RICEM);
                for i in pred.len()..order {
                    let x: i32 = pred.iter().enumerate().map(|(t, p)| p * c[i - t - 1] as i32).sum();
                    let v = if x >= 0 { b.rice(m) - (x + 4) / 8 } else { b.rice(m) + (-x + 3) / 8 };
                    if !(-(1 << (SIZE_PREDCOEF - 1))..(1 << (SIZE_PREDCOEF - 1))).contains(&v) {
                        bail!("DST: filter coefficient out of range");
                    }
                    c[i] = v as i16;
                }
            }
            c[order..].fill(0);
        }

        // Probability tables
        for p in 0..ptables {
            let len = b.uint(AC_HISBITS) as usize + 1;
            self.ptable_len[p] = len;
            let t = &mut self.p_one[p];
            if len == 1 {
                t[0] = 128;
            } else if b.bit() == 0 {
                for v in t.iter_mut().take(len) {
                    *v = b.uint(AC_BITS - 1) + 1;
                }
            } else {
                let pred = *P_PRED.get(b.uint(SIZE_RICEMETHOD) as usize).ok_or_else(|| anyhow::anyhow!("DST: bad ptable method"))?;
                if pred.len() >= len {
                    bail!("DST: invalid ptable coding method");
                }
                for v in t.iter_mut().take(pred.len()) {
                    *v = b.uint(AC_BITS - 1) + 1;
                }
                let m = b.uint(SIZE_RICEM);
                for i in pred.len()..len {
                    let x: i32 = pred.iter().enumerate().map(|(k, p)| p * t[i - k - 1] as i32).sum();
                    let v = if x >= 0 { b.rice(m) - (x + 4) / 8 } else { b.rice(m) + (-x + 3) / 8 };
                    if !(1..=(1 << (AC_BITS - 1))).contains(&v) {
                        bail!("DST: ptable entry out of range");
                    }
                    t[i] = v as u32;
                }
            }
        }
        if b.overrun {
            bail!("DST: frame header runs past its end");
        }

        // Arithmetic-coded data: the rest of the frame.
        let base = b.pos;
        let code_len = data.len() * 8 - base;
        let code_bit = |i: usize| -> u32 { ((data[(base + i) >> 3] >> (7 - ((base + i) & 7))) & 1) as u32 };
        if code_len > 0 && code_bit(0) != 0 {
            bail!("DST: illegal arithmetic code");
        }

        Self::fill_table4bit(&self.fseg, &mut self.filter4bit);
        Self::fill_table4bit(&self.pseg, &mut self.ptable4bit);

        // Per-filter lookup tables: 8 taps at a time, indexed by the last bits as a byte.
        let mut used_tables = 0;
        for f in 0..filters {
            let order = self.pred_order[f];
            used_tables = used_tables.max(order.div_ceil(8));
            for t in 0..16 {
                let k = order.saturating_sub(t * 8).min(8);
                let c = &self.coef[f][t * 8..t * 8 + 8];
                for (i, slot) in self.lut[f][t].iter_mut().enumerate() {
                    let mut v = 0i32;
                    for (j, cj) in c.iter().enumerate().take(k) {
                        v += (((i >> j) & 1) as i32 * 2 - 1) * *cj as i32;
                    }
                    *slot = v as i16;
                }
            }
        }

        // Arithmetic decoder (12-bit range, 8-bit probabilities).
        const PBITS: u32 = 8;
        const ABITS: usize = 12;
        const HALF: u32 = 1 << (ABITS - 1);
        let mut a: u32 = (1 << ABITS) - 1;
        let mut c: u32 = 0;
        let mut ptr = 1usize;
        while ptr <= ABITS {
            c <<= 1;
            if ptr < code_len {
                c |= code_bit(ptr);
            }
            ptr += 1;
        }
        let mut ac = |p: u32| -> u32 {
            let ap = ((a >> PBITS) | ((a >> (PBITS - 1)) & 1)) * p;
            let h = a - ap;
            let bit = if c >= h {
                c -= h;
                a = ap;
                0
            } else {
                a = h;
                1
            };
            while a < HALF {
                a <<= 1;
                c <<= 1;
                if ptr < code_len {
                    c |= code_bit(ptr);
                }
                ptr += 1;
            }
            bit
        };
        const REVERSE7: [u8; 128] = [
            1, 65, 33, 97, 17, 81, 49, 113, 9, 73, 41, 105, 25, 89, 57, 121, 5, 69, 37, 101, 21, 85, 53, 117, 13, 77, 45, 109,
            29, 93, 61, 125, 3, 67, 35, 99, 19, 83, 51, 115, 11, 75, 43, 107, 27, 91, 59, 123, 7, 71, 39, 103, 23, 87, 55, 119,
            15, 79, 47, 111, 31, 95, 63, 127, 2, 66, 34, 98, 18, 82, 50, 114, 10, 74, 42, 106, 26, 90, 58, 122, 6, 70, 38, 102,
            22, 86, 54, 118, 14, 78, 46, 110, 30, 94, 62, 126, 4, 68, 36, 100, 20, 84, 52, 116, 12, 76, 44, 108, 28, 92, 60,
            124, 8, 72, 40, 104, 24, 88, 56, 120, 16, 80, 48, 112, 32, 96, 64, 128,
        ];
        ac(REVERSE7[((self.coef[0][0] as i32 + (1 << SIZE_PREDCOEF)) & 127) as usize] as u32);

        out[..total].fill(0);
        // Filter history per channel: bit 0 is the newest bit; starts as the idle pattern.
        let mut status = vec![0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaau128; ch_count];
        let half_bits: Vec<usize> = (0..ch_count).map(|ch| self.pred_order[self.fseg.table[ch][0] as usize]).collect();
        for bit_nr in 0..self.frame_len * 8 {
            let byte = (bit_nr >> 3) * ch_count;
            let shift = 7 - (bit_nr & 7);
            for ch in 0..ch_count {
                let lut = &self.lut[self.filter4bit[ch][bit_nr] as usize];
                let st = status[ch];
                let mut predict = 0i16;
                for (t, table) in lut.iter().enumerate().take(used_tables) {
                    predict = predict.wrapping_add(table[((st >> (8 * t)) & 0xff) as usize]);
                }
                let residual = if self.half_prob[ch] && bit_nr < half_bits[ch] {
                    ac(128)
                } else {
                    let pt = self.ptable4bit[ch][bit_nr] as usize;
                    let idx = ((predict as i32).unsigned_abs() >> AC_QSTEP).min(self.ptable_len[pt] as u32 - 1) as usize;
                    ac(self.p_one[pt][idx])
                };
                let bit = (((predict as u16) >> 15) as u32 ^ residual) & 1;
                out[byte + ch] |= (bit as u8) << shift;
                status[ch] = (st << 1) | bit as u128;
            }
        }
        Ok(())
    }
}
