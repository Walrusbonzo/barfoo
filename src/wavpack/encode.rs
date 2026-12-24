//! Lossless PCM block writer based on WavPack 5.9.0 pack.c and pack_utils.c.
//! Copyright (c) 1998 - 2025 David Bryant. See COPYING.WavPack.
use super::{
    search::Search,
    words::{Entropy, Writer},
    Pass, CHECKSUM, FALSE_STEREO, FIRST, INT32, JOINT, LAST, MONO,
};
use crate::flac::{Deferred, Md5};
use anyhow::{ensure, Result};
use std::fs::File;
use std::io::{BufWriter, Seek, Write};

// Preserve the WAVEFORMATEXTENSIBLE wrapper used by the converter so that
// wvunpack restores the exact sample format and channel mask.
fn wav_header(channels: u16, rate: u32, bits: u8, mask: u32, frames: u64) -> Vec<u8> {
    let block = channels as u32 * (bits as u32 / 8);
    let size = (frames * block as u64).min((u32::MAX - 60) as u64) as u32;
    let mut h = Vec::with_capacity(68);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(size + 60).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&40u32.to_le_bytes());
    h.extend_from_slice(&0xfffeu16.to_le_bytes());
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * block).to_le_bytes());
    h.extend_from_slice(&(block as u16).to_le_bytes());
    h.extend_from_slice(&(bits as u16).to_le_bytes());
    h.extend_from_slice(&22u16.to_le_bytes());
    h.extend_from_slice(&(bits as u16).to_le_bytes());
    h.extend_from_slice(&mask.to_le_bytes());
    // KSDATAFORMAT_SUBTYPE_PCM
    h.extend_from_slice(&[
        1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ]);
    h.extend_from_slice(b"data");
    h.extend_from_slice(&size.to_le_bytes());
    h
}

pub(super) fn field(block: &mut Vec<u8>, id: u8, data: &[u8]) {
    let words = data.len().div_ceil(2);
    let large = words > 255 || matches!(id, 10 | 12 | 14);
    block.push(id | ((data.len() as u8 & 1) << 6) | if large { 128 } else { 0 });
    block.extend_from_slice(&words.to_le_bytes()[..if large { 3 } else { 1 }]);
    block.extend_from_slice(data);
    if data.len() % 2 != 0 {
        block.push(0)
    }
}
#[inline(never)]
pub(super) fn seal(block: &mut Vec<u8>, total: u64) {
    let size = (block.len() - 2) as u32;
    block[4..8].copy_from_slice(&size.to_le_bytes());
    if total == 0 {
        block[12..16].fill(255);
    } else {
        block[11] = (total / u32::MAX as u64) as u8;
        block[12..16].copy_from_slice(&((total % u32::MAX as u64) as u32).to_le_bytes());
    }
    let sum = super::sum_words(u32::MAX, block);
    field(block, 47, &sum.to_le_bytes());
}
pub(super) fn header(index: u64, frames: usize, flags: u32, crc: u32) -> Vec<u8> {
    let mut b = b"wvpk".to_vec();
    for x in [
        0,
        0x410 | (((index >> 32) as u32) << 16),
        0,
        index as u32,
        frames as u32,
        flags | CHECKSUM,
        crc,
    ] {
        b.extend_from_slice(&x.to_le_bytes());
    }
    b
}

/// How many channels go into each stream: two where they are a pair of speakers, else one.
pub(super) fn pairs(layout: &[i32]) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut rest = layout;
    while !rest.is_empty() {
        let n = if matches!(
            rest,
            [0, 1, ..] | [4, 5, ..] | [6, 7, ..] | [9, 10, ..] | [12, 14, ..] | [15, 17, ..]
        ) {
            2
        } else {
            1
        };
        sizes.push(n);
        rest = &rest[n..];
    }
    sizes
}
/// What the field for the speakers holds; None for plain mono and stereo.
pub(super) fn layout_field(channels: usize, mask: u32) -> Option<Vec<u8>> {
    let usual = match channels {
        1 => 4,
        2 => 3,
        _ => u32::MAX,
    };
    (mask != usual).then(|| {
        let mut layout = vec![channels as u8];
        layout.extend_from_slice(&mask.to_le_bytes()[..(32 - mask.leading_zeros()).div_ceil(8) as usize]);
        layout
    })
}

