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
const MAX_CHANNELS: usize = 6;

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

impl Segments {
    /// The table in use by a channel at a bit position.
    fn table_at(&self, ch: usize, bit: usize) -> usize {
        let last = self.count[ch] - 1;
        let mut end = 0usize;
        for nr in 0..last {
            end += (self.resolution * 8 * self.length[ch][nr]) as usize;
            if bit < end {
                return self.table[ch][nr] as usize;
            }
        }
        self.table[ch][last] as usize
    }
}

pub struct DstDecoder {
    channels: usize,
    /// Bytes per channel per frame (4704 for DSD64).
    frame_len: usize,
    fseg: Segments,
    pseg: Segments,
    pred_order: Vec<usize>,
    coef: Vec<[i16; 128]>,
    ptable_len: Vec<usize>,
    p_one: Vec<[u32; AC_HISMAX]>,
    half_prob: Vec<bool>,
    lut: Vec<[[i16; 256]; 16]>,
}

impl DstDecoder {
    pub fn new(channels: usize, frame_len: usize) -> Self {
        assert!(channels <= MAX_CHANNELS, "DST: at most {MAX_CHANNELS} channels");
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

        // Arithmetic-coded data: the rest of the frame, read through a 64-bit reservoir.
        // Bits past the end of the frame read as zero.
        let base = b.pos;
        if base < data.len() * 8 && (data[base >> 3] >> (7 - (base & 7))) & 1 != 0 {
            bail!("DST: illegal arithmetic code");
        }
        let mut code = Code { data, byte: (base + 1) >> 3, buf: 0, avail: 0 };
        code.refill();
        code.buf <<= (base + 1) & 7;
        code.avail -= ((base + 1) & 7) as u32;

        // Per-filter lookup tables: 8 taps at a time, indexed by the last bits as a byte.
        // Each entry comes from one already filled in. Tables beyond the filter's order are
        // zero, so the prediction can always add all sixteen without testing the order.
        for f in 0..filters {
            let used = self.pred_order[f].div_ceil(8);
            for table in &mut self.lut[f][used..] {
                table.fill(0);
            }
            for t in 0..used {
                let c = &self.coef[f][t * 8..t * 8 + 8];
                let table = &mut self.lut[f][t];
                table[0] = -c.iter().map(|v| *v as i32).sum::<i32>() as i16;
                for i in 1..256usize {
                    table[i] = table[i & (i - 1)] + 2 * c[i.trailing_zeros() as usize];
                }
            }
        }

        // Arithmetic decoder (12-bit range, 8-bit probabilities).
        const PBITS: u32 = 8;
        const ABITS: u32 = 12;
        let mut a: u32 = (1 << ABITS) - 1;
        let mut c: u32 = code.take(ABITS);
        let mut ac = |p: u32| -> u32 {
            let ap = ((a >> PBITS) | ((a >> (PBITS - 1)) & 1)) * p;
            let h = a - ap;
            // Which side of the split the code falls on is close to random, so no branch.
            let zero = ((c >= h) as u32).wrapping_neg();
            c -= h & zero;
            a = (ap & zero) | (h & !zero);
            let bit = !zero & 1;
            // Renormalise in one step: `a` is never zero and stays below 1 << ABITS.
            let shift = a.leading_zeros() - (32 - ABITS);
            a <<= shift;
            c = (c << shift) | code.take(shift);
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

        // Filter history per channel: bit 0 is the newest bit; starts as the idle pattern.
        let mut status = [0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaau128; MAX_CHANNELS];
        let total_bits = self.frame_len * 8;
        let half_bits: Vec<usize> = (0..ch_count).map(|ch| self.pred_order[self.fseg.table[ch][0] as usize]).collect();

        // Every bit position where some channel changes filter, probability table or leaves
        // its half-probability lead-in. Between two of them nothing changes, so the tables are
        // looked up once per stretch instead of once per bit.
        let mut bounds = vec![0, total_bits];
        for seg in [&self.fseg, &self.pseg] {
            for ch in 0..ch_count {
                let mut at = 0usize;
                for nr in 0..seg.count[ch] - 1 {
                    at += (seg.resolution * 8 * seg.length[ch][nr]) as usize;
                    bounds.push(at);
                }
            }
        }
        bounds.extend(half_bits.iter().copied());
        bounds.retain(|b| *b <= total_bits);
        bounds.sort_unstable();
        bounds.dedup();

        struct Chan<'a> {
            lut: &'a [[i16; 256]; 16],
            p_one: &'a [u32; AC_HISMAX],
            /// Highest entry of `p_one` in use.
            p_max: usize,
            half: bool,
        }
        let mut chans: Vec<Chan> = Vec::with_capacity(ch_count);
        for w in bounds.windows(2) {
            let (start, end) = (w[0], w[1]);
            chans.clear();
            for ch in 0..ch_count {
                let f = self.fseg.table_at(ch, start);
                let pt = self.pseg.table_at(ch, start);
                chans.push(Chan {
                    lut: &self.lut[f],
                    p_one: &self.p_one[pt],
                    p_max: self.ptable_len[pt] - 1,
                    half: self.half_prob[ch] && start < half_bits[ch],
                });
            }
            for bit_nr in start..end {
                for (ch, (chan, st)) in chans.iter().zip(status.iter_mut()).enumerate() {
                    let mut predict = 0i16;
                    for (table, byte) in chan.lut.iter().zip(st.to_le_bytes()) {
                        predict = predict.wrapping_add(table[byte as usize]);
                    }
                    let residual = if chan.half {
                        ac(128)
                    } else {
                        let idx = ((predict as i32).unsigned_abs() >> AC_QSTEP) as usize;
                        ac(chan.p_one[idx.min(chan.p_max) & (AC_HISMAX - 1)])
                    };
                    let bit = (((predict as u16) >> 15) as u32 ^ residual) & 1;
                    *st = (*st << 1) | bit as u128;
                    if bit_nr & 7 == 7 {
                        // The eight newest bits are a finished output byte, oldest bit first.
                        out[(bit_nr >> 3) * ch_count + ch] = *st as u8;
                    }
                }
            }
        }
        Ok(())
    }
}

/// The arithmetic code as a stream of bits.
struct Code<'a> {
    data: &'a [u8],
    byte: usize,
    /// Unread bits, the next one at the top.
    buf: u64,
    avail: u32,
}

impl Code<'_> {
    fn refill(&mut self) {
        while self.avail <= 56 {
            let v = self.data.get(self.byte).copied().unwrap_or(0);
            self.byte += 1;
            self.buf |= (v as u64) << (56 - self.avail);
            self.avail += 8;
        }
    }

    /// The next `n` bits (0 to 32).
    #[inline(always)]
    fn take(&mut self, n: u32) -> u32 {
        if self.avail < n {
            self.refill();
        }
        let v = ((self.buf >> 1) >> (63 - n)) as u32;
        self.buf <<= n;
        self.avail -= n;
        v
    }
}
