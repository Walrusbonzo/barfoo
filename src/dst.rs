//! DST (Direct Stream Transfer) decoder: lossless decompression of a DST frame back to the
//! original DSD bits. A Rust port of libdstdec, the DST decoder derived from the ISO/IEC
//! 14496-3 Subpart 10 reference decoder, as distributed with sacd-ripper and foo_input_sacd
//! (Maxim V. Anisiutkin). The bit stream handling, filters and probability tables follow it;
//! the vectorised prediction and the AVX2 build are barfoo's own. See Credits in README.md.
//! Output is one frame of DSD, bytes interleaved by channel, most significant bit first.
//!
//! Every bit of every channel is predicted from the 128 bits before it by a filter, and an
//! arithmetic decoder says whether the prediction was right. Nearly all the time goes on
//! that, in `stretch`. The prediction is split in two: the sixteen newest bits go through
//! lookup tables, and the 112 before them are multiplied with the filter's coefficients as
//! vectors, a few bits ahead of the decoder. There are two builds of it, chosen when the
//! program runs: one with AVX2 for x86 CPUs that have it, and one that asks nothing of the
//! CPU, which is also what other architectures get. `dstbench` in main.rs times them.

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

/// Longest prediction filter: it reaches this many bits back.
const LAGS: usize = 128;
/// The newest bits of a channel are predicted from lookup tables, a byte at a time.
const NEAR: usize = 16;
/// The bits before those are predicted by multiplying them with the coefficients directly.
const FAR: usize = LAGS - NEAR;
/// How many bits a channel's sample buffer takes before its contents are moved back down.
const WINDOW: usize = 512;
/// The far parts of the predictions are worked out this many bits at a time,
const GROUP: usize = 4;
/// and this many bits ahead of the bit being decoded. A far part reads bits from `NEAR` back,
/// so one worked out this far ahead reads only bits decoded more than a `GROUP` ago, which
/// are in the sample buffer by then.
const AHEAD: usize = 8;
/// A channel's far parts wait in a ring this long, indexed by bit number.
const RING: usize = 16;

