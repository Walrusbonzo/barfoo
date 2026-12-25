//! DST (Direct Stream Transfer) decoder: lossless decompression of a DST frame back to the
//! original DSD bits. A Rust port of libdstdec, the DST decoder derived from the ISO/IEC
//! 14496-3 Subpart 10 reference decoder, as distributed with sacd-ripper and foo_input_sacd
//! (Maxim V. Anisiutkin). The bit stream handling, filters and probability tables follow it;
//! the vectorised prediction and the assembly version are barfoo's own. See Credits in README.md.
//! Output is one frame of DSD, bytes interleaved by channel, most significant bit first.
//!
//! Every bit of every channel is predicted from the 128 bits before it by a filter, and an
//! arithmetic decoder says whether the prediction was right. Nearly all the time goes on
//! that, in `stretch`. The prediction is split in two: the sixteen newest bits go through
//! lookup tables, and what the 112 before them come to is added up beforehand, four bits at a
//! time (`Rows`), while the CPU waits for the arithmetic decoder. The loop is in assembly for
//! x86-64 with AVX2, 64-bit ARM and 32-bit ARM with NEON, and in portable Rust.
//! Where several frames are wanted, `DstFrames` does eight at once on x86 CPUs (`many`).
//! `dstbench` in main.rs times them.

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
use arm as asm;
#[cfg(target_arch = "arm")]
mod arm32;
#[cfg(target_arch = "arm")]
use arm32 as asm;
#[cfg(target_arch = "x86_64")]
mod many;
#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
use x86 as asm;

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
/// The bits before those are predicted from sums made as the bits come in: see `Rows`.
const FAR: usize = LAGS - NEAR;
/// How many bits a channel's sums take before they are moved back down.
const WINDOW: usize = 512;
/// Bits are added to those sums this many at a time.
const GROUP: usize = 4;
/// How many predictions, from `NEAR` past the first bit of a group on, have a part made up of
/// the group's bits: `FAR + GROUP`, rounded up to whole vectors.
const REACH: usize = FAR + 8;
/// How far past the window the sums can reach.
const SPILL: usize = LAGS;
/// Zeros put after a frame's code, so that whole words can be read up to its end.
const PADDING: usize = 16;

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
    /// Per filter, what the arithmetic decoder's bit loop reads: see `ChanWork`.
    near: Vec<[[i16; 256]; 2]>,
    /// Per filter: see `Rows`.
    rows: Vec<Rows>,
    /// Per probability table, likewise.
    p_code: Vec<[Word; AC_HISMAX]>,
    work: Box<Work>,
    /// The frame being decoded, with `PADDING` after it.
    padded: Vec<u8>,
    /// Filters used by the last frame decoded (0 after a plain-DSD frame).
    filters: usize,
    /// And its probability tables.
    ptables: usize,
}

