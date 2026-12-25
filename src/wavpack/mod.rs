//! Native codec for integer PCM and DSD, based on WavPack 5.9.0, open_utils.c and unpack.c.
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
/// Compiles a function a second time for processors with AVX2.
macro_rules! compiled {
    ($(#[$doc:meta])* fn $name:ident($($arg:ident: $ty:ty),*) $(-> $ret:ty)? as $plain:ident $(::<$n:literal>)?) => {
        $(#[$doc])*
        fn $name($($arg: $ty),*) $(-> $ret)? {
            #[cfg(target_arch = "x86_64")]
            if crate::wavpack::x86::avx2() {
                #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
                unsafe fn fast($($arg: $ty),*) $(-> $ret)? {
                    $plain$(::<$n>)?($($arg),*)
                }
                // SAFETY: the processor has what it is compiled for.
                return unsafe { fast($($arg),*) };
            }
            $plain$(::<$n>)?($($arg),*)
        }
    };
}

mod dsd;
mod encode;
mod hybrid;
mod search;
mod shaping;
mod specs;
pub use dsd::Encoder as DsdEncoder;
pub use encode::Encoder;
mod predict;
mod wave;
#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "arm")]
mod arm32;
#[cfg(target_arch = "x86_64")]
mod x86;
mod words;
use crate::{decode::PcmFormat, vfs::File};
use anyhow::{ensure, Context, Result};
use predict::Pass;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use words::{Bits, Words};

const RATES: [u32; 15] = [
    6000, 8000, 9600, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000,
    192000,
];
const MONO: u32 = 4;
const HYBRID: u32 = 8;
const JOINT: u32 = 16;
const CROSS: u32 = 32;

const FLOAT: u32 = 128;
const INT32: u32 = 256;
const FIRST: u32 = 0x800;
const LAST: u32 = 0x1000;
const CHECKSUM: u32 = 0x10000000;

const FALSE_STEREO: u32 = 0x40000000;
const DSD: u32 = 0x80000000;

fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (x, rest) = src.split_at_checked(n).context("truncated WavPack data")?;
    *src = rest;
    Ok(x)
}
fn short(src: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_le_bytes(take(src, 2)?.try_into()?))
}
fn le(data: &[u8]) -> u32 {
    data.iter().rev().fold(0, |v, &b| (v << 8) | b as u32)
}

/// One step of the checksum WavPack uses everywhere: three times the sum, plus a value.
fn sum3(sum: u32, values: impl Iterator<Item = u32>) -> u32 {
    values.fold(sum, |s, v| s.wrapping_mul(3).wrapping_add(v))
}
/// `sum3` over little-endian 16-bit words, eight at a time so that no step waits for the last.
fn sum_words(mut sum: u32, bytes: &[u8]) -> u32 {
    let mut groups = bytes.chunks_exact(16);
    for g in &mut groups {
        let mut part = 0u32;
        for (w, power) in g.chunks_exact(2).zip([2187u32, 729, 243, 81, 27, 9, 3, 1]) {
            part = part.wrapping_add(u16::from_le_bytes([w[0], w[1]]) as u32 * power);
        }
        sum = sum.wrapping_mul(6561).wrapping_add(part);
    }
    sum3(sum, groups.remainder().chunks_exact(2).map(le))
}
/// `sum3` over the first `N` channels of whole frames, eight frames at a time.
fn sum_frames<const N: usize>(mut sum: u32, frames: &[[i32; 2]]) -> u32 {
    // What a frame adds, and what the sum is multiplied by on the way.
    let value = |v: &[i32; 2]| match N {
        1 => v[0] as u32,
        _ => (v[0] as u32).wrapping_mul(3).wrapping_add(v[1] as u32),
    };
    let (step, power) = (3u32.pow(N as u32), 3u32.wrapping_pow(8 * N as u32));
    let (groups, rest) = frames.as_chunks::<8>();
    for g in groups {
        let mut part = 0u32;
        let mut weight = 1u32;
        for v in g.iter().rev() {
            part = part.wrapping_add(value(v).wrapping_mul(weight));
            weight = weight.wrapping_mul(step);
        }
        sum = sum.wrapping_mul(power).wrapping_add(part);
    }
    rest.iter().fold(sum, |s, v| s.wrapping_mul(step).wrapping_add(value(v)))
}

#[derive(Clone)]
struct Header {
    raw: [u8; 32],
    size: usize,
    index: u64,
    frames: usize,
    flags: u32,
    crc: u32,
}
/// Where the first block mark in `file` is from `from` on, or without one before `end` how far it
/// was looked for, and whether there is one.
fn mark(file: &mut File, from: u64, end: u64) -> Result<(u64, bool)> {
    let mut at = from;
    file.seek(SeekFrom::Start(from))?;
    let mut window = Vec::with_capacity(1 << 16);
    while at < end {
        // The last three bytes stay: a mark may lie across two reads.
        let kept = window.len();
        if file.take((1 << 16) - kept as u64).read_to_end(&mut window)? == 0 {
            return Ok((at + kept as u64, false));
        }
        if let Some(i) = window.windows(4).position(|w| w == b"wvpk") {
            at += i as u64;
            return Ok((at, at < end));
        }
        let done = window.len().saturating_sub(3);
        at += done as u64;
        window.drain(..done);
    }
    Ok((at, false))
}