/// The four newest bits of a channel as samples, the oldest first.
static SAMPLES: [[i16; GROUP]; 16] = {
    let mut table = [[0; GROUP]; 16];
    let mut bits = 0;
    while bits < 16 {
        let mut i = 0;
        while i < GROUP {
            table[bits][i] = if (bits >> (GROUP - 1 - i)) & 1 != 0 { 1 } else { -1 };
            i += 1;
        }
        bits += 1;
    }
    table
};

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
    /// Per filter, what the arithmetic decoder's bit loop reads: see `Chan`.
    near: Vec<[[i16; 256]; 2]>,
    far: Vec<[i16; FAR]>,
    /// Per probability table, likewise.
    p_code: Vec<[u64; AC_HISMAX]>,
    hist: Box<History>,
    /// Filters used by the last frame decoded (0 after a plain-DSD frame).
    filters: usize,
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
            near: vec![[[0; 256]; 2]; 2 * channels],
            far: vec![[0; FAR]; 2 * channels],
            p_code: vec![[0; AC_HISMAX]; 2 * channels],
            hist: Box::new(History { samples: [[0; LAGS + WINDOW]; MAX_CHANNELS], near: [0; MAX_CHANNELS], at: 0 }),
            filters: 0,
        }
    }

    pub fn frame_bytes(&self) -> usize {
        self.frame_len * self.channels
    }

    /// Which build of the bit loop `decode` uses on this CPU (for `dstbench`).
    pub fn tier() -> String {
        format!("{:?}", Tier::best()).to_lowercase()
    }

    /// Prediction orders of the filters the last frame used (for `dstbench`).
    pub fn last_orders(&self) -> &[usize] {
        &self.pred_order[..self.filters]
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
            // The list can end after `max_segs` lengths, and the segment that runs on from the
            // last of them makes one more than `max_segs`, as in the reference decoder. The
            // arrays hold `MAX_SEGS` segments.
            if nr >= MAX_SEGS {
                bail!("DST: too many segments");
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
        self.decode_with(data, out, Tier::best())
    }

    /// `tier`: which copy of the bit loop to use. The CPU must be able to run it.
    fn decode_with(&mut self, data: &[u8], out: &mut [u8], tier: Tier) -> Result<()> {
        let total = self.frame_bytes();
        if out.len() < total {
            bail!("DST: output buffer too small");
        }
        let mut b = Bits { data, pos: 0, overrun: false };
        self.filters = 0;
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
        self.filters = filters;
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

        // Arithmetic-coded data: the rest of the frame. Bits past its end read as zero.
        let base = b.pos;
        if base < data.len() * 8 && (data[base >> 3] >> (7 - (base & 7))) & 1 != 0 {
            bail!("DST: illegal arithmetic code");
        }
        let mut ac = Ac { a: ((1 << ABITS) - 1) << AC_TOP, v: 0, valid: 0, data, byte: (base + 1) >> 3 };
        ac.refill();
        ac.v <<= (base + 1) & 7;
        ac.valid -= ((base + 1) & 7) as u32;

        // What the bit loop reads for each filter. The newest sixteen bits go through two
        // lookup tables, eight coefficients each, indexed by those bits as a byte; each entry
        // comes from one already filled in. The older bits are multiplied out, so the rest
        // of the coefficients are kept as they are, oldest first. Coefficients past the
        // filter's order are zero.
        for f in 0..filters {
            let coef = &self.coef[f];
            for (t, table) in self.near[f].iter_mut().enumerate() {
                let c = &coef[t * 8..t * 8 + 8];
                table[0] = -c.iter().map(|v| *v as i32).sum::<i32>() as i16;
                for i in 1..256usize {
                    table[i] = table[i & (i - 1)] + 2 * c[i.trailing_zeros() as usize];
                }
            }
            for (m, v) in self.far[f].iter_mut().enumerate() {
                *v = coef[LAGS - 1 - m];
            }
        }
        // And for each probability table: the probabilities placed where the decoder's
        // arithmetic wants them. Entries past the table's length repeat its last one, which is
        // what an index capped at the length would read.
        for p in 0..ptables {
            let last = self.ptable_len[p] - 1;
            for (i, v) in self.p_code[p].iter_mut().enumerate() {
                *v = (self.p_one[p][i.min(last)] as u64) << AC_TOP;
            }
        }

        const REVERSE7: [u8; 128] = [
            1, 65, 33, 97, 17, 81, 49, 113, 9, 73, 41, 105, 25, 89, 57, 121, 5, 69, 37, 101, 21, 85, 53, 117, 13, 77, 45, 109,
            29, 93, 61, 125, 3, 67, 35, 99, 19, 83, 51, 115, 11, 75, 43, 107, 27, 91, 59, 123, 7, 71, 39, 103, 23, 87, 55, 119,
            15, 79, 47, 111, 31, 95, 63, 127, 2, 66, 34, 98, 18, 82, 50, 114, 10, 74, 42, 106, 26, 90, 58, 122, 6, 70, 38, 102,
            22, 86, 54, 118, 14, 78, 46, 110, 30, 94, 62, 126, 4, 68, 36, 100, 20, 84, 52, 116, 12, 76, 44, 108, 28, 92, 60,
            124, 8, 72, 40, 104, 24, 88, 56, 120, 16, 80, 48, 112, 32, 96, 64, 128,
        ];
        ac.bit((REVERSE7[((self.coef[0][0] as i32 + (1 << SIZE_PREDCOEF)) & 127) as usize] as u64) << AC_TOP);

        // Every channel's history starts as the idle pattern: 0, 1, 0, 1... back from the
        // newest bit.
        let hist = &mut *self.hist;
        hist.at = 0;
        hist.near = [0xaaaa; MAX_CHANNELS];
        for samples in &mut hist.samples[..ch_count] {
            for (m, v) in samples[..LAGS].iter_mut().enumerate() {
                *v = if m % 2 == 0 { 1 } else { -1 };
            }
        }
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

        /// A channel in its half-probability lead-in: every bit is coded with probability 128.
        static HALF: [u64; AC_HISMAX] = [128 << AC_TOP; AC_HISMAX];
        let out = &mut out[..total];
        let mut chans = [Chan { near: &self.near[0], far: &self.far[0], far_used: false, p: &HALF }; MAX_CHANNELS];
        for w in bounds.windows(2) {
            let (start, end) = (w[0], w[1]);
            for (ch, chan) in chans.iter_mut().enumerate().take(ch_count) {
                let f = self.fseg.table_at(ch, start);
                let pt = self.pseg.table_at(ch, start);
                let half = self.half_prob[ch] && start < half_bits[ch];
                *chan = Chan {
                    near: &self.near[f],
                    far: &self.far[f],
                    far_used: self.pred_order[f] > NEAR,
                    p: if half { &HALF } else { &self.p_code[pt] },
                };
            }
            // One copy of the loop per channel count.
            macro_rules! go {
                ($($n:literal)*) => {
                    match ch_count {
                        $($n => {
                            let c: &[Chan; $n] = chans[..$n].try_into().unwrap();
                            ac = match tier {
                                // Safety: the tier says the CPU has the features this is built for.
                                #[cfg(target_arch = "x86_64")]
                                Tier::Avx2 => unsafe { stretch_avx2::<$n>(ac, c, hist, out, start, end) },
                                _ => stretch::<$n, PLAIN>(ac, c, hist, out, start, end),
                            };
                        })*
                        _ => unreachable!(),
                    }
                };
            }
            go!(1 2 3 4 5 6);
        }
        Ok(())
    }
}