/// The arithmetic decoder, as `Ac` has it, where a frame's bits start.
struct Start {
    a: Word,
    v: Word,
    valid: u32,
    byte: usize,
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
            rows: vec![Rows([[0; LAGS]; 16]); 2 * channels],
            p_code: vec![[0; AC_HISMAX]; 2 * channels],
            work: Box::new(Work::new()),
            padded: Vec::new(),
            filters: 0,
            ptables: 0,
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
        let tier = Tier::best();
        // Asked for every frame, as threads move between cores.
        #[cfg(target_arch = "aarch64")]
        let tier = if tier == Tier::Neon && crate::flac::in_order() { Tier::NeonSmall } else { tier };
        self.decode_with(data, out, tier)
    }

    /// `tier`: which copy of the bit loop to use. The CPU must be able to run it.
    fn decode_with(&mut self, data: &[u8], out: &mut [u8], tier: Tier) -> Result<()> {
        if let Some(ac) = self.begin(data, out)? {
            self.finish(ac, out, tier);
        }
        Ok(())
    }

    fn finish(&mut self, start: Start, out: &mut [u8], tier: Tier) {
        let padded = std::mem::take(&mut self.padded);
        self.decode_bits(start, &padded, out, tier);
        self.padded = padded;
    }

    /// Reads a frame's header, up to where the arithmetic code gives the first bit. None if the
    /// frame was plain DSD, which is then in `out`. Leaves the frame in `padded`.
    fn begin(&mut self, data: &[u8], out: &mut [u8]) -> Result<Option<Start>> {
        let mut padded = std::mem::take(&mut self.padded);
        padded.clear();
        padded.extend_from_slice(data);
        padded.extend_from_slice(&[0; PADDING]);
        let result = self.read_header(&padded, out);
        self.padded = padded;
        result
    }

    /// `padded`: the frame and `PADDING` zeros.
    fn read_header(&mut self, padded: &[u8], out: &mut [u8]) -> Result<Option<Start>> {
        if self.frame_len < MIN_FSEG_LEN as usize / 8 {
            bail!("DST: frames too short");
        }
        let data = &padded[..padded.len() - PADDING];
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
            return Ok(None);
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
        self.ptables = ptables;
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
        let mut ac = Ac { a: ((1 << ABITS) - 1) << AC_TOP, v: 0, valid: 0, data: padded, byte: (base + 1) >> 3 };
        ac.refill();
        ac.v <<= (base + 1) & 7;
        ac.valid -= ((base + 1) & 7) as u32;

        const REVERSE7: [u8; 128] = [
            1, 65, 33, 97, 17, 81, 49, 113, 9, 73, 41, 105, 25, 89, 57, 121, 5, 69, 37, 101, 21, 85, 53, 117, 13, 77, 45, 109,
            29, 93, 61, 125, 3, 67, 35, 99, 19, 83, 51, 115, 11, 75, 43, 107, 27, 91, 59, 123, 7, 71, 39, 103, 23, 87, 55, 119,
            15, 79, 47, 111, 31, 95, 63, 127, 2, 66, 34, 98, 18, 82, 50, 114, 10, 74, 42, 106, 26, 90, 58, 122, 6, 70, 38, 102,
            22, 86, 54, 118, 14, 78, 46, 110, 30, 94, 62, 126, 4, 68, 36, 100, 20, 84, 52, 116, 12, 76, 44, 108, 28, 92, 60,
            124, 8, 72, 40, 104, 24, 88, 56, 120, 16, 80, 48, 112, 32, 96, 64, 128,
        ];
        ac.bit((REVERSE7[((self.coef[0][0] as i32 + (1 << SIZE_PREDCOEF)) & 127) as usize] as Word) << AC_TOP);
        Ok(Some(Start { a: ac.a, v: ac.v, valid: ac.valid, byte: ac.byte }))
    }

    /// The rest of the frame that `begin` left in `padded`.
    fn decode_bits(&mut self, start: Start, padded: &[u8], out: &mut [u8], tier: Tier) {
        let ch_count = self.channels;
        let total = self.frame_bytes();
        let mut ac = Ac { a: start.a, v: start.v, valid: start.valid, data: padded, byte: start.byte };
        let filters = self.filters;
        // What the bit loop reads for each filter. The newest sixteen bits go through two
        // lookup tables, eight coefficients each, indexed by those bits as a byte; each entry
        // comes from one already filled in. The older bits go through `Rows`. Coefficients past the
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
            self.rows[f].fill(coef);
        }
        // And for each probability table: the probabilities placed where the decoder's
        // arithmetic wants them. Entries past the table's length repeat its last one, which is
        // what an index capped at the length would read.
        for p in 0..self.ptables {
            let last = self.ptable_len[p] - 1;
            for (i, v) in self.p_code[p].iter_mut().enumerate() {
                *v = (self.p_one[p][i.min(last)] as Word) << AC_TOP;
            }
        }

        // Every channel's history starts as the idle pattern: 0, 1, 0, 1... back from the
        // newest bit.
        let work = &mut *self.work;
        work.at = 0;
        #[cfg(target_arch = "aarch64")]
        {
            work.small = tier == Tier::NeonSmall;
        }
        work.near = [0xaaaa; MAX_CHANNELS];
        let total_bits = self.frame_len * 8;
        let mut half_bits = [0; MAX_CHANNELS];
        for (ch, bits) in half_bits[..ch_count].iter_mut().enumerate() {
            if self.half_prob[ch] {
                *bits = self.pred_order[self.fseg.table[ch][0] as usize];
            }
        }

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
        bounds.extend(half_bits[..ch_count].iter().copied().filter(|&bits| bits != 0));
        bounds.retain(|b| *b <= total_bits);
        bounds.sort_unstable();
        bounds.dedup();

        /// A channel in its half-probability lead-in: every bit is coded with probability 128.
        static HALF: [Word; AC_HISMAX] = [128 << AC_TOP; AC_HISMAX];
        let out = &mut out[..total];
        // The filter and the probability table (none: `HALF`) in each channel's block.
        let mut held = [(usize::MAX, None); MAX_CHANNELS];
        for w in bounds.windows(2) {
            let (start, end) = (w[0], w[1]);
            for (ch, chan) in work.ch.iter_mut().enumerate().take(ch_count) {
                let f = self.fseg.table_at(ch, start);
                let half = start < half_bits[ch];
                let table = if half { None } else { Some(self.pseg.table_at(ch, start)) };
                let first = held[ch].0 == usize::MAX;
                if first || held[ch].0 != f {
                    chan.near = self.near[f];
                    #[cfg(target_arch = "x86_64")]
                    {
                        chan.far = match self.pred_order[f] {
                            1..=16 => 0,
                            17..=64 => 48,
                            _ => FAR as u8,
                        };
                    }
                    #[cfg(target_arch = "aarch64")]
                    chan.arm.set_near(&self.near[f]);
                    work.rows[ch] = &raw const self.rows[f];
                    chan.sums_current = false;
                }
                if first || held[ch].1 != table {
                    chan.p = table.map_or(HALF, |t| self.p_code[t]);
                    #[cfg(target_arch = "x86_64")]
                    {
                        chan.fixed = chan.p.iter().all(|&p| p == chan.p[0]);
                    }
                    #[cfg(target_arch = "aarch64")]
                    chan.arm.set_p(&chan.p);
                }
                held[ch] = (f, table);
            }
            let rows: [&Rows; MAX_CHANNELS] = std::array::from_fn(|ch| &self.rows[if ch < ch_count { held[ch].0 } else { 0 }]);
            // One copy of the loop per channel count.
            macro_rules! go {
                ($($n:literal)*) => {
                    match ch_count {
                        $($n => {
                            ac = match tier {
                                Tier::Plain => stretch::<$n, false>(ac, work, &rows, out, start, end),
                                _ => stretch::<$n, true>(ac, work, &rows, out, start, end),
                            };
                        })*
                        _ => unreachable!(),
                    }
                };
            }
            go!(1 2 3 4 5 6);
        }
    }
}

/// Decodes frames several at a time, which on some CPUs is much faster than one by one, and can be done
/// on several threads.
pub struct DstFrames {
    /// One for each thread.
    workers: Vec<Worker>,
    channels: usize,
    frame_len: usize,
}

struct Worker {
    decoders: Vec<DstDecoder>,
    #[cfg(target_arch = "x86_64")]
    many: Option<many::Many>,
}