impl Header {
    /// The header at the file's position; None at the end of the audio.
    fn read(file: &mut File) -> Result<Option<Self>> {
        let mut raw = [0; 32];
        if file.read(&mut raw[..1])? == 0 {
            return Ok(None);
        }
        file.read_exact(&mut raw[1..4])?;
        if &raw[..4] == b"APET" || &raw[..3] == b"TAG" {
            return Ok(None);
        }
        file.read_exact(&mut raw[4..])?;
        Self::parse(raw).map(Some)
    }
    fn parse(raw: [u8; 32]) -> Result<Self> {
        ensure!(&raw[..4] == b"wvpk", "missing WavPack block");
        let size = le(&raw[4..8]) as usize;
        ensure!(
            (24..=16 * 1024 * 1024).contains(&size) && size % 2 == 0,
            "invalid WavPack block length"
        );
        ensure!(
            (0x402..=0x410).contains(&le(&raw[8..10])),
            "unsupported WavPack version"
        );
        let frames = le(&raw[20..24]) as usize;
        ensure!(frames <= 1_048_576, "oversized WavPack block");
        Ok(Self {
            raw,
            size: size - 24,
            index: le(&raw[16..20]) as u64 + ((raw[10] as u64) << 32),
            frames,
            flags: le(&raw[24..28]),
            crc: le(&raw[28..]),
        })
    }
    fn total(&self) -> Option<u64> {
        let total = le(&self.raw[12..16]);
        (total != u32::MAX).then_some(total as u64 + self.raw[11] as u64 * u32::MAX as u64)
    }
    fn channels(&self) -> usize {
        if self.flags & MONO != 0 {
            1
        } else {
            2
        }
    }
}

struct Block {
    h: Header,
    /// Where it starts in the file.
    start: u64,
    data: Vec<u8>,
    /// Each field's place in `data`, by number.
    fields: [(u32, u32); 64],
    /// Its DSD, where that was decoded with other blocks' and is as the checksum says.
    dsd: Option<Vec<u8>>,
}
impl Block {
    fn read(file: &mut File, start: u64) -> Result<Option<Self>> {
        let Some(h) = Header::read(file)? else {
            return Ok(None);
        };
        // The bitstream is read eight bytes at a time.
        let mut data = vec![0; h.size + words::SLACK];
        file.read_exact(&mut data[..h.size])?;
        let fields = Self::parse(&h, &data[..h.size])?;
        Ok(Some(Self { h, start, data, fields, dsd: None }))
    }
    fn end(&self) -> u64 {
        self.start + 32 + self.h.size as u64
    }
    /// How many channels it holds the audio of.
    fn coded(&self) -> usize {
        if self.h.flags & (MONO | FALSE_STEREO) != 0 { 1 } else { 2 }
    }
    fn field(&self, id: usize) -> &[u8] {
        let (at, len) = self.fields[id];
        &self.data[at as usize..(at + len) as usize]
    }
    /// A field that is a bitstream, with the bytes that must be readable after it.
    fn bits(&self, id: usize) -> &[u8] {
        let (at, len) = self.fields[id];
        &self.data[at as usize..(at + len) as usize + words::SLACK]
    }
    fn parse(h: &Header, data: &[u8]) -> Result<[(u32, u32); 64]> {
        let mut fields = [(0, 0); 64];
        let mut rest = data;
        let mut checked = false;
        while !rest.is_empty() {
            let offset = data.len() - rest.len();
            let tag = take(&mut rest, 1)?[0];
            let len = le(take(&mut rest, if tag & 128 != 0 { 3 } else { 1 })?) as usize * 2;
            let size = len
                .checked_sub(((tag >> 6) & 1) as usize)
                .context("invalid metadata length")?;
            let at = data.len() - rest.len();
            let bytes = &take(&mut rest, len)?[..size];
            let id = (tag & 63) as usize;
            ensure!(id <= 14 || id >= 32, "unknown mandatory WavPack field");
            if id == 0x2f {
                let mut sum = sum_words(sum_words(u32::MAX, &h.raw), &data[..offset]);
                if size == 2 {
                    sum = (sum ^ (sum >> 16)) & 65535;
                }
                ensure!(
                    matches!(size, 2 | 4) && sum == le(bytes) && rest.is_empty(),
                    "WavPack block checksum mismatch"
                );
                checked = true;
            }
            fields[id] = (at as u32, size as u32);
        }
        ensure!(checked || h.flags & CHECKSUM == 0, "missing WavPack checksum");
        Ok(fields)
    }
}