/// Arithmetic decoder range width. Probabilities are 8 bits.
const ABITS: u32 = 12;
/// The decoder keeps its 12-bit numbers at the top of 64-bit words: shifted up by this much.
const AC_TOP: u32 = 64 - ABITS;

/// The bits each channel has decoded so far in this frame, as the bit loop wants them.
struct History {
    /// Every bit as +1 or -1, oldest first. At step `at` of the window, `samples[at..]`
    /// starts with the bit `LAGS` back and the bit about to be decoded goes in
    /// `samples[at + LAGS]`. After `WINDOW` steps the last `LAGS` are moved to the start.
    samples: [[i16; LAGS + WINDOW]; MAX_CHANNELS],
    /// The newest bits as bits, bit 0 the newest.
    near: [u32; MAX_CHANNELS],
    at: usize,
}

/// What one channel decodes with over a stretch of bits.
#[derive(Clone, Copy)]
struct Chan<'a> {
    /// The filter's first sixteen coefficients as two lookup tables: table `k` is indexed
    /// by byte `k` of the newest bits.
    near: &'a [[i16; 256]; 2],
    /// The filter's other coefficients, the one for the oldest bit first.
    far: &'a [i16; FAR],
    /// Whether any of `far` is not zero.
    far_used: bool,
    /// Probability of a prediction this far from zero being wrong, shifted up by `AC_TOP`.
    p: &'a [u64; AC_HISMAX],
}

/// The arithmetic decoder and the code it reads. Passed and returned by value so that the
/// bit loop keeps all of it in registers.
#[derive(Clone, Copy)]
struct Ac<'a> {
    /// Width of the current interval, shifted up by `AC_TOP`. Its top bit is always set.
    a: u64,
    /// The code from the current position on: the twelve bits being compared at the top,
    /// those that follow below them.
    v: u64,
    /// How many bits at the top of `v` are real; the rest are zero.
    valid: u32,
    data: &'a [u8],
    byte: usize,
}