// SAFETY: the pointers in it are to its own memory, and each decoding sets them before it uses them.
unsafe impl Send for Worker {}

impl DstFrames {
    pub fn new(channels: usize, frame_len: usize) -> Self {
        DstFrames { workers: vec![Worker::new(channels, frame_len)], channels, frame_len }
    }

    /// Use this many threads, where one doesn't already do several frames at once: such a CPU has no need.
    pub fn spread(&mut self, threads: usize) {
        if self.workers[0].decoders.len() == 1 {
            self.workers.resize_with(threads.max(1), || Worker::new(self.channels, self.frame_len));
        }
    }

    /// How many frames to give `decode` for the best speed.
    pub fn at_once(&self) -> usize {
        // Two for each thread, as they differ in how long they take.
        if self.workers.len() > 1 { self.workers.len() * 2 } else { self.workers[0].decoders.len() }
    }

    pub fn frame_bytes(&self) -> usize {
        self.workers[0].decoders[0].frame_bytes()
    }

    /// Decodes every one of `frames` as `DstDecoder::decode` would.
    pub fn decode(&mut self, frames: &[impl AsRef<[u8]> + Sync]) -> Vec<Result<Vec<u8>>> {
        let mut out: Vec<_> = frames.iter().map(|_| Ok(vec![0; self.frame_bytes()])).collect();
        let lot = self.workers[0].decoders.len();
        crate::spread::spread(&mut self.workers, frames.chunks(lot).zip(out.chunks_mut(lot)), |w, (frames, out)| w.decode_some(frames, out));
        out
    }
}

impl Worker {
    fn new(channels: usize, frame_len: usize) -> Self {
        #[cfg(target_arch = "x86_64")]
        let many = if Tier::best() == Tier::Plain { None } else { many::Many::new() };
        #[cfg(target_arch = "x86_64")]
        let count = if many.is_some() { many::LANES } else { 1 };
        #[cfg(not(target_arch = "x86_64"))]
        let count = 1;
        Worker {
            decoders: (0..count).map(|_| DstDecoder::new(channels, frame_len)).collect(),
            #[cfg(target_arch = "x86_64")]
            many,
        }
    }

    /// `decode` for no more than there are decoders.
    fn decode_some(&mut self, frames: &[impl AsRef<[u8]>], out: &mut [Result<Vec<u8>>]) {
        #[cfg(target_arch = "x86_64")]
        if let Some(many) = self.many.as_mut().filter(|m| frames.len() >= m.minimum(self.decoders[0].channels)) {
            let minimum = many.minimum(self.decoders[0].channels);
            let mut ready: Vec<many::Frame> = Vec::with_capacity(frames.len());
            for ((dst, frame), out) in self.decoders.iter_mut().zip(frames).zip(out) {
                let start = out.as_mut().map_or(Ok(None), |bytes| dst.begin(frame.as_ref(), bytes));
                match (start, out) {
                    (Ok(Some(start)), Ok(bytes)) => ready.push((dst, start, bytes)),
                    (Err(e), out) => *out = Err(e),
                    _ => {}
                }
            }
            // Plain DSD and failed headers need no arithmetic decoding. If too few
            // frames remain, use the single-frame loop with the headers already read.
            if ready.len() >= minimum {
                many.decode(&mut ready);
            } else {
                for (dst, start, bytes) in ready {
                    dst.finish(start, bytes, Tier::best());
                }
            }
            return;
        }
        for (frame, out) in frames.iter().zip(out) {
            if let Ok(bytes) = out {
                if let Err(e) = self.decoders[0].decode(frame.as_ref(), bytes) {
                    *out = Err(e);
                }
            }
        }
    }
}

/// Arithmetic decoder range width. Probabilities are 8 bits.
const ABITS: u32 = 12;
/// The decoder keeps its 12-bit numbers at the top of words: shifted up by this much.
const AC_TOP: u32 = Word::BITS - ABITS;
/// Those words: 32-bit CPUs need several instructions for one of 64, and are faster with more, smaller refills.
#[cfg(target_pointer_width = "64")]
type Word = u64;
#[cfg(not(target_pointer_width = "64"))]
type Word = u32;
/// Half a word: what a refill adds.
const HALF_WORD: u32 = Word::BITS / 2;

/// Everything the bit loop keeps in memory for one channel, in one block, so that all of it is
/// reached from one address and the loop needs few registers for addresses.
#[derive(Clone, Copy)]
#[cfg_attr(not(target_arch = "arm"), repr(C, align(64)))]
#[cfg_attr(target_arch = "arm", repr(C, align(256)))]
struct ChanWork {
    /// The filter's first sixteen coefficients as two lookup tables: table `k` is indexed
    /// by byte `k` of the newest bits.
    near: [[i16; 256]; 2],
    /// Probability of a prediction this far from zero being wrong, shifted up by `AC_TOP`.
    p: [Word; AC_HISMAX],
    /// Whether `sums` were worked out with this filter.
    sums_current: bool,
    /// The bits of the group before the one in progress, the newest lowest. For the version in
    /// Rust.
    last_group: u8,
    /// How many far sums the assembly adds before writing the last eight.
    /// Rounded up to 0, 48 or 112 to match the three paths in `x86`.
    #[cfg(target_arch = "x86_64")]
    far: u8,
    /// All predictions use the same probability for this stretch.
    #[cfg(target_arch = "x86_64")]
    fixed: bool,
    /// The tables again, placed as the ARM version wants them.
    #[cfg(target_arch = "aarch64")]
    arm: arm::Tables,
}