// Undo the predictors over a small batch at a time, all in one loop where the processor can
// (`Pass::chain`). History carries across batches, and a batch is a multiple of 8 frames, so the
// delay ring starts each one in order.
fn unpack<const N: usize>(
    words: &mut Words<'_>,
    passes: &mut [Pass],
    h: &Header,
    out: &mut [i32],
    stride: usize,
) -> Result<u32> {
    let mut crc = u32::MAX;
    const BATCH: usize = 2048;
    const _: () = assert!(BATCH % 8 == 0);
    let mut buffer = [[0; 2]; BATCH];
    for start in (0..h.frames).step_by(buffer.len()) {
        let len = buffer.len().min(h.frames - start);
        let batch = &mut buffer[..len];
        words.read::<N>(batch)?;
        Pass::chain::<false>(passes, batch, N, None);
        if h.flags & JOINT != 0 {
            for pair in batch.iter_mut() {
                pair[1] = pair[1].wrapping_sub(pair[0] >> 1);
                pair[0] = pair[0].wrapping_add(pair[1]);
            }
        }
        crc = sum_frames::<N>(crc, batch);
        let out = &mut out[start * stride..];
        if N == 2 && stride == 2 {
            out[..2 * len].copy_from_slice(batch.as_flattened());
        } else {
            for (out, x) in out.chunks_mut(stride).zip(batch.iter()) {
                out[..N].copy_from_slice(&x[..N]);
            }
        }
    }
    Ok(crc)
}

/// Decodes a block of PCM into its channels' places in `out`. A hybrid one needs `rest`, its block
/// of the correction file, to be lossless.
fn decode_block(main: &Block, rest: Option<&Block>, out: &mut [i32], stride: usize) -> Result<()> {
    let h = &main.h;
    let f = h.flags;
    let n = main.coded();
    let mut fields: [&[u8]; 64] = std::array::from_fn(|i| main.field(i));
    let mut errors = [0; 2];
    if f & HYBRID != 0 && h.raw[8..10] == [2, 4] {
        // The first version had the noise shaping's state here.
        for e in &mut errors[..n] {
            *e = words::sample(&mut fields[4])?;
        }
    }
    let mut passes = Pass::parse(n, fields[2], fields[3], fields[4])?;
    let mut words = Words::new(n, fields[5], main.bits(10))?;
    let crc = if f & HYBRID != 0 {
        let mut rate = hybrid::Rate::read(n, f, fields[6])?;
        let rest = rest
            .map(|b| {
                fields[12] = b.field(12);
                fields[44] = b.field(44);
                anyhow::Ok(hybrid::Rest {
                    words: if b.field(11).is_empty() { None } else { Some(Words::new(0, &[], b.bits(11))?) },
                    shape: if f & hybrid::SHAPED != 0 { hybrid::Shape::read(n, b.field(7), errors)? } else { Default::default() },
                })
            })
            .transpose()?;
        let unpack = if n == 1 { hybrid::unpack::<1> } else { hybrid::unpack::<2> };
        unpack(&mut words, &mut rate, rest, &mut passes, f, h.frames, out, stride)?
    } else if n == 1 {
        unpack::<1>(&mut words, &mut passes, h, out, stride)?
    } else {
        unpack::<2>(&mut words, &mut passes, h, out, stride)?
    };
    ensure!(
        crc == rest.map_or(h.crc, |b| b.h.crc),
        "WavPack PCM checksum mismatch at sample {}",
        h.index
    );
    let shift = (f >> 13) & 31;
    let bits = ((f & 3) + 1) * 8;
    let info = if f & INT32 != 0 {
        <[u8; 4]>::try_from(fields[9])?.map(|x| (x & 31) as u32)
    } else {
        [0; 4]
    };
    if f & HYBRID != 0 && rest.is_none() {
        let out = &mut out[..h.frames * stride - (stride - h.channels())];
        hybrid::finish(out, n, stride, bits / 8, shift, info);
        if f & FALSE_STEREO != 0 {
            out.chunks_mut(stride).for_each(|v| v[1] = v[0]);
        }
        return Ok(());
    }
    let [sent, zeros, ones, dups] = info;
    let new = !fields[44].is_empty();
    let mut ext = fields[if new { 44 } else { 12 }];
    let expected = if ext.is_empty() {
        None
    } else {
        Some(le(take(&mut ext, 4)?))
    };
    let mut extra = Bits::new(ext);
    let width = if new { extra.get(5)? } else { 0 };
    let mut crc_x = u32::MAX;
    ensure!(
        sent == 0 || expected.is_some(),
        "missing WavPack extended samples"
    );
    ensure!(shift < bits, "invalid WavPack sample shift");
    if f & (FALSE_STEREO | INT32) == 0 && expected.is_none() && stride == n {
        for v in &mut out[..h.frames * n] {
            *v <<= 32 - bits + shift;
        }
        return Ok(());
    }
    if f & INT32 == 0 && expected.is_none() {
        // Only the shift, for channels among others.
        for frame in out[..h.frames * stride - (stride - h.channels())].chunks_mut(stride) {
            for v in &mut frame[..n] {
                *v <<= 32 - bits + shift;
            }
            if f & FALSE_STEREO != 0 {
                frame[1] = frame[0];
            }
        }
        return Ok(());
    }
    for i in 0..h.frames {
        let offset = i * stride;
        for v in &mut out[offset..offset + n] {
            let mut x = *v;
            if expected.is_some() && sent != 0 {
                let used = 32 - (x ^ (x >> 31)).leading_zeros();
                let read = if width == 0 {
                    sent
                } else {
                    sent.min(width.saturating_sub(used))
                };
                x = ((x << read) | extra.get(read)? as i32) << (sent - read);
            }
            if zeros != 0 {
                x <<= zeros;
            } else if ones != 0 {
                x = !(!x << ones);
            } else if dups != 0 {
                let bit = x & 1;
                x = (x.wrapping_add(bit) << dups).wrapping_sub(bit);
            }
            if expected.is_some() {
                crc_x = crc_x
                    .wrapping_mul(9)
                    .wrapping_add((x as u32 & 65535) * 3 + ((x as u32) >> 16));
            }

            *v = x << (32 - bits + shift);
        }
        if f & FALSE_STEREO != 0 {
            out[offset + 1] = out[offset];
        }
    }
    ensure!(
        expected.is_none_or(|v| v == crc_x),
        "WavPack extended sample checksum mismatch"
    );
    Ok(())
}