impl Ac<'_> {
    /// Keep more than 32 real bits in `v`.
    #[inline(always)]
    fn refill(&mut self) {
        if self.valid <= 32 {
            // Nothing here may call out of the bit loop, or the loop's state could not all
            // stay in registers: so no panics and no functions.
            let word = match self.data.get(self.byte..).and_then(|d| d.first_chunk::<4>()) {
                Some(w) => u32::from_be_bytes(*w),
                // The end of the code: zeros stand in for the bytes past it.
                None => {
                    let mut word = 0;
                    for i in 0..4 {
                        word = (word << 8) | self.data.get(self.byte.wrapping_add(i)).copied().unwrap_or(0) as u32;
                    }
                    word
                }
            };
            self.v |= (word as u64) << (32 - self.valid);
            self.byte += 4;
            self.valid += 32;
        }
    }

    /// Decode one bit; `p` is the probability out of 256 that it is 1, shifted up by
    /// `AC_TOP`. Returns the bit.
    #[inline(always)]
    fn bit(&mut self, p: u64) -> u32 {
        self.refill();
        let a = self.a;
        // The interval splits at its top four bits (rounded up by the fifth) times `p`.
        let ap = ((a >> 60) | ((a >> 59) & 1)) * p;
        let h = a - ap;
        // The bit is 1 when the code falls below the split. Which side it falls on is close
        // to random, so no branch: one subtraction both compares and gives the code's new
        // value for a 0.
        let (below, one) = self.v.overflowing_sub(h);
        let a = if one { h } else { ap };
        self.v = if one { self.v } else { below };
        // Renormalise in one step: `a` is never zero, and shifting `v` brings the next bits
        // of the code up with it.
        let shift = a.leading_zeros();
        self.a = a << shift;
        self.v <<= shift;
        self.valid -= shift;
        one as u32
    }
}

/// The far parts of `GROUP` predictions in a row. `bits[k..]` starts with the bits that
/// prediction `k` multiplies with `coef`.
///
/// This is the form for any CPU. The sums are kept in sixteen bits, which they fit (at most
/// `FAR` coefficients of nine bits each), because that is what compilers turn into the
/// plainest vector code: one multiply and one add for each eight or sixteen coefficients.
#[inline(always)]
fn far_plain(bits: &[i16; GROUP + FAR - 1], coef: &[i16; FAR], out: &mut [i32; GROUP]) {
    const { assert!(FAR * 256 <= i16::MAX as usize) };
    for (k, out) in out.iter_mut().enumerate() {
        let bits: &[i16; FAR] = bits[k..k + FAR].try_into().unwrap();
        *out = bits.iter().zip(coef).fold(0i16, |sum, (b, c)| sum.wrapping_add(b.wrapping_mul(*c))) as i32;
    }
}

/// Four predictions, each as eight partial sums, added up and stored.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn store_sums(partial: [std::arch::x86_64::__m256i; GROUP], out: &mut [i32; GROUP]) {
    use std::arch::x86_64::*;
    // Two rounds of adding neighbours leave, in each half, the four predictions' sums over
    // that half.
    let sums = _mm256_hadd_epi32(_mm256_hadd_epi32(partial[0], partial[1]), _mm256_hadd_epi32(partial[2], partial[3]));
    let sums = _mm_add_epi32(_mm256_castsi256_si128(sums), _mm256_extracti128_si256::<1>(sums));
    // Safety: four i32, which is all of `out`.
    unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), sums) };
}

/// `far_plain` with AVX2: sixteen bits at a time.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn far_avx2(bits: &[i16; GROUP + FAR - 1], coef: &[i16; FAR], out: &mut [i32; GROUP]) {
    use std::arch::x86_64::*;
    const { assert!(FAR == 7 * 16 && GROUP == 4) };
    // Safety: every load is of sixteen i16 inside `bits` or `coef`.
    unsafe {
        let c = coef.as_ptr().cast::<__m256i>();
        let (c0, c1, c2, c3) = (_mm256_loadu_si256(c), _mm256_loadu_si256(c.add(1)), _mm256_loadu_si256(c.add(2)), _mm256_loadu_si256(c.add(3)));
        let (c4, c5, c6) = (_mm256_loadu_si256(c.add(4)), _mm256_loadu_si256(c.add(5)), _mm256_loadu_si256(c.add(6)));
        macro_rules! partial {
            ($k:expr) => {{
                let b = bits.as_ptr().add($k).cast::<__m256i>();
                let lo = _mm256_add_epi32(
                    _mm256_add_epi32(_mm256_madd_epi16(c0, _mm256_loadu_si256(b)), _mm256_madd_epi16(c1, _mm256_loadu_si256(b.add(1)))),
                    _mm256_add_epi32(_mm256_madd_epi16(c2, _mm256_loadu_si256(b.add(2))), _mm256_madd_epi16(c3, _mm256_loadu_si256(b.add(3)))),
                );
                let hi = _mm256_add_epi32(
                    _mm256_add_epi32(_mm256_madd_epi16(c4, _mm256_loadu_si256(b.add(4))), _mm256_madd_epi16(c5, _mm256_loadu_si256(b.add(5)))),
                    _mm256_madd_epi16(c6, _mm256_loadu_si256(b.add(6))),
                );
                _mm256_add_epi32(lo, hi)
            }};
        }
        store_sums([partial!(0), partial!(1), partial!(2), partial!(3)], out);
    }
}