/// What the bit loop works on. The fields up to `rows` and `most` are for the
/// assembly versions, which keep the arithmetic decoder here between runs.
#[repr(C, align(64))]
struct Work {
    /// `Ac::a`, `Ac::v` and `Ac::valid`.
    a: u64,
    v: u64,
    valid: u64,
    /// Addresses: the code's next byte, the last place in it to read eight bytes from, and
    /// where the next finished bytes go.
    next: usize,
    last: usize,
    out: usize,
    /// The step of the window that comes next.
    at: u64,
    /// How many groups to decode.
    groups: u64,
    /// The rows of each channel's filter.
    rows: [*const Rows; MAX_CHANNELS],
    /// The newest bits of each channel as bits, bit 0 the newest.
    near: [u32; MAX_CHANNELS],
    /// The highest index into `ChanWork::p`. Its size keeps what follows on whole words.
    most: u64,
    /// The far parts of each channel's predictions, by step of the window. They are complete
    /// at least a group ahead; what lies past the window moves to its start.
    sums: [[i16; WINDOW + SPILL]; MAX_CHANNELS],
    ch: [ChanWork; MAX_CHANNELS],
    /// Whether to run the assembly for small cores.
    #[cfg(target_arch = "aarch64")]
    small: bool,
}

impl Work {
    fn new() -> Self {
        let chan = ChanWork {
            near: [[0; 256]; 2],
            p: [0; AC_HISMAX],
            sums_current: false,
            last_group: 0,
            #[cfg(target_arch = "x86_64")]
            far: 0,
            #[cfg(target_arch = "x86_64")]
            fixed: false,
            #[cfg(target_arch = "aarch64")]
            arm: arm::Tables::new(),
        };
        Work {
            a: 0,
            v: 0,
            valid: 0,
            next: 0,
            last: 0,
            out: 0,
            at: 0,
            groups: 0,
            rows: [std::ptr::null(); MAX_CHANNELS],
            near: [0; MAX_CHANNELS],
            most: AC_HISMAX as u64 - 1,
            sums: [[0; WINDOW + SPILL]; MAX_CHANNELS],
            ch: [chan; MAX_CHANNELS],
            #[cfg(target_arch = "aarch64")]
            small: false,
        }
    }
}

/// The arithmetic decoder and the code it reads. Passed and returned by value so that the
/// bit loop keeps all of it in registers.
#[derive(Clone, Copy)]
struct Ac<'a> {
    /// Width of the current interval, shifted up by `AC_TOP`. Its top bit is always set.
    a: Word,
    /// The code from the current position on: the twelve bits being compared at the top,
    /// those that follow below them.
    v: Word,
    /// How many bits at the top of `v` are real; the rest are zero.
    valid: u32,
    data: &'a [u8],
    byte: usize,
}

impl Ac<'_> {
    /// Keep more than half of `v` real bits.
    #[inline(always)]
    fn refill(&mut self) {
        if self.valid <= HALF_WORD {
            const BYTES: usize = HALF_WORD as usize / 8;
            // Nothing here may call out of the bit loop, or the loop's state could not all
            // stay in registers: so no panics and no functions.
            let mut word: Word = 0;
            match self.data.get(self.byte..).and_then(|d| d.first_chunk::<BYTES>()) {
                #[cfg(target_pointer_width = "64")]
                Some(w) => word = u32::from_be_bytes(*w) as Word,
                #[cfg(not(target_pointer_width = "64"))]
                Some(w) => word = u16::from_be_bytes(*w) as Word,
                // The end of the code: zeros stand in for the bytes past it.
                None => {
                    for i in 0..BYTES {
                        word = (word << 8) | self.data.get(self.byte.wrapping_add(i)).copied().unwrap_or(0) as Word;
                    }
                }
            }
            self.v |= word << (HALF_WORD - self.valid);
            self.byte += BYTES;
            self.valid += HALF_WORD;
        }
    }

    /// Decode one bit; `p` is the probability out of 256 that it is 0, shifted up by
    /// `AC_TOP`. Returns the bit.
    #[inline(always)]
    fn bit(&mut self, p: Word) -> u32 {
        self.refill();
        let a = self.a;
        // The interval splits at its top four bits (rounded up by the fifth) times `p`.
        let ap = ((a >> (Word::BITS - 4)) | ((a >> (Word::BITS - 5)) & 1)) * p;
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

/// What each value of a group's four bits adds to the far parts of the `REACH` predictions it
/// has a part in, the first of them being the one `NEAR` past the group's first bit.
///
/// The far parts can be worked out from either end: a prediction at a time, multiplying the
/// `FAR` bits before it with the coefficients; or a group of bits at a time, adding to every
/// prediction that will want them. The second takes one addition where the first takes
/// `GROUP` multiplications and additions, since four bits have only sixteen values, and all
/// their products can be summed beforehand.
///
/// Only the first `REACH` numbers of a row are used; the rest make its size a power of two.
#[derive(Clone)]
#[repr(C, align(64))]
struct Rows([[i16; LAGS]; 16]);

impl Rows {
    fn fill(&mut self, coef: &[i16; LAGS]) {
        for (row, samples) in self.0.iter_mut().zip(&SAMPLES) {
            *row = [0; LAGS];
            for (m, sample) in samples.iter().enumerate() {
                // Bit `m` of the group is `NEAR + 1` bits before the prediction `m + 1` on from
                // the first, so the first coefficient it uses there is `coef[NEAR]`.
                for (sum, coef) in row[m + 1..].iter_mut().zip(&coef[NEAR..]) {
                    *sum += coef * sample;
                }
            }
        }
    }

    /// At a filter change, replay the four-bit groups that would already have been added.
    /// Changes are on byte boundaries, so the output holds the entire history we need.
    /// The most recent group is still due in the bit loop. Before the frame the bytes are 0xaa.
    fn restart(&self, sums: &mut [i16], out: &[u8], channels: usize, ch: usize, start: usize) {
        const { assert!(GROUP == 4 && LAGS == 128 && NEAR >= GROUP) };
        debug_assert_eq!(start % 8, 0);
        let sums = &mut sums[..LAGS];
        sums.fill(0);
        for back in (GROUP..LAGS).step_by(GROUP) {
            // The group ends `back` bits before the new segment.
            let byte = if back < start { out[((start - back - 1) / 8) * channels + ch] } else { 0xaa };
            let bits = (byte >> (back % 8)) & 15;
            // As in `add_group`, offset the row by NEAR - GROUP, then skip
            // anything that fell before the change.
            let offset = NEAR - GROUP;
            let row = &self.0[bits as usize][back.saturating_sub(offset)..REACH];
            for (sum, add) in sums[offset.saturating_sub(back)..].iter_mut().zip(row) {
                *sum = sum.wrapping_add(*add);
            }
        }
    }
}

/// Which version of the bit loop to run.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tier {
    /// Rust, with nothing beyond what every CPU of the target has.
    Plain,
    /// Assembly for whole groups, with AVX2 and the bit-manipulation instructions.
    #[cfg(target_arch = "x86_64")]
    Avx2,
    /// Assembly for whole groups, with NEON, which every 64-bit ARM CPU has, and those that 32-bit builds are for.
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    Neon,
    /// The same in another order, for the small cores that run instructions in the order given.
    #[cfg(target_arch = "aarch64")]
    NeonSmall,
}