// WavPack hashes the original little-endian samples, unsigned for 8-bit WAV.
fn pcm_bytes(pcm: &[i32], bytes: usize, raw: &mut Vec<u8>) {
    // A fixed width lets the compiler pack each sample without a variable-size copy.
    match bytes {
        1 => pack_pcm::<1>(pcm, raw),
        2 => pack_pcm::<2>(pcm, raw),
        3 => pack_pcm::<3>(pcm, raw),
        4 => pack_pcm::<4>(pcm, raw),
        _ => unreachable!(),
    }
}
fn pack_pcm<const BYTES: usize>(pcm: &[i32], raw: &mut Vec<u8>) {
    raw.resize(pcm.len() * BYTES, 0);
    for (dest, v) in raw.chunks_exact_mut(BYTES).zip(pcm) {
        if BYTES == 1 {
            dest[0] = (v >> 24) as u8 ^ 128;
        } else {
            dest.copy_from_slice(&v.to_le_bytes()[4 - BYTES..]);
        }
    }
}

/// Eight samples of DSD that are silence.
pub const DSD_SILENCE: u8 = 0x69;

/// Decodes a block of DSD into its channels' places in `out`.
fn decode_dsd(b: &Block, out: &mut [u8], stride: usize, plain: &mut Vec<u8>) -> Result<()> {
    let h = &b.h;
    let n = b.coded();
    let whole = n == stride;
    if b.dsd.is_none() {
        plain.clear();
        plain.resize(if whole { 0 } else { h.frames * n }, 0);
        let dest = if whole { &mut out[..h.frames * n] } else { &mut plain[..] };
        let crc = dsd::read(b.field(dsd::AUDIO), dest, n)?;
        ensure!(crc == h.crc, "WavPack DSD checksum mismatch at byte {}", h.index);
    } else if let (true, Some(done)) = (whole, &b.dsd) {
        out[..h.frames * n].copy_from_slice(done);
    }
    if !whole {
        let second = if n == 2 { 1 } else { 0 };
        let plain = b.dsd.as_ref().unwrap_or(plain);
        for (out, v) in out.chunks_mut(stride).zip(plain.chunks_exact(n)) {
            out[0] = v[0];
            if h.channels() == 2 {
                out[1] = v[second];
            }
        }
    }
    Ok(())
}

/// Where a file's correction file would be: beside it, with a `c` more to its name.
pub fn correction(path: &str) -> String {
    format!("{path}{}", if path.ends_with('V') { 'C' } else { 'c' })
}

/// The correction file beside a .wv file, where there is one.
pub fn existing_correction(path: &str) -> Option<String> {
    path.to_ascii_lowercase().ends_with(".wv").then(|| correction(path)).filter(|c| crate::vfs::exists(c))
}