#[derive(Default)]
struct Stream {
    channels: usize,
    passes: Vec<Pass>,
    search: Search,
    entropy: Entropy,
    joint: bool,
    shift: u32,
    mono: bool,
    /// The last block's memory.
    block: Vec<u8>,
}

// Strip redundant low bits, then store any remaining precision above
// 24 bits in a separate stream, with its own checksum.
#[inline(never)]
fn split(data: &mut [[i32; 2]], n: usize, bits: u8) -> (u32, [u8; 4], Vec<u8>) {
    let (mut mag, mut any, mut all, mut diff) = (0u32, 0u32, !0u32, 0u32);
    for frame in data.iter() {
        for &x in &frame[..n] {
            mag |= (x ^ (x >> 31)) as u32;
            any |= x as u32;
            all &= x as u32;
            diff |= (x ^ -(x & 1)) as u32;
        }
        // Once we have both LSBs and a non-duplicated bit, no low
        // bits can be stripped. Only 32-bit PCM still needs the magnitude.
        if bits <= 24 && (any & !all & (diff >> 1) & 1) != 0 {
            return (bits as u32 - 1, [0; 4], Vec::new());
        }
    }
    let mut mag = 32 - mag.leading_zeros();
    let mut info = [0; 4];
    let mut ext = Vec::new();
    if mag == 0 {
        return (0, info, ext);
    }
    let shift = if any & 1 == 0 {
        info[1] = any.trailing_zeros() as u8;
        info[1]
    } else if all & 1 != 0 {
        info[2] = all.trailing_ones() as u8;
        info[2]
    } else {
        info[3] = (diff.trailing_zeros() - 1) as u8;
        info[3]
    };
    if shift == 0 && bits <= 24 {
        return (bits as u32 - 1, info, ext);
    }
    mag -= shift as u32;
    let sent = mag.saturating_sub(23);
    info[0] = sent as u8;
    let mut writer = Writer::default();
    let mut crc = u32::MAX;
    for x in data.iter_mut().flat_map(|v| &mut v[..n]) {
        if sent != 0 {
            let v = *x as u32;
            crc = crc
                .wrapping_mul(9)
                .wrapping_add((v & 65535) * 3 + (v >> 16));
            writer.put(v >> shift, sent);
        }
        *x >>= shift as u32 + sent;
    }
    if sent != 0 {
        ext.extend_from_slice(&crc.to_le_bytes());
        ext.extend(writer.finish());
    }
    (mag - sent, info, ext)
}