impl Tier {
    /// The tiers this CPU can run, best first.
    fn available() -> Vec<Tier> {
        let mut tiers = Vec::new();
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("bmi1") && is_x86_feature_detected!("bmi2") && is_x86_feature_detected!("lzcnt") {
            tiers.push(Tier::Avx2);
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
        tiers.push(Tier::Neon);
        #[cfg(target_arch = "aarch64")]
        tiers.push(Tier::NeonSmall);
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
/// `ASM`: leave whole groups to the assembly, which this CPU must be able to run.
#[inline(always)]
fn stretch<'a, const N: usize, const ASM: bool>(ac: Ac<'a>, work: &mut Work, rows: &[&Rows; MAX_CHANNELS], out: &mut [u8], start: usize, end: usize) -> Ac<'a> {
    let mut at = work.at as usize;
    assert!(end.div_ceil(8) * N <= out.len() && at <= WINDOW);
    const { assert!(WINDOW % 8 == 0 && WINDOW % GROUP == 0 && 8 % GROUP == 0) };
    // Bit numbers and window steps agree on where groups and bytes end.
    assert!(at % 8 == start % 8);
    // Everything the bit loop changes at every bit is a local, so that it stays in registers.
    let mut ac = ac;
    let mut near: [u32; N] = work.near[..N].try_into().unwrap();
    for (ch, near) in near.iter().enumerate() {
        let chan = &mut work.ch[ch];
        chan.last_group = *near as u8;
        if !std::mem::replace(&mut chan.sums_current, true) {
            rows[ch].restart(&mut work.sums[ch][at..], out, N, ch, start);
        }
    }
    // Adds the group of channel `ch`'s bits that ended before step `first` of the window to the
    // sums it has a part in. The first of those is wanted at `first + NEAR - GROUP`, so any
    // time in the group from `first` on will do.
    macro_rules! add_group {
        ($ch:expr, $first:expr) => {
            let row = &rows[$ch].0[(work.ch[$ch].last_group & 15) as usize];
            // Safety: `first` is at most `WINDOW - GROUP`, so these end inside the sums.
            const { assert!(NEAR - 2 * GROUP + REACH <= SPILL) };
            let sums: &mut [i16; REACH] = unsafe { &mut *work.sums[$ch].as_mut_ptr().add($first + NEAR - GROUP).cast() };
            // Match the assembly's last store when Rust finishes a short stretch.
            #[cfg(target_arch = "x86_64")]
            let far = if ASM { work.ch[$ch].far as usize } else { FAR };
            #[cfg(not(target_arch = "x86_64"))]
            let far = FAR;
            let reach = far + (REACH - FAR);
            let (sums, new) = sums[..reach].split_at_mut(far);
            for (sum, add) in sums.iter_mut().zip(&row[..far]) {
                *sum = sum.wrapping_add(*add);
            }
            // The last have had nothing added yet: what is there is left over.
            new.copy_from_slice(&row[far..reach]);
        };
    }
    let mut bit_nr = start;
    // One step: a bit of every channel. `$last`: it ends a group. `$k`: its place in a
    // whole group, during which the group before is added to the sums, one channel's after
    // every fourth bit. The additions fill the time spent waiting for the arithmetic decoder.
    macro_rules! step {
        ($last:expr, $k:expr) => {{
            // Written out for each channel, not looped over, so that each copy has its
            // channel's addresses built in.
            const { assert!(MAX_CHANNELS == 6) };
            step!(0, $last, $k);
            step!(1, $last, $k);
            step!(2, $last, $k);
            step!(3, $last, $k);
            step!(4, $last, $k);
            step!(5, $last, $k);
            at += 1;
            bit_nr += 1;
        }};
        ($ch:literal, $last:expr, $k:expr) => {
            if $ch < N {
                let chan = &mut work.ch[$ch];
                let h = near[$ch];
                let predict = work.sums[$ch][at].wrapping_add(chan.near[1][(h >> 8) as u8 as usize]).wrapping_add(chan.near[0][h as u8 as usize]);
                let idx = (predict.unsigned_abs() as u32 >> AC_QSTEP).min(AC_HISMAX as u32 - 1);
                // The decoded bit is 1 when the prediction was right. Only it waits for the
                // arithmetic decoder; the prediction is put in place before.
                let predicted = (h << 1) | (predict as u16 >> 15) as u32;
                near[$ch] = predicted ^ ac.bit(chan.p[idx as usize]);
                if $last {
                    chan.last_group = near[$ch] as u8;
                    if bit_nr % 8 == 7 {
                        // Safety: `bit_nr < end`, so by the assertion above the byte is inside `out`.
                        unsafe {
                            // The eight newest bits are a finished byte, oldest bit first.
                            *out.as_mut_ptr().add((bit_nr >> 3) * N + $ch) = near[$ch] as u8;
                        }
                    }
                }
                if let Some(k) = $k {
                    // The group's bits number from 0 to `GROUP * N`, so this comes to every
                    // channel once.
                    let bit: usize = k * N + $ch;
                    if bit % GROUP == (N > 1) as usize && bit / GROUP < N {
                        add_group!(bit / GROUP, at - k);
                    }
                }
            }
        };
    }
    while bit_nr < end {
        if at == WINDOW {
            for ch in 0..N {
                work.sums[ch].copy_within(WINDOW.., 0);
            }
            at = 0;
        }
        if at % GROUP == 0 && end - bit_nr >= GROUP {
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
            if ASM && N >= asm::MIN_CHANNELS && ac.byte + asm::MARGIN <= ac.data.len() {
                // As many whole groups as the stretch and the window have, in assembly.
                let groups = (end - bit_nr).min(WINDOW - at) / GROUP;
                if ac.valid == Word::BITS {
                    // It wants the count below that: give back the last byte, which stays in
                    // `v` and is put there again.
                    ac.valid -= 8;
                    ac.byte -= 1;
                }
                let code = ac.data.as_ptr().expose_provenance();
                (work.a, work.v, work.valid) = (ac.a as u64, ac.v as u64, ac.valid as u64);
                (work.next, work.last) = (code + ac.byte, code + ac.data.len() - asm::MARGIN);
                work.out = out[(bit_nr >> 3) * N..].as_mut_ptr().expose_provenance();
                (work.at, work.groups) = (at as u64, groups as u64);
                work.near[..N].copy_from_slice(&near);
                // Safety: `ASM` says the CPU has the instructions. The groups end inside the
                // window, and inside `out` by the assertion above. `next` is at or before
                // `last`, which has `MARGIN` bytes after it. `rows` are those of the filters.
                unsafe { asm::decode_groups::<N>(work) };
                (ac.a, ac.v, ac.valid, ac.byte) = (work.a as Word, work.v as Word, work.valid as u32, work.next - code);
                near.copy_from_slice(&work.near[..N]);
                // Near the end of the code it can stop early.
                let done = groups - work.groups as usize;
                at += done * GROUP;
                bit_nr += done * GROUP;
                for (chan, near) in work.ch.iter_mut().zip(near) {
                    chan.last_group = near as u8;
                }
                continue;
            }
            // A whole group, with nothing to test along the way.
            const { assert!(GROUP == 4) };
            step!(false, Some(0));
            step!(false, Some(1));
            step!(false, Some(2));
            step!(true, Some(3));
        } else {
            if at % GROUP == 0 {
                for ch in 0..N {
                    add_group!(ch, at);
                }
            }
            step!(at % GROUP == GROUP - 1, None::<usize>);
        }
    }
    work.near[..N].copy_from_slice(&near);
    work.at = at as u64;
    ac
}

#[cfg(test)]
pub(crate) mod tests {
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
        contents(&mut w, channels, tables, tables, random);
        w.bytes
    }