/// A correction file being read, along with its .wv file.
struct Correction {
    file: File,
    /// Where its next block should be.
    pos: u64,
    /// A block that was read, for one still to come.
    held: Option<Block>,
}
impl Correction {
    fn open(path: &str) -> Option<Self> {
        let file = File::open(correction(path)).ok()?;
        Some(Self { file, pos: 0, held: None })
    }
    /// The block that goes with the one that has the header `h`.
    fn matching(&mut self, h: &Header) -> Option<Block> {
        // Several streams' blocks have the same number: they come in order, the first and the
        // last of them marked.
        let order = |h: &Header| (h.flags & LAST != 0) as i32 - (h.flags & FIRST != 0) as i32;
        loop {
            let b = match self.held.take() {
                Some(b) => b,
                None => {
                    let read = self.file.seek(SeekFrom::Start(self.pos)).map_err(Into::into).and_then(|_| Block::read(&mut self.file, self.pos));
                    match read {
                        Ok(b) => b?,
                        Err(_) => {
                            let found;
                            (self.pos, found) = mark(&mut self.file, self.pos + 4, u64::MAX).ok()?;
                            if !found {
                                return None;
                            }
                            continue;
                        }
                    }
                }
            };
            self.pos = b.end();
            if b.h.frames == 0 || b.h.index < h.index {
                continue;
            }
            let same = b.h.index == h.index && b.h.frames == h.frames;
            if same && b.h.flags == h.flags {
                return Some(b);
            }
            if !(same && order(&b.h) < order(h)) {
                self.held = Some(b);
                return None;
            }
        }
    }
    /// Goes to somewhere before the blocks with the number `index`.
    fn seek(&mut self, index: u64) -> Result<()> {
        self.held = None;
        let (mut low, mut high) = (0, self.file.seek(SeekFrom::End(0))?);
        while high - low > 1 << 18 {
            let middle = low + (high - low) / 2;
            // Its first block from there on that has any audio.
            let mut at = middle;
            let found = loop {
                let (start, true) = mark(&mut self.file, at, high)? else { break None };
                self.file.seek(SeekFrom::Start(start))?;
                match Header::read(&mut self.file) {
                    Ok(Some(h)) if h.frames != 0 => break Some((start, h.index)),
                    _ => at = start + 4,
                }
            };
            match found {
                Some((start, number)) if number < index => low = start,
                _ => high = middle,
            }
        }
        self.pos = low;
        Ok(())
    }
}

/// Silence for lost audio is given in pieces of at most this many frames.
const SILENCE: u64 = 65_536;

/// Damage is passed over: what was lost is silence, so that everything after it keeps its time.
pub struct Decoder {
    file: File,
    pub fmt: PcmFormat,
    pub data: Vec<i32>,
    /// Whether the audio is DSD. It is then in `dsd`, not `data`: bytes of eight samples, the
    /// first in the highest bit, from each channel in turn. A frame is a byte from each, and
    /// `fmt.rate` counts those.
    pub is_dsd: bool,
    pub dsd: Vec<u8>,
    /// A stream's DSD on its way to `dsd`.
    plain: Vec<u8>,
    /// The file's own number for its first frame: not 0 when it was cut from a longer one.
    first: u64,
    total: Option<u64>,
    /// The frame the next block should start with, counted from `first`.
    next: u64,
    at: u64,
    /// Where in the file the next block should be.
    pos: u64,
    pending: Option<Block>,
    /// Blocks that were read ahead, to decode them with those before them.
    ahead: VecDeque<Block>,
    /// One for each thread.
    pools: Vec<dsd::Pool>,
    /// How many threads have work the next time. It grows from one, so that sound comes soon after a seek.
    busy: usize,
    skip: usize,
    /// Frames at which something was wrong since `damage` was last called.
    damaged: Vec<u64>,
    pub(super) storage: u32,
    /// Whether the audio is lossy, but for what the correction file gives back.
    hybrid: bool,
    correction: Option<Correction>,
}