/// Which instructions the bit loop is built with.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tier {
    /// Nothing beyond what every CPU of the target has.
    Plain,
    /// AVX2 and the bit-manipulation instructions.
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    Avx2,
}

/// The tiers as the number `stretch` is built for.
const PLAIN: u8 = 0;
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
const AVX2: u8 = 1;

impl Tier {
    /// The tiers this CPU can run, best first.
    fn available() -> Vec<Tier> {
        let mut tiers = Vec::new();
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("bmi1") && is_x86_feature_detected!("bmi2") && is_x86_feature_detected!("lzcnt") {
            tiers.push(Tier::Avx2);
        }
        tiers.push(Tier::Plain);
        tiers
    }

    /// The best tier this CPU can run. BARFOO_DST=plain in the environment holds it down
    /// to that.
    fn best() -> Tier {
        static BEST: std::sync::OnceLock<Tier> = std::sync::OnceLock::new();
        *BEST.get_or_init(|| match std::env::var("BARFOO_DST").as_deref() {
            Ok("plain") => Tier::Plain,
            _ => Tier::available()[0],
        })
    }
}

/// Decode bits `start..end` of every channel into `out`, a byte for each eight bits.
/// `TIER`: the instructions to use, which the caller must have been built with.
#[inline(always)]
fn stretch<'a, const N: usize, const TIER: u8>(ac: Ac<'a>, chans: &[Chan; N], hist: &mut History, out: &mut [u8], start: usize, end: usize) -> Ac<'a> {
    assert!(end.div_ceil(8) * N <= out.len() && hist.at <= WINDOW);
    const { assert!(WINDOW % RING == 0 && RING % 8 == 0 && RING % GROUP == 0 && AHEAD % GROUP == 0 && AHEAD + GROUP <= NEAR && AHEAD + GROUP <= RING) };
    // What `look_ahead` reads ends inside the samples, wherever in the window it starts.
    const { assert!(AHEAD + GROUP + FAR - 1 <= LAGS) };
    // Bit numbers and window steps agree on where groups and bytes end.
    assert!(hist.at % 8 == start % 8);
    let samples: &mut [[i16; LAGS + WINDOW]; N] = (&mut hist.samples[..N]).try_into().unwrap();
    // Everything the bit loop changes is a local, so that it stays in registers.
    let mut ac = ac;
    let mut near: [u32; N] = hist.near[..N].try_into().unwrap();
    // The far parts of the predictions for the bits from here to `AHEAD + GROUP` on, by bit
    // number within the ring. They stay zero for a filter without far coefficients.
    let mut far = [[0i32; RING]; N];
    // The far parts of channel `ch` for the group of bits that starts at step `first` of the
    // window, a multiple of `GROUP` no further ahead than `AHEAD`. They read bits decoded
    // before the group in progress, which are in the sample buffer, and none of this waits
    // for the arithmetic decoder.
    macro_rules! look_ahead {
        ($ch:expr, $first:expr) => {
            if chans[$ch].far_used {
                // Safety: `first` is at most `AHEAD` past a step below or at `WINDOW`, so these
                // end before the sample that step itself writes or would write; and the slot is
                // a multiple of `GROUP` below `RING`.
                let (older, slots): (&[i16; GROUP + FAR - 1], &mut [i32; GROUP]) =
                    unsafe { (&*samples[$ch].as_ptr().add($first).cast(), &mut *far[$ch].as_mut_ptr().add($first % RING).cast()) };
                match TIER {
                    // Safety: `TIER` says the caller was built with AVX2.
                    #[cfg(target_arch = "x86_64")]
                    AVX2 => unsafe { far_avx2(older, chans[$ch].far, slots) },
                    _ => far_plain(older, chans[$ch].far, slots),
                }
            }
        };
    }
    let mut at = hist.at;
    // The far parts that the loop would have worked out before `at`, had it been running
    // with these filters.
    for group in 0..=AHEAD / GROUP {
        for ch in 0..N {
            look_ahead!(ch, at / GROUP * GROUP + group * GROUP);
        }
    }
    // One step: a bit of every channel. `$ahead`: this step starts a group, so the far parts
    // of the group `AHEAD` on are due. `$last`: it ends one, so the group's samples are.
    let mut bit_nr = start;
    macro_rules! step {
        ($ahead:expr, $last:expr) => {{
            // Written out for each channel, not looped over, so that each copy has its
            // channel's addresses built in.
            const { assert!(MAX_CHANNELS == 6) };
            step!(0, $ahead, $last);
            step!(1, $ahead, $last);
            step!(2, $ahead, $last);
            step!(3, $ahead, $last);
            step!(4, $ahead, $last);
            step!(5, $ahead, $last);
            at += 1;
            bit_nr += 1;
        }};
        ($ch:literal, $ahead:expr, $last:expr) => {
            if $ch < N {
                let chan = &chans[$ch];
                if $ahead {
                    look_ahead!($ch, at + AHEAD);
                }
                let h = near[$ch];
                let predict = (far[$ch][at % RING] + chan.near[1][(h >> 8) as u8 as usize] as i32 + chan.near[0][h as u8 as usize] as i32) as i16;
                let idx = ((predict as i32).unsigned_abs() >> AC_QSTEP).min(AC_HISMAX as u32 - 1);
                // The decoded bit says whether the prediction was wrong. Only it waits for the
                // arithmetic decoder; the prediction is put in place before.
                let predicted = (h << 1) | (predict as u16 >> 15) as u32;
                near[$ch] = predicted ^ ac.bit(chan.p[idx as usize]);
                if $last {
                    // Safety: `at < WINDOW`, so the group of samples that ends with this
                    // step's is inside the channel's samples. `bit_nr < end`, so by the
                    // assertion above its byte is inside `out`.
                    unsafe {
                        *samples[$ch].as_mut_ptr().add(at + LAGS + 1 - GROUP).cast() = SAMPLES[(near[$ch] & 15) as usize];
                        if bit_nr % 8 == 7 {
                            // The eight newest bits are a finished byte, oldest bit first.
                            *out.as_mut_ptr().add((bit_nr >> 3) * N + $ch) = near[$ch] as u8;
                        }
                    }
                }
            }
        };
    }
    while bit_nr < end {
        if at == WINDOW {
            for samples in samples.iter_mut() {
                samples.copy_within(WINDOW.., 0);
            }
            at = 0;
        }
        if at % GROUP == 0 && end - bit_nr >= GROUP {
            // A whole group, with nothing to test along the way.
            const { assert!(GROUP == 4) };
            step!(true, false);
            step!(false, false);
            step!(false, false);
            step!(false, true);
        } else {
            step!(at % GROUP == 0, at % GROUP == GROUP - 1);
        }
    }
    hist.near[..N].copy_from_slice(&near);
    hist.at = at;
    ac
}