    /// The rest of a random frame, after its segmentation and mapping.
    fn contents(w: &mut Writer, channels: usize, filters: u32, tables: u32, random: &mut Random) {
        for _ in 0..channels {
            w.put(random.below(2) as u32, 1); // half probability to start with
        }
        for _ in 0..filters {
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
        let code = random.below(2000) as usize;
        w.bytes.extend((0..code).map(|_| random.next() as u8));
    }

    /// Like `random_frame`, but every channel changes filter and probability table along the
    /// way, each at places of its own.
    fn random_segmented_frame(channels: usize, frame_len: u32, random: &mut Random) -> Vec<u8> {
        let mut w = Writer::default();
        w.put(1, 1); // DST, not plain DSD
        w.put(0, 1); // probability tables are segmented by themselves
        let mut counts = Vec::new();
        for (max_segs, min_len) in [(MAXNROF_FSEGS, MIN_FSEG_LEN), (MAXNROF_PSEGS, MIN_PSEG_LEN)] {
            w.put(0, 1); // every channel is segmented by itself
            let limit = frame_len - min_len / 8;
            let resolution = 1 + random.below(9) as u32;
            let mut resolution_written = false;
            for _ in 0..channels {
                let (mut count, mut defined, mut max_size) = (1, 0, limit);
                for _ in 0..random.below(max_segs as u64) {
                    // Lengths are in units of `resolution` bytes.
                    let least = min_len.div_ceil(resolution * 8);
                    let most = (frame_len * 8 - defined - min_len) / (resolution * 8);
                    if most < least {
                        break;
                    }
                    let len = least + random.below(((most - least) / 2 + 1) as u64) as u32;
                    w.put(0, 1); // a length follows
                    if !resolution_written {
                        w.put(resolution, log2_round_up(limit));
                        resolution_written = true;
                    }
                    w.put(len, log2_round_up(max_size / resolution));
                    defined += resolution * 8 * len;
                    max_size -= resolution * len;
                    count += 1;
                }
                w.put(1, 1); // the channel's last segment
                counts.push(count);
            }
        }
        w.put(0, 1); // probability tables are mapped by themselves
        let mut used = Vec::new();
        for counts in counts.chunks(channels) {
            w.put(0, 1); // each channel is mapped by itself
            let mut tables = 1;
            for _ in 1..counts.iter().sum::<usize>() {
                let new = tables < 2 * channels as u32 && random.below(2) == 0;
                let table = if new { tables } else { random.below(tables as u64) as u32 };
                w.put(table, log2_round_up(tables));
                tables += new as u32;
            }
            used.push(tables);
        }
        contents(&mut w, channels, used[0], used[1], random);
        w.bytes
    }

    fn checksum(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3))
    }

    /// Decode forty frames of each channel count with every version of the bit loop that this
    /// CPU can run. They must agree; returns checksums of what they gave.
    fn decode_all(frame_len: usize, mut frame: impl FnMut(usize) -> Vec<u8>) -> Vec<u64> {
        let mut sums = Vec::new();
        for channels in 1..=MAX_CHANNELS {
            let mut dst = DstDecoder::new(channels, frame_len);
            let mut sum = 0;
            for _ in 0..40 {
                let frame = frame(channels);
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
        sums
    }

    /// Well-formed frames for DSD64, one of them damaged.
    pub(crate) fn frames(channels: usize, count: usize) -> Vec<Vec<u8>> {
        let mut random = Random(0xbb67_ae85_84ca_a73b);
        let mut frames: Vec<_> = (0..count).map(|_| random_segmented_frame(channels, 4704, &mut random)).collect();
        frames[count / 2].truncate(3);
        frames
    }

    /// Check the shared history reconstruction against direct convolution. At the
    /// start of a group the last four bits are still waiting to be added.
    #[test]
    fn restart_matches_filter() {
        let mut random = Random(0x92c3_a73d_c567_9510);
        let coef = std::array::from_fn(|_| random.below(512) as i16 - 256);
        let mut rows = Rows([[0; LAGS]; 16]);
        rows.fill(&coef);
        let out: Vec<u8> = (0..MAX_CHANNELS * WINDOW / 8).map(|_| random.next() as u8).collect();
        for start in [0, WINDOW] {
            for ch in 0..MAX_CHANNELS {
                let mut sums = [123; LAGS];
                rows.restart(&mut sums, &out, MAX_CHANNELS, ch, start);
                for (step, sum) in sums.iter().enumerate() {
                    let mut want = 0;
                    for lag in NEAR.max(step + GROUP)..LAGS {
                        let back = lag - step;
                        let byte = if start == 0 { 0xaa } else { out[((start - 1 - back) / 8) * MAX_CHANNELS + ch] };
                        want += if byte & (1 << (back % 8)) == 0 { -coef[lag] } else { coef[lag] };
                    }
                    assert_eq!(*sum, want, "start {start}, channel {ch}, step {step}");
                }
            }
        }
    }

    /// Mix short and full filters in a single batch. Reuse the decoders while
    /// switching between constant probabilities, one varying lane, and all varying.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn filter_lengths_and_constant_tables() {
        let mut random = Random(0xf039_db29_33b2_81c7);
        for channels in 1..=MAX_CHANNELS {
            let mut one = DstDecoder::new(channels, 300);
            let mut together = [DstFrames::new(channels, 300), DstFrames::new(channels, 300)];
            if let Some(many) = &mut together[1].workers[0].many {
                many.wide = false;
            }
            let orders = [1, 16, 17, 31, 32, 33, 63, 64, 65, 95, 96, 97, 127, 128, 15, 2];
            for (offset, varying) in [(0, 8), (8, 0), (0, 1), (8, 8)] {
                let mut frames = Vec::new();
                let mut expected = Vec::new();
                for lane in 0..many::LANES {
                    let mut w = Writer::default();
                    w.put(0b111110, 6); // One segment, separate filter and table per channel.
                    for ch in 1..channels as u32 {
                        w.put(ch, log2_round_up(ch));
                    }
                    for ch in 0..channels {
                        w.put(((lane + ch) % 2) as u32, 1);
                    }
                    for ch in 0..channels {
                        let order = orders[(offset + lane + ch) % orders.len()];
                        w.put(order - 1, SIZE_CODEDPREDORDER);
                        w.put(0, 1);
                        for _ in 0..order {
                            w.put(random.next() as u32, SIZE_PREDCOEF);
                        }
                    }
                    for ch in 0..channels {
                        w.put(AC_HISMAX as u32 - 1, AC_HISBITS);
                        w.put(0, 1);
                        // When just one lane varies, leave alternate channels constant.
                        let varies = lane < varying && (varying != 1 || ch % 2 == 0);
                        for i in 0..AC_HISMAX {
                            let p = if varies { i * 2 } else { lane * 13 + ch };
                            w.put(p as u32, AC_BITS - 1);
                        }
                    }
                    w.put(0, 1);
                    w.bytes.extend((0..one.frame_bytes()).map(|_| random.next() as u8));
                    let mut want = vec![0; one.frame_bytes()];
                    one.decode_with(&w.bytes, &mut want, Tier::Plain).unwrap();
                    let mut got = vec![0; one.frame_bytes()];
                    one.decode(&w.bytes, &mut got).unwrap();
                    assert!(got == want, "single frame, {channels} channels, lane {lane}");
                    expected.push(want);
                    frames.push(w.bytes);
                }
                for batch in &mut together {
                    for (got, want) in batch.decode(&frames).into_iter().zip(&expected) {
                        assert!(&got.unwrap() == want, "batch, {channels} channels, {varying} varying");
                    }
                }
            }
        }
    }

    /// Switching only the probability table must leave the filter's sums valid
    /// even when a short filter reuses the previous frame's storage.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn probability_change_with_short_filter() {
        let mut random = Random(0xe27b_9ea6_1704_b64d);
        let mut one = DstDecoder::new(1, 256);
        let mut together = [DstFrames::new(1, 256), DstFrames::new(1, 256)];
        if let Some(many) = &mut together[1].workers[0].many {
            many.wide = false;
        }
        for order in [128, 16] {
            let mut w = Writer::default();
            w.put(0b101110, 6); // One filter segment, two probability segments.
            let width = log2_round_up(256 - MIN_PSEG_LEN / 8);
            w.put(1, width);
            w.put(16, width);
            w.put(0b101110, 6); // End segments, map tables 0 and 1, no lead-in.
            w.put(order - 1, SIZE_CODEDPREDORDER);
            w.put(0, 1);
            for _ in 0..order {
                w.put(random.next() as u32, SIZE_PREDCOEF);
            }
            w.put(0, AC_HISBITS); // Constant, then a table with two different entries.
            w.put(1, AC_HISBITS);
            w.put(0, 1);
            w.put(0, AC_BITS - 1);
            w.put(127, AC_BITS - 1);
            w.put(0, 1);
            w.bytes.extend((0..256).map(|_| random.next() as u8));
            let mut expected = vec![0; 256];
            one.decode_with(&w.bytes, &mut expected, Tier::Plain).unwrap();
            for batch in &mut together {
                for got in batch.decode(&[&w.bytes; many::LANES]) {
                    assert!(got.unwrap() == expected, "order {order}");
                }
            }
        }
    }

    /// Every way of running the bit loop that this CPU has gives the same bits, and they
    /// match the fixed checksums in `GOLDEN`.
    #[test]
    fn tiers_agree() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        // Long enough for the sample window to move several times.
        let sums = decode_all(300, |channels| random_frame(channels, &mut random));
        assert_eq!(sums, GOLDEN, "{sums:#018x?}");
    }

    /// The same for frames in segments, against `GOLDEN_SEGMENTED`.
    #[test]
    fn tiers_agree_on_segments() {
        let mut random = Random(0xd1b5_4a32_d192_ed03);
        let sums = decode_all(1200, |channels| random_segmented_frame(channels, 1200, &mut random));
        assert_eq!(sums, GOLDEN_SEGMENTED, "{sums:#018x?}");
    }

    /// Frames decoded several at a time come out as they do one by one, whatever they are: in
    /// segments or not, cut short, too long, plain DSD or nonsense.
    #[test]
    fn together_as_one_by_one() {
        let mut random = Random(0x6a09_e667_f3bc_c909);
        for channels in 1..=MAX_CHANNELS {
            let frame_len = 1200;
            let mut one = DstDecoder::new(channels, frame_len);
            let mut together = [DstFrames::new(channels, frame_len), DstFrames::new(channels, frame_len)];
            #[cfg(target_arch = "x86_64")]
            if let Some(many) = &mut together[1].workers[0].many {
                many.wide = false;
            }
            let mut refused = 0;
            for round in 0..80 {
                let count = 1 + random.below(12);
                let together = &mut together[round % 2];
                let frames: Vec<Vec<u8>> = (0..count).map(|_| {
                    let mut frame = match random.below(3) {
                        0 => random_frame(channels, &mut random),
                        _ => random_segmented_frame(channels, frame_len as u32, &mut random),
                    };
                    match random.below(12) {
                        0 => frame.truncate(random.below(frame.len() as u64 + 1) as usize),
                        1 => frame.extend(std::iter::repeat_n(0xff, 3000)),
                        2 => frame = (0..random.below(300)).map(|_| random.next() as u8 | 0x80).collect(),
                        3 => frame = std::iter::once(0).chain((0..frame_len * channels).map(|_| random.next() as u8)).collect(),
                        4 => {}
                        _ => frame.extend((0..frame_len * channels).map(|_| random.next() as u8)),
                    }
                    frame
                }).collect();
                for (nr, (frame, got)) in frames.iter().zip(together.decode(&frames)).enumerate() {
                    let mut want = vec![0; one.frame_bytes()];
                    match (one.decode_with(frame, &mut want, Tier::Plain), got) {
                        (Ok(()), Ok(got)) => assert!(want == got, "frame {nr} of {count} differs, {channels} channels"),
                        (Err(want), Err(got)) => {
                            assert_eq!(want.to_string(), got.to_string());
                            refused += 1;
                        }
                        (want, got) => panic!("{want:?}, but together {:?}", got.map(|_| ())),
                    }
                }
            }
            assert!(refused > 0);
        }
    }

    /// What `tiers_agree` decodes its frames to, for one to six channels. These must not
    /// change when the decoder does.
    const GOLDEN: [u64; MAX_CHANNELS] =
        [0xe3bb3ca30a11c77a, 0x6e85039a24dea9ea, 0x79457116e4f4c059, 0xbe524990ce839520, 0x9d4accb6309a2394, 0x9d43769529b73f32];
    /// Likewise for `tiers_agree_on_segments`.
    const GOLDEN_SEGMENTED: [u64; MAX_CHANNELS] =
        [0xf43b80356ca196c3, 0x2dbce3b2c7ffe974, 0xab420f9c182a94b1, 0xaefd92d820ac8938, 0xec80e42f4899184d, 0xeb2f8c91f07a4481];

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