impl Decoder {
    /// None for what this decoder doesn't do (floating point, versions before 4).
    pub fn open(path: &str) -> Result<Option<Self>> {
        let mut file = File::open(path)?;
        let mut magic = [0; 4];
        if file.read_exact(&mut magic).is_err() || &magic != b"wvpk" {
            return Ok(None);
        }
        file.rewind()?;
        let fmt = PcmFormat {
            rate: 0,
            channels: 0,
            bits: 0,
            chmap: Vec::new(),
            spdif: None,
        };
        let mut d = Self {
            file,
            fmt,
            data: Vec::new(),
            is_dsd: false,
            dsd: Vec::new(),
            plain: Vec::new(),
            first: 0,
            total: None,
            next: 0,
            at: 0,
            pos: 0,
            pending: None,
            ahead: VecDeque::new(),
            pools: vec![Default::default()],
            busy: 1,
            skip: 0,
            damaged: Vec::new(),
            storage: 0,
            hybrid: false,
            correction: None,
        };
        // Whatever comes first says what the file is.
        let block = loop {
            let b = d.block()?.context("no WavPack audio")?;
            if b.h.flags & FLOAT != 0 {
                return Ok(None);
            }
            if b.h.frames != 0 && b.h.flags & FIRST != 0 {
                break b;
            }
        };
        let h = &block.h;
        d.fmt.rate = RATES
            .get(((h.flags >> 23) & 15) as usize)
            .copied()
            .unwrap_or_else(|| le(block.field(39)));
        d.is_dsd = h.flags & DSD != 0;
        let mut most = 1_536_000;
        if d.is_dsd {
            let times = dsd::multiplier(block.field(dsd::AUDIO)).context("invalid DSD rate")?;
            d.fmt.rate = d.fmt.rate.saturating_mul(times);
            // DSD1024, of either family.
            most = 6_144_000;
        }
        ensure!(
            d.fmt.rate != 0 && d.fmt.rate <= most,
            "invalid WavPack sample rate"
        );
        let (channels, mask) = match block.field(13) {
            [] if h.flags & LAST != 0 => (h.channels(), if h.channels() == 1 { 4 } else { 3 }),
            [ch, rest @ ..] if rest.len() <= 4 => (*ch as usize, le(rest)),
            [ch, _, high, rest @ ..] if rest.len() <= 4 => {
                (1 + *ch as usize + ((*high as usize & 15) << 8), le(rest))
            }
            _ => return Ok(None),
        };
        if !(1..=32).contains(&channels) {
            return Ok(None);
        }
        // Channels beyond those the mask names have no speaker: -1, as FFmpeg's WAV reader
        // gives them.
        let named = (0..32).filter(|i| mask >> i & 1 != 0);
        d.fmt.chmap = named.chain(std::iter::repeat(-1)).take(channels).collect();
        d.fmt.channels = channels as u16;
        d.hybrid = h.flags & HYBRID != 0 && !d.is_dsd;
        if d.hybrid {
            // One that doesn't belong to this file is as good as none.
            d.correction = Correction::open(path).and_then(|mut c| {
                let b = c.matching(h)?;
                c.held = Some(b);
                Some(c)
            });
        }
        d.storage = (h.flags & 3) + 1;
        d.fmt.bits = if d.is_dsd { 1 } else { (d.storage.max(2) * 8) as u8 };
        d.total = h.total().filter(|_| h.index == 0);
        // A first block with a number is a cut file's, unless the blocks before it were lost.
        if d.damaged.is_empty() || h.index > d.furthest() {
            d.first = h.index;
        }
        d.pending = Some(block);
        Ok(Some(d))
    }
    /// Use this many threads for DSD.
    pub fn spread(&mut self, threads: usize) {
        self.pools.resize_with(threads.max(1), Default::default);
    }
    pub fn duration(&self) -> Option<f64> {
        self.total.map(|n| n as f64 / self.fmt.rate as f64)
    }
    /// Whether this is what was encoded: not for hybrid files without their correction file.
    pub fn is_lossless(&self) -> bool {
        !self.hybrid || self.correction.is_some()
    }
    /// All frames of the file, when it says.
    pub fn frames(&self) -> Option<u64> {
        self.total
    }
    pub fn at(&self) -> f64 {
        self.at as f64 / self.fmt.rate as f64
    }
    /// Where damage was passed over since the last call, in seconds.
    pub fn damage(&mut self) -> Vec<f64> {
        let mut places = std::mem::take(&mut self.damaged);
        places.dedup();
        places.into_iter().map(|n| n as f64 / self.fmt.rate as f64).collect()
    }
    /// The most frames that can be missing between two blocks, which a damaged number exceeds.
    fn furthest(&self) -> u64 {
        self.total.map_or(self.fmt.rate as u64 * 600, |t| t.saturating_sub(self.next))
    }