/// `stretch` built for CPUs with AVX2 and the bit-manipulation instructions it gains from.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
fn stretch_avx2<'a, const N: usize>(ac: Ac<'a>, chans: &[Chan; N], hist: &mut History, out: &mut [u8], start: usize, end: usize) -> Ac<'a> {
    stretch::<N, AVX2>(ac, chans, hist, out, start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pseudo-random numbers, the same on every run.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// A frame built bit by bit.
    #[derive(Default)]
    struct Writer {
        bytes: Vec<u8>,
        bits: usize,
    }

    impl Writer {
        fn put(&mut self, value: u32, width: u32) {
            for i in (0..width).rev() {
                if self.bits % 8 == 0 {
                    self.bytes.push(0);
                }
                *self.bytes.last_mut().unwrap() |= (((value >> i) & 1) as u8) << (7 - self.bits % 8);
                self.bits += 1;
            }
        }
    }

    /// A well-formed DST frame with random contents: one segment for each channel, each
    /// channel with a filter and a probability table of its own or one of an earlier
    /// channel's, and an arithmetic code of random bytes. Whatever it decodes to, every
    /// tier must decode it the same.
    fn random_frame(channels: usize, random: &mut Random) -> Vec<u8> {
        let mut w = Writer::default();
        w.put(1, 1); // DST, not plain DSD
        w.put(1, 1); // probability tables are segmented like the filters
        w.put(1, 1); // every channel is segmented alike
        w.put(1, 1); // ...into one segment
        w.put(1, 1); // probability tables are mapped like the filters
        w.put(0, 1); // each channel is mapped by itself
        let mut tables = 1;
        for _ in 1..channels {
            let table = if random.below(3) == 0 { random.below(tables as u64) as u32 } else { tables };
            w.put(table, log2_round_up(tables));
            tables += (table == tables) as u32;
        }
        for _ in 0..channels {
            w.put(random.below(2) as u32, 1); // half probability to start with
        }
        for _ in 0..tables {
            // Filters of every length, short ones and ones with small coefficients included.
            let order = match random.below(4) {
                0 => 1 + random.below(16),
                1 => 1 + random.below(128),
                _ => 128,
            } as u32;
            let width = 1 + random.below(9) as u32;
            w.put(order - 1, SIZE_CODEDPREDORDER);
            w.put(0, 1); // coefficients as they are
            for _ in 0..order {
                let coef = (random.next() as i32) >> (32 - width);
                w.put(coef as u32 & 0x1ff, SIZE_PREDCOEF);
            }
        }
        for _ in 0..tables {
            let len = 1 + random.below(AC_HISMAX as u64) as u32;
            w.put(len - 1, AC_HISBITS);
            if len > 1 {
                w.put(0, 1); // entries as they are
                for _ in 0..len {
                    w.put(random.below(128) as u32, AC_BITS - 1);
                }
            }
        }
        w.put(0, 1); // the arithmetic code starts with a zero
        let mut frame = w.bytes;
        let code = random.below(2000) as usize;
        frame.extend((0..code).map(|_| random.next() as u8));
        frame
    }

    fn checksum(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3))
    }

    /// Every way of running the bit loop that this CPU has gives the same bits, and they
    /// match the fixed checksums in `GOLDEN`.
    #[test]
    fn tiers_agree() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let mut sums = Vec::new();
        for channels in 1..=MAX_CHANNELS {
            // Long enough for the sample window to move several times.
            let mut dst = DstDecoder::new(channels, 300);
            let mut sum = 0;
            for _ in 0..40 {
                let frame = random_frame(channels, &mut random);
                let mut first: Option<Vec<u8>> = None;
                for tier in Tier::available() {
                    let mut out = vec![0u8; dst.frame_bytes()];
                    dst.decode_with(&frame, &mut out, tier).unwrap();
                    match &first {
                        Some(first) => assert!(*first == out, "{tier:?} differs, {channels} channels"),
                        None => first = Some(out),
                    }
                }
                sum ^= checksum(&first.unwrap());
            }
            sums.push(sum);
        }
        assert_eq!(sums, GOLDEN, "{sums:#018x?}");
    }

    /// What `tiers_agree` decodes its frames to, for one to six channels. These must not
    /// change when the decoder does.
    const GOLDEN: [u64; MAX_CHANNELS] =
        [0xe3bb3ca30a11c77a, 0x6e85039a24dea9ea, 0x79457116e4f4c059, 0xbe524990ce839520, 0x9d4accb6309a2394, 0x9d43769529b73f32];

    /// Damaged frames must be refused or decoded to something, never panic or read out of bounds.
    #[test]
    fn garbage_frames_do_not_panic() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        for channels in 1..=MAX_CHANNELS {
            let mut dst = DstDecoder::new(channels, 4704);
            let mut out = vec![0u8; dst.frame_bytes()];
            for round in 0..200 {
                let len = random.below(3000) as usize;
                let mut frame: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
                if let Some(first) = frame.first_mut() {
                    // Mostly DST frames, with headers that range from plausible to nonsense.
                    *first |= 0x80;
                    if round % 4 == 0 {
                        *first = 0xa0 | (*first & 0x0f);
                    }
                }
                for tier in Tier::available() {
                    let _ = dst.decode_with(&frame, &mut out, tier);
                }
            }
            // A good header in front of a code that is cut short, or is all ones.
            for round in 0..20 {
                let mut frame = random_frame(channels, &mut random);
                if round % 2 == 0 {
                    frame.truncate(frame.len().saturating_sub(random.below(2000) as usize));
                } else {
                    frame.extend(std::iter::repeat_n(0xff, 3000));
                }
                for tier in Tier::available() {
                    let _ = dst.decode_with(&frame, &mut out, tier);
                }
            }
        }
    }

    /// A one-channel frame whose filter segmentation and probability table segmentation are
    /// each written once for all channels, as `flens` and `plens` lengths of the shortest
    /// segment allowed before the end of the list. Every segment uses the same filter and
    /// table, and the code is empty.
    fn segmented_frame(frame_len: u32, flens: usize, plens: usize) -> Vec<u8> {
        let mut w = Writer::default();
        w.put(1, 1); // DST, not plain DSD
        w.put(0, 1); // probability tables are segmented by themselves
        for (lens, min_len) in [(flens, MIN_FSEG_LEN), (plens, MIN_PSEG_LEN)] {
            w.put(1, 1); // every channel is segmented alike
            let limit = frame_len - min_len / 8;
            let mut max_size = limit;
            for nr in 0..lens {
                w.put(0, 1); // a length follows
                if nr == 0 {
                    w.put(1, log2_round_up(limit)); // resolution: a byte
                }
                w.put(min_len / 8, log2_round_up(max_size));
                max_size -= min_len / 8;
            }
            w.put(1, 1); // end of the list
        }
        w.put(0, 1); // probability tables are mapped by themselves
        for lens in [flens, plens] {
            w.put(1, 1); // every channel is mapped alike
            w.put(0, lens as u32); // each segment after the first to table 0, a bit each
        }
        w.put(0, 1); // no half probability
        w.put(0, SIZE_CODEDPREDORDER); // a filter of order 1
        w.put(0, 1); // coefficients as they are
        w.put(0, SIZE_PREDCOEF);
        w.put(0, AC_HISBITS); // a probability table of one entry
        w.put(0, 1); // the arithmetic code starts with a zero
        w.bytes
    }

    /// A segmentation written once for all channels can give as many lengths as its kind's
    /// limit, and the segment after the last length runs to the end of the frame: one more
    /// than the limit. For probability tables that is nine, more than the arrays hold, so
    /// the frame is refused with an error and the decoder goes on to the next frame. Frames
    /// with the most segments that fit decode.
    #[test]
    fn too_many_segments_for_all_channels() {
        let mut dst = DstDecoder::new(1, 4704);
        let mut out = vec![0u8; dst.frame_bytes()];
        let most = segmented_frame(4704, MAXNROF_FSEGS, MAX_SEGS - 1);
        dst.decode(&most, &mut out).unwrap();
        assert_eq!(dst.fseg.count[0], MAXNROF_FSEGS + 1);
        assert_eq!(dst.pseg.count[0], MAX_SEGS);
        let err = dst.decode(&segmented_frame(4704, 1, MAXNROF_PSEGS), &mut out).unwrap_err();
        assert!(err.to_string().contains("too many segments"), "{err}");
        dst.decode(&most, &mut out).unwrap();
    }
}