impl Stream {
    #[inline(never)]
    fn pack(
        &mut self,
        data: &mut Vec<[i32; 2]>,
        mut flags: u32,
        enc: &Format,
        index: u64,
        md5: &mut Deferred,
    ) -> Vec<u8> {
        let mut n = self.channels;
        if n == 1 {
            flags |= MONO;
        } else if data.iter().all(|v| v[0] == v[1]) && data.iter().any(|v| v[0] != 0) {
            flags |= FALSE_STEREO;
            n = 1;
            for v in data.iter_mut() {
                v[1] = 0;
            }
        } else {
            flags |= 32;
        }
        let (mag, info, ext) = split(data, n, enc.bits);
        flags |= mag << 18;
        if info != [0; 4] {
            flags |= INT32;
        }
        let crc = match n {
            2 => super::sum_frames::<2>(u32::MAX, data),
            _ => super::sum_frames::<1>(u32::MAX, data),
        };
        let shift = info[1..].iter().sum::<u8>() as u32;
        let reset = self.passes.is_empty()
            || self.shift != shift
            || self.mono != (n == 1)
            || enc.bits == 32;
        self.shift = shift;
        self.mono = n == 1;
        let mut residual = None;
        if reset || enc.quality >= 4 {
            let (passes, samples, joint) = self.search.choose(data, n, enc.quality, mag, reset, md5);
            if reset || joint != self.joint || enc.quality == 5 {
                self.entropy.scan(&samples, n);
            }
            self.passes = passes;
            self.joint = joint;
            // Extra modes and 32-bit PCM train afresh on every block. Only
            // the other modes need to rerun the passes to carry state forward.
            if enc.quality >= 4 || enc.bits == 32 {
                residual = Some(samples);
            }
        }
        if self.joint {
            flags |= JOINT;
        }
        let mut b = std::mem::take(&mut self.block);
        b.clear();
        b.extend(header(index, data.len(), flags, crc));
        if index == 0 && flags & FIRST != 0 {
            field(&mut b, 40, b"wav");
            field(
                &mut b,
                33,
                &wav_header(enc.channels as u16, enc.rate, enc.bits, enc.mask, 0),
            );
        }
        let mut metadata = Pass::metadata(&mut self.passes, n);
        if let Some(samples) = residual {
            *data = samples;
        } else {
            if self.joint {
                for v in data.iter_mut() {
                    v[0] -= v[1];
                    v[1] += v[0] >> 1;
                }
            }
            let backup = (self.passes.len() > 5).then(|| (self.passes.clone(), data.clone()));
            Pass::forward_all(&mut self.passes, data, n, md5);
            if let Some((mut passes, mut input)) = backup {
                let limit = if mag >= 16 { 1 << 28 } else { 1 << 20 };
                if data.iter().flatten().any(|v| v.unsigned_abs() >= limit) {
                    passes.truncate(5);
                    metadata = Pass::metadata(&mut passes, n);
                    Pass::forward_all(&mut passes, &mut input, n, md5);
                    *data = input;
                    self.passes = passes;
                }
            }
        }
        for (i, m) in metadata.iter().enumerate() {
            field(&mut b, 2 + i as u8, m);
        }
        field(&mut b, 5, &self.entropy.metadata(n));
        if flags & INT32 != 0 {
            field(&mut b, 9, &info);
        }
        if enc.rate_code == 15 {
            field(&mut b, 39, &enc.rate.to_le_bytes()[..3]);
        }
        if flags & FIRST != 0 {
            if let Some(layout) = layout_field(enc.channels, enc.mask) {
                field(&mut b, 13, &layout);
            }
            if index == 0 {
                let mode = [2, 0, 8, 24, 8, 24][enc.quality];
                let mut config = vec![mode, 0, 8];
                if enc.quality >= 4 {
                    config[2] |= 2;
                    config.push(if enc.quality == 4 { 1 } else { 4 });
                }
                field(&mut b, 37, &config);
            }
            field(&mut b, 42, &[]);
        }
        let words = self.entropy.encode(data, n);
        field(&mut b, 10, &words);
        self.entropy.done_with(words);
        if !ext.is_empty() {
            field(&mut b, 12, &ext);
        }
        b
    }
}