    /// Notes damage. A file that can't be read is not damage, but an error.
    fn lost(&mut self, e: anyhow::Error) -> Result<()> {
        match e.downcast_ref::<std::io::Error>() {
            Some(io) if io.kind() != std::io::ErrorKind::UnexpectedEof => Err(e),
            _ => {
                self.damaged.push(self.next);
                Ok(())
            }
        }
    }
    /// The block at `pos`, which may have been read ahead.
    fn block_here(&mut self) -> Result<Option<Block>> {
        while let Some(b) = self.ahead.pop_front() {
            if b.start == self.pos {
                return Ok(Some(b));
            }
            // After damage or a seek the next block is elsewhere.
            if b.start > self.pos {
                self.ahead.clear();
            }
        }
        self.file.seek(SeekFrom::Start(self.pos))?;
        Block::read(&mut self.file, self.pos)
    }
    /// Decodes a block of DSD together with some that come after it, where that is faster. Whatever
    /// is wrong with any of them comes out when it is that one's turn.
    fn unpack_ahead(&mut self, b: &mut Block) {
        /// Far more than any file's blocks are, in bytes.
        const MOST: usize = 1 << 19;
        let n = b.coded();
        let lot = dsd::together(b.field(dsd::AUDIO), n);
        let together = lot * self.busy;
        self.busy = (self.busy * 2).min(self.pools.len());
        let fits = |o: &Block| o.dsd.is_none() && o.h.frames > 0 && o.h.frames * o.coded() <= MOST && o.h.flags & DSD != 0;
        if together == 1 || !fits(b) {
            return;
        }
        let mode = b.field(dsd::AUDIO)[1];
        let alike = |o: &Block| fits(o) && o.coded() == n && o.field(dsd::AUDIO).get(1) == Some(&mode);
        // With several streams there are others between them.
        let most = together * self.fmt.channels as usize;
        let mut found = self.ahead.iter().filter(|o| alike(o)).count();
        let mut end = self.ahead.back().map_or(b.end(), Block::end);
        while found + 1 < together && self.ahead.len() < most {
            let next = self.file.seek(SeekFrom::Start(end)).ok().and_then(|_| Block::read(&mut self.file, end).ok()?);
            let Some(next) = next else { break };
            end = next.end();
            found += alike(&next) as usize;
            self.ahead.push_back(next);
        }
        let mut blocks: Vec<&mut Block> = std::iter::once(b).chain(self.ahead.iter_mut().filter(|o| alike(o))).take(together).collect();
        crate::spread::spread(&mut self.pools, blocks.chunks_mut(lot), |pool, blocks| {
            let fields: Vec<(&[u8], usize)> = blocks.iter().map(|b| (b.field(dsd::AUDIO), b.h.frames * n)).collect();
            let done = dsd::read_together(&fields, n, pool).unwrap_or_default();
            for (b, (data, crc)) in blocks.iter_mut().zip(done) {
                b.dsd = (crc == b.h.crc).then_some(data);
            }
        });
    }
    /// The next block that is whole, wherever it is.
    fn block(&mut self) -> Result<Option<Block>> {
        loop {
            match self.block_here() {
                Ok(b) => {
                    if let Some(b) = &b {
                        self.pos = b.end();
                    }
                    return Ok(b);
                }
                Err(e) => {
                    self.lost(e)?;
                    if !self.resync(self.pos + 4, u64::MAX)? {
                        return Ok(None);
                    }
                }
            }
        }
    }
    /// Moves `pos` to the first block mark from `from` on. False when there is none before `end`.
    fn resync(&mut self, from: u64, end: u64) -> Result<bool> {
        let found;
        (self.pos, found) = mark(&mut self.file, from, end)?;
        Ok(found)
    }

    pub fn read(&mut self) -> Result<bool> {
        loop {
            let b = match self.pending.take() {
                Some(b) => b,
                None => match self.block()? {
                    Some(b) => b,
                    None => return Ok(false),
                },
            };
            if b.h.frames == 0 {
                continue;
            }
            let ahead = b.h.index.checked_sub(self.first + self.next);
            let Some(ahead) = ahead.filter(|&n| n <= self.furthest()) else {
                self.damaged.push(self.next);
                continue;
            };
            // A seek into what turned out to be damaged: the silence begins where it was to go.
            let cut = (self.skip as u64).min(ahead);
            self.next += cut;
            self.skip -= cut as usize;
            let ahead = ahead - cut;
            if ahead > 0 {
                self.damaged.push(self.next);
                let frames = ahead.min(SILENCE);
                let len = frames as usize * self.fmt.channels as usize;
                self.data.clear();
                self.dsd.clear();
                if self.is_dsd {
                    self.dsd.resize(len, DSD_SILENCE);
                } else {
                    self.data.resize(len, 0);
                }
                self.at = self.next;
                self.next += frames;
                self.pending = Some(b);
                return Ok(true);
            }
            let start = b.start;
            match self.group(b) {
                Ok(frames) => {
                    let skip = self.skip.min(frames);
                    self.at = self.next + skip as u64;
                    self.next += frames as u64;
                    let skip = skip * self.fmt.channels as usize;
                    if self.is_dsd {
                        self.dsd.drain(..skip);
                    } else {
                        self.data.drain(..skip);
                    }
                    self.skip = 0;
                    return Ok(true);
                }
                Err(e) => {
                    self.lost(e)?;
                    // The block after it is wherever the next mark is: its length may be wrong.
                    if !self.resync(start + 4, u64::MAX)? {
                        return Ok(false);
                    }
                }
            }
        }
    }
    /// Decodes a block and those with the other channels of the same time into `data` or `dsd`.
    fn group(&mut self, mut b: Block) -> Result<usize> {
        let channels = self.fmt.channels as usize;
        let frames = b.h.frames;
        ensure!(
            frames * channels <= 16 * 1024 * 1024,
            "oversized WavPack channel group"
        );
        if self.is_dsd {
            self.dsd.resize(frames * channels, 0);
        } else {
            self.data.resize(frames * channels, 0);
        }
        let mut offset = 0;
        loop {
            let h = &b.h;
            ensure!(
                h.index == self.first + self.next
                    && h.frames == frames
                    && (h.flags & FIRST != 0) == (offset == 0),
                "misaligned WavPack block"
            );
            ensure!(
                h.flags & FLOAT == 0
                    && (h.flags & HYBRID != 0) == self.hybrid
                    && (h.flags & DSD != 0) == self.is_dsd
                    && (h.flags & 3) + 1 == self.storage,
                "WavPack format changed"
            );
            ensure!(
                offset + h.channels() <= channels
                    && h.flags & (MONO | FALSE_STEREO) != (MONO | FALSE_STEREO),
                "invalid WavPack channel count"
            );
            if self.is_dsd {
                self.unpack_ahead(&mut b);
                decode_dsd(&b, &mut self.dsd[offset..], channels, &mut self.plain)?;
                if let Some(done) = b.dsd.take() {
                    // To the one that has the fewest.
                    if let Some(pool) = self.pools.iter_mut().min_by_key(|p| p.held()) {
                        pool.put(done);
                    }
                }
            } else {
                let out = &mut self.data[offset..];
                let rest = self.correction.as_mut().map(|c| c.matching(&b.h));
                let exact = matches!(&rest, Some(Some(rest)) if decode_block(&b, Some(rest), out, channels).is_ok());
                if !exact {
                    // Without its corrections it is still there, if only as the .wv file has it.
                    decode_block(&b, None, out, channels)?;
                    if rest.is_some() {
                        self.damaged.push(self.next);
                    }
                }
            }
            offset += b.h.channels();
            if b.h.flags & LAST != 0 {
                break;
            }
            b = self.block_here()?.context("truncated WavPack channel group")?;
            self.pos = b.end();
        }
        ensure!(offset == channels, "missing WavPack channels");
        Ok(frames)
    }

    /// The first group from `from` on that starts before `end`, by its header alone.
    fn find(&mut self, from: u64, end: u64) -> Result<Option<Header>> {
        let mut from = from;
        while self.resync(from, end)? {
            self.file.seek(SeekFrom::Start(self.pos))?;
            match Header::read(&mut self.file) {
                Ok(Some(h))
                    if h.frames != 0
                        && h.flags & FIRST != 0
                        && h.index >= self.first
                        && self.total.is_none_or(|t| h.index - self.first < t) =>
                {
                    return Ok(Some(h));
                }
                Ok(_) => {}
                Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() != std::io::ErrorKind::UnexpectedEof) => return Err(e),
                Err(_) => {}
            }
            from = self.pos + 4;
        }
        Ok(None)
    }
    /// Halves the file down to a stretch around the target, then goes from header to header.
    /// The block that holds it is decoded from its start: predictions run on inside one only.
    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        let target = (seconds.max(0.0) * self.fmt.rate as f64).round() as u64;
        let (mut low, mut high) = (0, self.file.seek(SeekFrom::End(0))?);
        self.pending = None;
        self.ahead.clear();
        self.busy = 1;
        self.data.clear();
        self.dsd.clear();
        while high - low > 1 << 18 {
            let middle = low + (high - low) / 2;
            match self.find(middle, high)? {
                Some(h) if h.index - self.first <= target => low = self.pos,
                _ => high = middle,
            }
        }
        self.skip = 0;
        // Where there is nothing at the target, reading goes on from there with what comes next.
        self.next = target;
        let mut from = low;
        while let Some(h) = self.find(from, u64::MAX)? {
            let start = h.index - self.first;
            if start + h.frames as u64 > target {
                if start <= target {
                    self.next = start;
                    self.skip = (target - start) as usize;
                }
                break;
            }
            from = self.pos + 32 + h.size as u64;
        }
        if let Some(c) = &mut self.correction {
            c.seek(self.first + self.next)?;
        }
        Ok(())
    }
}

/// The MD5 a file holds of its samples, and how they were laid out for it.
pub struct StoredMd5 {
    pub md5: [u8; 16],
    pub order: Order,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Order {
    /// Little-endian PCM of this many bits.
    Pcm(u8),
    /// DSD as `Decoder::dsd` has it, which is a DFF's.
    Dff,
    /// DSD as in a DSF: blocks of 4096 bytes for each channel, zeros after the end, and the first
    /// sample in the lowest bit unless `msb`.
    Dsf { msb: bool },
}

/// None without an MD5, for a file this decoder doesn't take, and for one that is lossy.
pub fn stored_md5(path: &str) -> Option<StoredMd5> {
    let d = Decoder::open(path).ok()??;
    if !d.is_lossless() {
        return None;
    }
    let mut order = if d.is_dsd { Order::Dff } else { Order::Pcm(d.storage as u8 * 8) };
    let mut file = File::open(path).ok()?;
    let mut at = 0;
    while let Some(b) = Block::read(&mut file, at).ok()? {
        // The kind of file it was, and how that held its samples.
        if let (true, 0, &[_, how, ..]) = (d.is_dsd, at, b.field(42)) {
            if how & 0x40 != 0 {
                order = Order::Dsf { msb: how & 0x20 != 0 };
            }
        }
        if let Ok(md5) = b.field(if d.is_dsd { dsd::MD5 } else { 38 }).try_into() {
            return Some(StoredMd5 { md5, order });
        }
        at = b.end();
    }
    None
}

#[cfg(test)]
mod tests;