struct Format {
    channels: usize,
    mask: u32,
    bits: u8,
    rate: u32,
    rate_code: u32,
    quality: usize,
}
pub struct Encoder {
    out: BufWriter<File>,
    fmt: Format,
    streams: Vec<Stream>,
    buffer: Vec<i32>,
    block: usize,
    index: u64,
    first: Vec<u8>,
    hash: Md5,
    /// A group's audio as it is hashed.
    raw: Vec<u8>,
    /// A stream's samples: kept, as fresh memory for every block costs time.
    data: Vec<[i32; 2]>,
}
impl Encoder {
    pub fn new(
        file: File,
        layout: &[i32],
        mask: u32,
        bits: u8,
        rate: u32,
        quality: usize,
    ) -> Result<Self> {
        let channels = layout.len();
        ensure!(
            (1..=32).contains(&channels)
                && matches!(bits, 8 | 16 | 24 | 32)
                && (1..=1_536_000).contains(&rate),
            "invalid WavPack format"
        );
        let streams = pairs(layout).into_iter().map(|channels| Stream { channels, ..Default::default() }).collect();
        let rate_code = super::RATES.iter().position(|&r| r == rate).unwrap_or(15) as u32;
        let mut divisor = if quality >= 2 { 2 } else { 4 };
        while rate % divisor != 0 {
            divisor -= 1;
        }
        let mut block = (rate / divisor) as usize;
        while block > 12000 && block * channels > 75000 {
            block /= 2;
        }
        while block * channels < 20000 {
            block *= 2;
        }
        Ok(Self {
            out: BufWriter::new(file),
            fmt: Format {
                channels,
                mask,
                bits,
                rate,
                rate_code,
                quality: quality.min(5),
            },
            streams,
            buffer: Vec::new(),
            block,
            index: 0,
            first: Vec::new(),
            hash: Md5::new(),
            raw: Vec::new(),
            data: Vec::new(),
        })
    }
    pub fn write(&mut self, samples: &[i32]) -> Result<()> {
        ensure!(
            samples.len() % self.fmt.channels == 0,
            "incomplete PCM frame"
        );
        self.buffer.extend_from_slice(samples);
        while self.buffer.len() >= (self.block + self.block / 2) * self.fmt.channels {
            self.group(self.block)?;
        }
        Ok(())
    }
    fn group(&mut self, frames: usize) -> Result<()> {
        let fmt = &self.fmt;
        let len = frames * fmt.channels;
        let pcm = &self.buffer[..len];
        super::pcm_bytes(pcm, fmt.bits as usize / 8, &mut self.raw);
        // Hashed while the predictors run, and what is left then after the streams.
        let mut md5 = self.hash.defer(&self.raw);
        let mut offset = 0;
        for stream in &mut self.streams {
            let mut flags = (fmt.bits / 8 - 1) as u32 | fmt.rate_code << 23;
            if offset == 0 {
                flags |= FIRST;
            }
            if offset + stream.channels == fmt.channels {
                flags |= LAST;
            }
            let mut data = std::mem::take(&mut self.data);
            data.clear();
            let down = 32 - fmt.bits;
            if fmt.channels == 2 && stream.channels == 2 {
                // Shorn of the indexing below, this is done eight samples at a time.
                data.extend(pcm.as_chunks::<2>().0.iter().map(|v| [v[0] >> down, v[1] >> down]));
            } else {
                data.extend(pcm.chunks_exact(fmt.channels).map(|v| {
                    let second = if stream.channels == 2 { v[offset + 1] >> down } else { 0 };
                    [v[offset] >> down, second]
                }));
            }
            let mut b = stream.pack(&mut data, flags, fmt, self.index, &mut md5);
            self.data = data;
            if self.index == 0 && offset == 0 {
                self.first = b.clone();
            }
            seal(&mut b, 0);
            self.out.write_all(&b)?;
            stream.block = b;
            offset += stream.channels;
        }
        self.index += frames as u64;
        self.buffer.drain(..len);
        Ok(())
    }
    pub fn finish(mut self) -> Result<()> {
        let left = self.buffer.len() / self.fmt.channels;
        if left > self.block {
            self.group(left / 2)?;
        }
        if !self.buffer.is_empty() {
            self.group(self.buffer.len() / self.fmt.channels)?;
        }
        ensure!(
            self.index > 0 && self.index < 256 * u32::MAX as u64,
            "invalid WavPack sample count"
        );
        let mut tail = header(0, 0, 0, 0);
        field(&mut tail, 38, &self.hash.finalize());
        seal(&mut tail, 0);
        self.out.write_all(&tail)?;
        self.out.rewind()?;
        // Header, extension field and RIFF field prefix precede the wrapper.
        let start = 32 + 6 + 2;
        let fmt = &self.fmt;
        let wrapper = wav_header(
            fmt.channels as u16,
            fmt.rate,
            fmt.bits,
            fmt.mask,
            self.index,
        );
        self.first[start..start + wrapper.len()].copy_from_slice(&wrapper);
        seal(&mut self.first, self.index);
        self.out.write_all(&self.first)?;
        self.out.flush()?;
        Ok(())
    }
}
