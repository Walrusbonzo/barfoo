//! Native DSD for the DLNA renderer, packaged as DSF on the fly. Nothing is converted to PCM.
//!
//! `Dsd51` presents a 3.0, 4.0 or 5.0 DSD64 file (DSF or DFF) as 5.1 by inserting silent
//! channels, because the renderer plays native multichannel DSD only as 5.1.
//! `DsfStream` does the same packaging for sources that come as SACD-style frames: SACD ISO
//! tracks and DST-compressed DFF files, with DST unpacked back to the original DSD bits, and for
//! DSD in WavPack, cut into frames of that size.

use anyhow::{bail, Result};
use crate::vfs::File;
use std::io::{Read, Seek, SeekFrom, Write};

const BLOCK: usize = 4096;
/// DSD idle pattern: equal ones and zeros, i.e. digital silence.
const SILENCE: u8 = 0x69;
const HEADER: usize = 92;

/// Position of each source channel within a 5.1 DSF (FL FR C LFE LS RS); the other positions
/// are filled with silence. 3 channels are L R C, 4 are L R LS RS, 5 lack only the LFE.
fn slots(channels: usize) -> Option<&'static [usize]> {
    match channels {
        3 => Some(&[0, 1, 2]),
        4 => Some(&[0, 1, 4, 5]),
        5 => Some(&[0, 1, 2, 4, 5]),
        6 => Some(&[0, 1, 2, 3, 4, 5]),
        _ => None,
    }
}

enum Layout {
    /// DSF: per-channel blocks of 4096 bytes, LSB first.
    Dsf,
    /// DFF: bytes interleaved by channel, MSB first.
    Dff,
}

pub struct Dsd51 {
    file: File,
    layout: Layout,
    data_off: u64,
    /// Audio bytes per channel in the source.
    per_channel: u64,
    /// Source channel count (3, 4 or 5).
    channels: usize,
    header: Vec<u8>,
}

fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn le64(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}
fn be64(d: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(d[o..o + 8].try_into().unwrap())
}

/// Where the DFF chunk after the one at `pos` with a body of `size` bytes starts (an odd
/// body is followed by a pad byte); None when the body runs past `limit`.
fn next_chunk(pos: u64, size: u64, limit: u64) -> Option<u64> {
    let end = pos.checked_add(12)?.checked_add(size)?;
    (end <= limit).then_some(end)?.checked_add(size & 1)
}

impl Dsd51 {
    /// Some only for uncompressed DSD64 with 3, 4 or 5 channels.
    pub fn open(path: &str) -> Result<Option<Self>> {
        let mut file = File::open(path)?;
        let file_len = file.len()?;
        let mut head = vec![0u8; 4096];
        let n = file.read(&mut head)?;
        head.truncate(n);
        if head.len() < 100 {
            return Ok(None);
        }
        let (layout, data_off, per_channel, samples, channels) = if &head[..4] == b"DSD " && &head[28..32] == b"fmt " {
            let (channels, freq, bits, block) = (le32(&head, 52), le32(&head, 56), le32(&head, 60), le32(&head, 72));
            if !(3..=5).contains(&channels) || freq != 2_822_400 || bits != 1 || block as usize != BLOCK || &head[80..84] != b"data" {
                return Ok(None);
            }
            // The audio the file holds, whatever the data chunk's size and the sample count say.
            let per_channel = le64(&head, 84).saturating_sub(12).min(file_len.saturating_sub(92)) / channels as u64;
            (Layout::Dsf, 92u64, per_channel, le64(&head, 64).min(per_channel * 8), channels as usize)
        } else if &head[..4] == b"FRM8" && &head[12..16] == b"DSD " {
            let (mut pos, mut channels, mut freq, mut plain, mut data) = (16usize, 0u16, 0u32, false, None);
            while pos + 12 <= head.len() {
                let (id, size) = (&head[pos..pos + 4], be64(&head, pos + 4));
                match id {
                    b"PROP" => {
                        let end = (pos as u64 + 12).saturating_add(size).min(head.len() as u64) as usize;
                        let mut p = pos + 16;
                        while p + 12 <= end {
                            let (sid, ssize) = (&head[p..p + 4], be64(&head, p + 4));
                            match sid {
                                b"FS  " if p + 16 <= end => freq = u32::from_be_bytes(head[p + 12..p + 16].try_into().unwrap()),
                                b"CHNL" if p + 14 <= end => channels = u16::from_be_bytes([head[p + 12], head[p + 13]]),
                                b"CMPR" if p + 16 <= end => plain = &head[p + 12..p + 16] == b"DSD ",
                                _ => {}
                            }
                            let Some(next) = next_chunk(p as u64, ssize, end as u64) else { break };
                            p = next as usize;
                        }
                    }
                    b"DSD " => {
                        data = Some((pos as u64 + 12, size));
                        break;
                    }
                    _ => {}
                }
                let Some(next) = next_chunk(pos as u64, size, head.len() as u64) else { break };
                pos = next as usize;
            }
            let Some((off, size)) = data else { return Ok(None) };
            if !(3..=5).contains(&channels) || freq != 2_822_400 || !plain {
                return Ok(None);
            }
            // The audio the file holds, whatever the DSD chunk's size says.
            let size = size.min(file_len.saturating_sub(off));
            (Layout::Dff, off, size / channels as u64, size / channels as u64 * 8, channels as usize)
        } else {
            return Ok(None);
        };
        if per_channel == 0 {
            bail!("empty DSD file");
        }
        let groups = per_channel.div_ceil(BLOCK as u64);
        let data_len = groups * 6 * BLOCK as u64;
        let mut h = Vec::with_capacity(HEADER);
        h.extend_from_slice(b"DSD ");
        h.extend_from_slice(&28u64.to_le_bytes());
        h.extend_from_slice(&(HEADER as u64 + data_len).to_le_bytes());
        h.extend_from_slice(&0u64.to_le_bytes()); // no metadata chunk
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&52u64.to_le_bytes());
        for v in [1u32, 0, 7, 6, 2_822_400, 1] {
            // version, format (raw DSD), channel type 7 = 5.1, channels, rate, bits (LSB first)
            h.extend_from_slice(&v.to_le_bytes());
        }
        h.extend_from_slice(&samples.to_le_bytes());
        h.extend_from_slice(&(BLOCK as u32).to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&(12 + data_len).to_le_bytes());
        Ok(Some(Dsd51 { file, layout, data_off, per_channel, channels, header: h }))
    }

    pub fn len(&self) -> u64 {
        HEADER as u64 + self.per_channel.div_ceil(BLOCK as u64) * 6 * BLOCK as u64
    }

    /// One output group: six 4096-byte blocks in 5.1 order (FL FR C LFE LS RS).
    fn group(&mut self, index: u64, out: &mut [u8]) -> Result<()> {
        let ch = self.channels;
        let mut src = vec![SILENCE; ch * BLOCK];
        let start = index * (ch * BLOCK) as u64;
        let have = (self.per_channel * ch as u64).saturating_sub(start).min(src.len() as u64) as usize;
        self.file.seek(SeekFrom::Start(self.data_off + start))?;
        let mut got = 0;
        while got < have {
            match self.file.read(&mut src[got..have])? {
                0 => break,
                n => got += n,
            }
        }
        // Positions the source does not have stay silent.
        out.fill(SILENCE);
        let slot = slots(ch).unwrap_or(&[]);
        match self.layout {
            Layout::Dsf => {
                for (c, slot) in slot.iter().enumerate() {
                    out[slot * BLOCK..(slot + 1) * BLOCK].copy_from_slice(&src[c * BLOCK..(c + 1) * BLOCK]);
                }
            }
            Layout::Dff => {
                // A short final group leaves the tail as silence.
                let frames = got / ch;
                for (c, slot) in slot.iter().enumerate() {
                    let block = &mut out[slot * BLOCK..(slot + 1) * BLOCK];
                    for i in 0..frames {
                        block[i] = src[i * ch + c].reverse_bits();
                    }
                }
            }
        }
        Ok(())
    }

    /// Write bytes [start, end) of the synthesized 5.1 DSF.
    pub fn write_range(&mut self, start: u64, end: u64, out: &mut impl Write) -> Result<()> {
        let mut pos = start;
        if pos < HEADER as u64 {
            let stop = end.min(HEADER as u64);
            out.write_all(&self.header[pos as usize..stop as usize])?;
            pos = stop;
        }
        let size = 6 * BLOCK as u64;
        let mut buf = vec![0u8; size as usize];
        while pos < end {
            let rel = pos - HEADER as u64;
            self.group(rel / size, &mut buf)?;
            let from = (rel % size) as usize;
            let take = ((size - from as u64).min(end - pos)) as usize;
            out.write_all(&buf[from..from + take])?;
            pos += take as u64;
        }
        Ok(())
    }
}

/// Bytes per channel in one 1/75 s frame of DSD64.
const FRAME: usize = 4704;
/// Longest DST frame read from a DFF: 37 times a frame of six channels unpacked. A longer one
/// is damage, and goes out as silence without being read.
const MAX_PACKED: usize = 1 << 20;

fn dsf_header(channels: u32, samples: u64, data_len: u64) -> Vec<u8> {
    let mut h = Vec::with_capacity(HEADER);
    h.extend_from_slice(b"DSD ");
    h.extend_from_slice(&28u64.to_le_bytes());
    h.extend_from_slice(&(HEADER as u64 + data_len).to_le_bytes());
    h.extend_from_slice(&0u64.to_le_bytes());
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&52u64.to_le_bytes());
    // version, format (raw DSD), channel type (2 = stereo, 7 = 5.1), channels, rate, bits
    for v in [1u32, 0, if channels == 2 { 2 } else { 7 }, channels, 2_822_400, 1] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    h.extend_from_slice(&samples.to_le_bytes());
    h.extend_from_slice(&(BLOCK as u32).to_le_bytes());
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&(12 + data_len).to_le_bytes());
    h
}

/// Where the frames come from.
enum Frames {
    Sacd { frames: crate::sacd::TrackFrames, dst: Option<crate::dst::DstFrames> },
    /// DST-compressed DFF: (file offset, length) of every frame.
    DffDst { file: File, index: Vec<(u64, u32)>, dst: crate::dst::DstFrames },
    /// `held`: what is decoded from byte `at` of each channel on.
    WavPack { file: Box<crate::wavpack::Decoder>, held: Vec<u8>, at: u64 },
}

/// A frame as the source has it.
enum Stored {
    Dsd(Vec<u8>),
    Dst(Vec<u8>),
    /// None, or not one that can be read.
    Missing,
}

impl Frames {
    fn read(&mut self, index: u64) -> Result<Stored> {
        Ok(match self {
            Frames::Sacd { frames, dst } => match frames.frame_at(index as u32)? {
                Some(f) if dst.is_some() => Stored::Dst(f.data),
                Some(f) => Stored::Dsd(f.data),
                None => Stored::Missing,
            },
            Frames::DffDst { file, index: table, .. } => match table.get(index as usize) {
                Some((off, len)) if *len as usize <= MAX_PACKED => {
                    let mut packed = vec![0u8; *len as usize];
                    file.seek(SeekFrom::Start(*off))?;
                    file.read_exact(&mut packed)?;
                    Stored::Dst(packed)
                }
                _ => Stored::Missing,
            },
            Frames::WavPack { file, held, at } => {
                let ch = file.fmt.channels as usize;
                let (from, need) = (index * FRAME as u64, FRAME * ch);
                let have = *at + (held.len() / ch) as u64;
                if from < *at || from > have {
                    file.seek(from as f64 / file.fmt.rate as f64)?;
                    held.clear();
                } else {
                    held.drain(..(from - *at) as usize * ch);
                }
                *at = from;
                while held.len() < need && file.read()? {
                    held.extend_from_slice(&file.dsd);
                }
                // Each damaged part counts once, though its silence may be several frames.
                if file.damage().is_empty() { Stored::Dsd(held[..need.min(held.len())].to_vec()) } else { Stored::Missing }
            }
        })
    }

    fn dst(&mut self) -> Option<&mut crate::dst::DstFrames> {
        match self {
            Frames::Sacd { dst, .. } => dst.as_mut(),
            Frames::DffDst { dst, .. } => Some(dst),
            Frames::WavPack { .. } => None,
        }
    }
}

/// Bytes per channel (on the area's timeline) a DSF of tracks `first`..=`last` covers: cut on
/// whole 4096-byte blocks, so it needs no padding and the next track's DSF starts where this
/// one ends. The area's last track is rounded up rather than down.
fn sacd_span(area: &crate::sacd::Area, first: &crate::sacd::SacdTrack, last: &crate::sacd::SacdTrack) -> (u64, u64) {
    let (start, end) = (first.start as u64 * FRAME as u64, (last.start + last.frames) as u64 * FRAME as u64);
    let final_track = area.tracks.iter().all(|t| t.start <= last.start);
    let from = start / BLOCK as u64 * BLOCK as u64;
    let to = if final_track { end.div_ceil(BLOCK as u64) } else { end / BLOCK as u64 } * BLOCK as u64;
    (from, to.max(from))
}

/// Where each SACD track from `first` to `last` starts in the DSF `open_span` makes of them,
/// in seconds.
pub fn span_offsets(path: &str, first: u32, last: u32) -> Result<Vec<(u32, f64)>> {
    let disc = crate::sacd::open_disc(path)?;
    let (area, track) = disc.locate(first)?;
    let (origin, _) = sacd_span(area, track, track);
    let mut out = Vec::new();
    for sub in first..=last {
        let (_, t) = disc.locate(sub)?;
        let (from, _) = sacd_span(area, t, t);
        // A damaged TOC can put a later track before the first: it has no place in the DSF.
        let Some(at) = from.checked_sub(origin) else { bail!("SACD track {sub} starts before track {first}") };
        out.push((sub, at as f64 * 8.0 / area.dsd_rate as f64));
    }
    Ok(out)
}

pub struct DsfStream {
    src: Frames,
    /// Channels in the source, and in the DSF we emit (3 to 5 become 6, the missing ones silent).
    in_ch: usize,
    out_ch: usize,
    /// Where this DSF's audio starts on the source's timeline, and how long it is, in bytes
    /// per channel. SACD tracks are cut on whole 4096-byte blocks of the area's timeline, so
    /// the DSF needs no padding and consecutive tracks join without a gap. A track's edges move
    /// by under one block (11.6 ms at DSD64); the area's last track is rounded up, not down.
    first: u64,
    total: u64,
    header: Vec<u8>,
    /// The most recently fetched source frame: DSD bytes interleaved by channel, MSB first.
    cached: Option<(u64, Vec<u8>)>,
    /// Those after it that were unpacked along with it, the next first; None for a bad one.
    ahead: std::collections::VecDeque<Option<Vec<u8>>>,
    /// For the decode-problem log: the track's name there, and the source frames that could
    /// not be read or unpacked (sent as silence).
    label: String,
    bad: std::collections::BTreeSet<u64>,
}

impl Drop for DsfStream {
    fn drop(&mut self) {
        if let Some(first) = self.bad.first() {
            let n = self.bad.len();
            // Source frames are 1/75 s; where the first fell within this track.
            let at = (*first as f64 - (self.first / FRAME as u64) as f64).max(0.0) / 75.0;
            crate::errlog::report(
                &self.label,
                &format!(
                    "{n} DSD frame{} couldn't be read or unpacked and went to the amp as silence, the first at {}",
                    if n == 1 { "" } else { "s" },
                    crate::track::fmt_time(at)
                ),
            );
        }
    }
}

impl DsfStream {
    /// Some when the track can be sent as native DSD: an SACD ISO track, a DST-compressed
    /// DFF or DSD in WavPack, at DSD64, in stereo or with 3 to 6 channels.
    pub fn open(path: &str, subtrack: u32) -> Result<Option<Self>> {
        Self::open_span(path, subtrack, subtrack)
    }

    /// Like `open`, but one DSF running from SACD track `subtrack` through track `last` of the
    /// same area, for renderers that pause between DSD files.
    pub fn open_span(path: &str, subtrack: u32, last: u32) -> Result<Option<Self>> {
        let lower = path.to_ascii_lowercase();
        let (src, in_ch, first, total) = if lower.ends_with(".iso") {
            let Ok(disc) = crate::sacd::open_disc(path) else { return Ok(None) };
            let (area, track) = disc.locate(subtrack)?;
            if area.dsd_rate != 2_822_400 {
                return Ok(None);
            }
            let ch = area.channels as usize;
            let dst = area.dst.then(|| crate::dst::DstFrames::new(ch, FRAME));
            let (from, to) = sacd_span(area, track, disc.locate(last).map(|l| l.1).unwrap_or(track));
            (Frames::Sacd { frames: crate::sacd::TrackFrames::new(path, area, track)?, dst }, ch, from, to.saturating_sub(from))
        } else if lower.ends_with(".dff") {
            let Some((file, index, ch)) = dff_dst_index(path)? else { return Ok(None) };
            let frames = index.len() as u64;
            (Frames::DffDst { file, index, dst: crate::dst::DstFrames::new(ch, FRAME) }, ch, 0, frames * FRAME as u64)
        } else if lower.ends_with(".wv") {
            let Some(file) = crate::wavpack::Decoder::open(path)?.filter(|w| w.is_dsd && w.fmt.rate * 8 == 2_822_400) else { return Ok(None) };
            let ch = file.fmt.channels as usize;
            // Channels that are what the DSF would say they are.
            let speakers = |s: &[usize]| s.iter().map(|&i| i as i32).eq(file.fmt.chmap.iter().copied());
            let matches = if ch == 2 { speakers(&[0, 1]) } else { slots(ch).is_some_and(speakers) };
            let (Some(total), true) = (file.frames(), matches) else { return Ok(None) };
            (Frames::WavPack { file: Box::new(file), held: Vec::new(), at: 0 }, ch, 0, total)
        } else {
            return Ok(None);
        };
        let out_ch = match in_ch {
            2 => 2,
            3..=6 => 6,
            _ => return Ok(None),
        };
        if total == 0 {
            return Ok(None);
        }
        let groups = total.div_ceil(BLOCK as u64);
        let header = dsf_header(out_ch as u32, total * 8, groups * (out_ch * BLOCK) as u64);
        Ok(Some(DsfStream { src, in_ch, out_ch, first, total, header, cached: None, ahead: Default::default(), label: crate::errlog::source(path, subtrack), bad: Default::default() }))
    }

    /// Channels in the source, and in the DSF (3 to 5 become 5.1, the missing ones silent).
    pub fn channels(&self) -> (usize, usize) {
        (self.in_ch, self.out_ch)
    }

    pub fn len(&self) -> u64 {
        HEADER as u64 + self.total.div_ceil(BLOCK as u64) * (self.out_ch * BLOCK) as u64
    }

    /// Source frame `index` as plain DSD (an SACD area's timecode, or another file's frame number);
    /// silence if it cannot be read or unpacked.
    fn fetch(&mut self, index: u64) -> Result<()> {
        if self.cached.as_ref().is_some_and(|c| c.0 == index) {
            return Ok(());
        }
        let follows = self.cached.as_ref().is_some_and(|c| c.0 + 1 == index);
        if !follows {
            self.ahead.clear();
        }
        if self.ahead.is_empty() {
            // Several at once is faster, but only when they are all going to be wanted.
            let last = (self.first + self.total).div_ceil(FRAME as u64);
            let count = if follows { self.src.dst().map_or(1, |d| d.at_once() as u64) } else { 1 };
            let mut stored = vec![self.src.read(index)?];
            for next in index + 1..(index + count).min(last) {
                let Ok(frame) = self.src.read(next) else { break };
                stored.push(frame);
            }
            let packed: Vec<&[u8]> = stored.iter().filter_map(|s| if let Stored::Dst(data) = s { Some(&data[..]) } else { None }).collect();
            let mut unpacked = self.src.dst().map(|d| d.decode(&packed)).unwrap_or_default().into_iter();
            self.ahead.extend(stored.iter().map(|s| match s {
                Stored::Dst(_) => unpacked.next().and_then(|u| u.ok()),
                Stored::Dsd(data) => {
                    let mut dsd = vec![SILENCE; FRAME * self.in_ch];
                    let n = data.len().min(dsd.len());
                    dsd[..n].copy_from_slice(&data[..n]);
                    Some(dsd)
                }
                Stored::Missing => None,
            }));
        }
        let dsd = self.ahead.pop_front().flatten().unwrap_or_else(|| {
            self.bad.insert(index);
            vec![SILENCE; FRAME * self.in_ch]
        });
        self.cached = Some((index, dsd));
        Ok(())
    }

    /// One output group: `out_ch` blocks of 4096 bytes, LSB first.
    fn group(&mut self, g: u64, out: &mut [u8]) -> Result<()> {
        out.fill(SILENCE);
        let total = self.total;
        let in_ch = self.in_ch;
        let slot: &[usize] = if in_ch == 2 { &[0, 1] } else { slots(in_ch).unwrap_or(&[]) };
        let mut pos = g * BLOCK as u64;
        let end = (pos + BLOCK as u64).min(total);
        while pos < end {
            let src = self.first + pos;
            let (frame, off) = (src / FRAME as u64, (src % FRAME as u64) as usize);
            self.fetch(frame)?;
            let dsd = &self.cached.as_ref().unwrap().1;
            let n = (FRAME - off).min((end - pos) as usize);
            let at = (pos - g * BLOCK as u64) as usize;
            for (c, slot) in slot.iter().enumerate() {
                let block = &mut out[slot * BLOCK + at..slot * BLOCK + at + n];
                for (i, b) in block.iter_mut().enumerate() {
                    *b = dsd[(off + i) * in_ch + c].reverse_bits();
                }
            }
            pos += n as u64;
        }
        Ok(())
    }

    /// Write bytes [start, end) of the synthesized DSF.
    pub fn write_range(&mut self, start: u64, end: u64, out: &mut impl Write) -> Result<()> {
        let mut pos = start;
        if pos < HEADER as u64 {
            let stop = end.min(HEADER as u64);
            out.write_all(&self.header[pos as usize..stop as usize])?;
            pos = stop;
        }
        let size = (self.out_ch * BLOCK) as u64;
        let mut buf = vec![0u8; size as usize];
        while pos < end {
            let rel = pos - HEADER as u64;
            self.group(rel / size, &mut buf)?;
            let from = (rel % size) as usize;
            let take = ((size - from as u64).min(end - pos)) as usize;
            out.write_all(&buf[from..from + take])?;
            pos += take as u64;
        }
        Ok(())
    }
}

/// Frame table of a DST-compressed DSD64 DFF: from its DSTI index chunk when present,
/// otherwise by walking the frame chunks.
fn dff_dst_index(path: &str) -> Result<Option<(File, Vec<(u64, u32)>, usize)>> {
    let mut file = File::open(path)?;
    let size = file.len()?;
    let mut head = [0u8; 12];
    let mut chunk = |file: &mut File, pos: u64| -> Option<([u8; 4], u64)> {
        file.seek(SeekFrom::Start(pos)).ok()?;
        file.read_exact(&mut head).ok()?;
        Some((head[..4].try_into().unwrap(), be64(&head, 4)))
    };
    let mut top = [0u8; 16];
    file.read_exact(&mut top)?;
    if &top[..4] != b"FRM8" || &top[12..16] != b"DSD " {
        return Ok(None);
    }
    let (mut pos, mut channels, mut freq, mut is_dst, mut dst_chunk) = (16u64, 0usize, 0u32, false, None);
    let mut index: Vec<(u64, u32)> = Vec::new();
    while let Some((id, len)) = chunk(&mut file, pos) {
        match &id {
            b"PROP" => {
                let mut prop = vec![0u8; len.min(4096) as usize];
                file.read_exact(&mut prop)?;
                let mut p = 4;
                while p + 12 <= prop.len() {
                    let (sid, slen) = (&prop[p..p + 4], be64(&prop, p + 4));
                    match sid {
                        b"FS  " if p + 16 <= prop.len() => freq = u32::from_be_bytes(prop[p + 12..p + 16].try_into().unwrap()),
                        b"CHNL" if p + 14 <= prop.len() => channels = u16::from_be_bytes([prop[p + 12], prop[p + 13]]) as usize,
                        b"CMPR" if p + 16 <= prop.len() => is_dst = &prop[p + 12..p + 16] == b"DST ",
                        _ => {}
                    }
                    let Some(next) = next_chunk(p as u64, slen, prop.len() as u64) else { break };
                    p = next as usize;
                }
            }
            b"DST " => dst_chunk = Some((pos + 12, len)),
            // An index that runs past the end of the file is left unread, and the frames are
            // found by walking them.
            b"DSTI" if len <= size.saturating_sub(pos + 12) => {
                let mut raw = vec![0u8; len as usize];
                file.read_exact(&mut raw)?;
                index = raw.chunks_exact(12).map(|e| (be64(e, 0), u32::from_be_bytes(e[8..12].try_into().unwrap()))).collect();
            }
            _ => {}
        }
        // The walk ends with a chunk that ends at or past the end of the file.
        match next_chunk(pos, len, size) {
            Some(next) if next < size => pos = next,
            _ => break,
        }
    }
    let Some((start, len)) = dst_chunk else { return Ok(None) };
    // Two to six channels, as the DSF carries them; the decoder takes no more than six.
    if !is_dst || freq != 2_822_400 || !(2..=6).contains(&channels) {
        return Ok(None);
    }
    if index.is_empty() {
        // The frames the file holds, whatever the DST chunk's length says; a frame cut off by
        // the end of the chunk or the file ends the walk.
        let (mut p, end) = (start, start + len.min(size.saturating_sub(start)));
        while p + 12 <= end {
            let Some((id, n)) = chunk(&mut file, p) else { break };
            let Some(next) = next_chunk(p, n, end) else { break };
            if &id == b"DSTF" {
                index.push((p + 12, n as u32));
            }
            p = next;
        }
    }
    Ok(Some((file, index, channels)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chunk size that takes `12 + size` round to 0.
    const WRAPS: u64 = u64::MAX - 11;

    /// A file in the temp folder for one test, removed when the test ends.
    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new(name: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!("barfoo-dsdpad-{}-{name}", std::process::id()));
            std::fs::write(&path, bytes).unwrap();
            Temp(path)
        }

        fn path(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A DFF chunk with `size` in its size field, whatever the length of `body`.
    fn sized(id: &[u8; 4], size: u64, body: &[u8]) -> Vec<u8> {
        [&id[..], &size.to_be_bytes(), body].concat()
    }

    /// A DFF chunk, padded to an even length.
    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut c = sized(id, body.len() as u64, body);
        if body.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    /// The body of a DSD64 PROP chunk with `channels` and compression `cmpr`, then `extra`.
    fn prop_body(channels: u16, cmpr: &[u8; 4], extra: &[u8]) -> Vec<u8> {
        let ids: Vec<u8> = (0..channels).flat_map(|_| *b"C   ").collect();
        [
            &b"SND "[..],
            &chunk(b"FS  ", &2_822_400u32.to_be_bytes()),
            &chunk(b"CHNL", &[&channels.to_be_bytes()[..], &ids].concat()),
            &chunk(b"CMPR", &[&cmpr[..], b"\x0bunspecified"].concat()),
            extra,
        ]
        .concat()
    }

    fn prop(channels: u16, cmpr: &[u8; 4]) -> Vec<u8> {
        chunk(b"PROP", &prop_body(channels, cmpr, &[]))
    }

    /// A DFF holding FVER and then `chunks`.
    fn dff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = [b"DSD ".to_vec(), chunk(b"FVER", &[1, 5, 0, 0]), chunks.concat()].concat();
        sized(b"FRM8", body.len() as u64, &body)
    }

    /// The byte channel `c` of the test audio is made of.
    fn byte(c: usize) -> u8 {
        0x11 * (c as u8 + 1)
    }

    /// `frames` bytes of each of `channels`, interleaved as in a DFF.
    fn interleaved(channels: usize, frames: usize) -> Vec<u8> {
        (0..frames * channels).map(|i| byte(i % channels)).collect()
    }

    /// The body of a stereo DST chunk: one frame, stored as plain DSD, then `extra`.
    fn dst_body(extra: &[u8]) -> Vec<u8> {
        let frame = [&[0u8][..], &interleaved(2, FRAME)].concat();
        [chunk(b"FRTE", &[0, 0, 0, 1, 0, 75]), chunk(b"DSTF", &frame), extra.to_vec()].concat()
    }

    /// The audio of a stereo DSF made of one frame whose bytes in channel `c` are `b(c)`.
    fn stereo_dsf(b: impl Fn(usize) -> u8) -> Vec<u8> {
        let mut want = Vec::new();
        for n in [BLOCK, FRAME - BLOCK] {
            for c in 0..2 {
                want.extend(vec![b(c).reverse_bits(); n]);
                want.extend(vec![SILENCE; BLOCK - n]);
            }
        }
        want
    }

    /// The stereo DST DFF at `path` goes out as a DSF of its one frame.
    fn check_stereo(path: &str) {
        let mut s = DsfStream::open(path, 0).unwrap().expect("sent as DSD");
        assert_eq!((s.channels(), s.len()), ((2, 2), HEADER as u64 + 4 * BLOCK as u64));
        let mut out = Vec::new();
        s.write_range(0, s.len(), &mut out).unwrap();
        assert!(out[HEADER..] == stereo_dsf(byte)[..], "the frame's audio");
    }

    #[test]
    fn dsd_in_wavpack_goes_out_as_it_is() {
        for (layout, len) in [(&[0, 1][..], 100_001), (&[0, 1, 2, 4, 5], 60_000)] {
            let ch = layout.len();
            let data: Vec<u8> = (0..len * ch as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
            let file = Temp::new(&format!("dsd-{ch}.wv"), b"");
            let mask = layout.iter().fold(0, |m, i| m | 1 << i);
            let mut e = crate::wavpack::DsdEncoder::new(std::fs::File::create(&file.0).unwrap(), layout, mask, 352_800, false).unwrap();
            e.write(&data).unwrap();
            e.finish().unwrap();
            let mut s = DsfStream::open(&file.path(), 0).unwrap().expect("sent as DSD");
            let out_ch = if ch == 2 { 2 } else { 6 };
            assert_eq!(s.channels(), (ch, out_ch));
            let mut want = s.header.clone();
            let slot: &[usize] = if ch == 2 { &[0, 1] } else { slots(ch).unwrap() };
            for group in data.chunks(BLOCK * ch) {
                let mut blocks = vec![SILENCE; BLOCK * out_ch];
                for (i, b) in group.iter().enumerate() {
                    blocks[slot[i % ch] * BLOCK + i / ch] = b.reverse_bits();
                }
                want.extend(blocks);
            }
            assert_eq!(s.len(), want.len() as u64);
            // All of it, then parts, back and forth.
            for (from, to) in [(0, want.len()), (150_000, 160_000), (5_000, 50_001), (50, 200), (want.len() - 9_000, want.len())] {
                let mut out = Vec::new();
                s.write_range(from as u64, to as u64, &mut out).unwrap();
                assert!(out == want[from..to], "{ch} channels, {from}..{to}");
            }
        }
    }

    #[test]
    fn dsd51_dff_chunk_running_past_the_end_ends_the_walk() {
        let f = Temp::new("chunk.dff", &dff(&[prop(3, b"DSD "), sized(b"COMT", WRAPS, &[]), chunk(b"DSD ", &interleaved(3, 100))]));
        assert!(matches!(Dsd51::open(&f.path()), Ok(None)));
    }

    #[test]
    fn dsd51_dff_property_running_past_the_end_ends_the_walk() {
        let props = chunk(b"PROP", &prop_body(3, b"DSD ", &sized(b"ABSS", WRAPS, &[])));
        let f = Temp::new("property.dff", &dff(&[props, chunk(b"DSD ", &interleaved(3, 100))]));
        let d = Dsd51::open(&f.path()).unwrap().expect("3.0 DSD");
        assert_eq!((d.per_channel, d.len()), (100, HEADER as u64 + 6 * BLOCK as u64));
    }

    #[test]
    fn dsd51_dff_prop_running_past_the_end() {
        let props = sized(b"PROP", WRAPS, &prop_body(3, b"DSD ", &[]));
        let f = Temp::new("prop.dff", &dff(&[props, chunk(b"DSD ", &interleaved(3, 100))]));
        assert!(matches!(Dsd51::open(&f.path()), Ok(None)));
    }

    /// A DSD chunk longer than the file: the audio is what the file holds.
    #[test]
    fn dsd51_dff_audio_is_what_the_file_holds() {
        let f = Temp::new("long.dff", &dff(&[prop(3, b"DSD "), sized(b"DSD ", u64::MAX, &interleaved(3, 100))]));
        let mut d = Dsd51::open(&f.path()).unwrap().expect("3.0 DSD");
        assert_eq!(d.len(), HEADER as u64 + 6 * BLOCK as u64);
        let mut out = Vec::new();
        d.write_range(0, d.len(), &mut out).unwrap();
        assert_eq!(le64(&out, 64), 800, "samples");
        let mut want = Vec::new();
        for slot in 0..6 {
            let n = if slot < 3 { 100 } else { 0 };
            want.extend(vec![byte(slot).reverse_bits(); n]);
            want.extend(vec![SILENCE; BLOCK - n]);
        }
        assert!(out[HEADER..] == want[..], "the audio, then silence");
    }

    /// A DSF data chunk longer than the file: the audio is what the file holds.
    #[test]
    fn dsd51_dsf_audio_is_what_the_file_holds() {
        let data: Vec<u8> = (0..3).flat_map(|c| vec![byte(c); BLOCK]).collect();
        let mut dsf = b"DSD ".to_vec();
        for v in [28, 92 + data.len() as u64, 0] {
            dsf.extend(v.to_le_bytes());
        }
        dsf.extend(b"fmt ");
        dsf.extend(52u64.to_le_bytes());
        for v in [1u32, 0, 3, 3, 2_822_400, 1] {
            dsf.extend(v.to_le_bytes());
        }
        dsf.extend(u64::MAX.to_le_bytes()); // samples
        dsf.extend((BLOCK as u32).to_le_bytes());
        dsf.extend(0u32.to_le_bytes());
        dsf.extend(b"data");
        dsf.extend(u64::MAX.to_le_bytes());
        dsf.extend(&data);
        let f = Temp::new("long.dsf", &dsf);
        let mut d = Dsd51::open(&f.path()).unwrap().expect("3.0 DSD");
        assert_eq!(d.len(), HEADER as u64 + 6 * BLOCK as u64);
        let mut out = Vec::new();
        d.write_range(0, d.len(), &mut out).unwrap();
        assert_eq!(le64(&out, 64), 8 * BLOCK as u64, "samples");
        let want: Vec<u8> = [byte(0), byte(1), byte(2), SILENCE, SILENCE, SILENCE].iter().flat_map(|b| vec![*b; BLOCK]).collect();
        assert!(out[HEADER..] == want[..], "the three channels, then silence");
    }

    #[test]
    fn dst_dff_chunk_running_past_the_end_ends_the_walk() {
        let f = Temp::new("comt.dff", &dff(&[prop(2, b"DST "), chunk(b"DST ", &dst_body(&[])), sized(b"COMT", WRAPS, &[])]));
        check_stereo(&f.path());
    }

    #[test]
    fn dst_dff_property_running_past_the_end_ends_the_walk() {
        let props = chunk(b"PROP", &prop_body(2, b"DST ", &sized(b"ABSS", WRAPS, &[])));
        let f = Temp::new("dstprop.dff", &dff(&[props, chunk(b"DST ", &dst_body(&[]))]));
        check_stereo(&f.path());
    }

    #[test]
    fn dst_dff_frame_running_past_the_end_ends_the_walk() {
        let f = Temp::new("frame.dff", &dff(&[prop(2, b"DST "), chunk(b"DST ", &dst_body(&sized(b"DSTF", WRAPS, &[])))]));
        check_stereo(&f.path());
    }

    #[test]
    fn dst_dff_chunk_longer_than_the_file() {
        let f = Temp::new("dstlong.dff", &dff(&[prop(2, b"DST "), sized(b"DST ", u64::MAX, &dst_body(&[]))]));
        check_stereo(&f.path());
    }

    /// An index chunk longer than the file is left unread: the frames are walked instead.
    #[test]
    fn dst_dff_index_running_past_the_end_is_not_read() {
        let f = Temp::new("dsti.dff", &dff(&[prop(2, b"DST "), chunk(b"DST ", &dst_body(&[])), sized(b"DSTI", 1 << 40, &[])]));
        check_stereo(&f.path());
    }

    #[test]
    fn dst_dff_frame_too_long_to_read_goes_out_as_silence() {
        let start = dff(&[prop(2, b"DST "), chunk(b"DST ", &dst_body(&[]))]);
        let at = start.windows(4).position(|w| w == b"DSTF").unwrap() as u64 + 12;
        let index = chunk(b"DSTI", &[&at.to_be_bytes()[..], &u32::MAX.to_be_bytes()].concat());
        let f = Temp::new("dstilen.dff", &dff(&[prop(2, b"DST "), chunk(b"DST ", &dst_body(&[])), index]));
        let mut s = DsfStream::open(&f.path(), 0).unwrap().expect("sent as DSD");
        let mut out = Vec::new();
        s.write_range(0, s.len(), &mut out).unwrap();
        // Taken, so that dropping the stream doesn't report it.
        let bad = std::mem::take(&mut s.bad);
        assert_eq!(bad.into_iter().collect::<Vec<_>>(), [0]);
        assert!(out[HEADER..] == stereo_dsf(|_| SILENCE)[..], "silence");
    }

    /// Frames are unpacked several at a time when they are read in order. What goes out is each
    /// frame as it unpacks by itself, wherever the reading starts and stops.
    #[test]
    fn dst_dff_read_in_order_and_out_of_it() {
        const COUNT: usize = 30;
        let packed = crate::dst::tests::frames(2, COUNT);
        let body = [chunk(b"FRTE", &[0; 6]), packed.iter().flat_map(|f| chunk(b"DSTF", f)).collect()].concat();
        let f = Temp::new("order.dff", &dff(&[prop(2, b"DST "), chunk(b"DST ", &body)]));
        let mut one = crate::dst::DstDecoder::new(2, FRAME);
        let mut bad = Vec::new();
        let dsd: Vec<u8> = packed.iter().enumerate().flat_map(|(nr, frame)| {
            let mut dsd = vec![SILENCE; one.frame_bytes()];
            if one.decode(frame, &mut dsd).is_err() {
                dsd.fill(SILENCE);
                bad.push(nr as u64);
            }
            dsd
        }).collect();
        assert_eq!(bad, [COUNT as u64 / 2]);
        let mut want = Vec::new();
        for block in dsd.chunks(2 * BLOCK) {
            for c in 0..2 {
                want.extend(block.iter().skip(c).step_by(2).map(|b| b.reverse_bits()));
                want.extend(vec![SILENCE; BLOCK - block.len() / 2]);
            }
        }
        let open = || DsfStream::open(&f.path(), 0).unwrap().expect("sent as DSD");
        let mut s = open();
        let mut out = Vec::new();
        s.write_range(0, s.len(), &mut out).unwrap();
        assert!(out[HEADER..] == want[..], "in order");
        assert_eq!(std::mem::take(&mut s.bad).into_iter().collect::<Vec<_>>(), bad);
        // One stream asked for pieces from all over.
        let mut s = open();
        for (start, len) in [(100_000, 50_000), (150_000, 60_000), (20_000, 90_000), (250_000, 40_000), (0, 200_000)] {
            let (start, end) = (start as u64, (start + len).min(want.len()) as u64);
            let mut out = Vec::new();
            s.write_range(HEADER as u64 + start, HEADER as u64 + end, &mut out).unwrap();
            assert!(out == want[start as usize..end as usize], "from {start}");
        }
        s.bad.clear();
    }

    #[test]
    fn dst_dff_with_seven_channels_is_not_sent_as_dsd() {
        let f = Temp::new("seven.dff", &dff(&[prop(7, b"DST "), chunk(b"DST ", &dst_body(&[]))]));
        assert!(matches!(DsfStream::open(&f.path(), 0), Ok(None)));
    }

    /// An SACD image with a stereo area of DSD64 whose tracks start at `starts` (minutes,
    /// seconds, frames) and last 10 s.
    fn sacd_iso(starts: &[[u8; 3]]) -> Vec<u8> {
        const LSN: usize = 2048;
        let mut iso = vec![0u8; 523 * LSN];
        let toc = &mut iso[510 * LSN..];
        toc[..8].copy_from_slice(b"SACDMTOC");
        // The stereo area's TOC: 3 sectors from 520.
        toc[64..68].copy_from_slice(&520u32.to_be_bytes());
        toc[84..86].copy_from_slice(&3u16.to_be_bytes());
        let area = &mut iso[520 * LSN..];
        area[..8].copy_from_slice(b"TWOCHTOC");
        area[10..12].copy_from_slice(&3u16.to_be_bytes());
        area[21] = 2; // plain DSD
        area[32] = 2; // channels
        area[69] = starts.len() as u8;
        iso[521 * LSN..][..8].copy_from_slice(b"SACDTRL1");
        let times = &mut iso[522 * LSN..];
        times[..8].copy_from_slice(b"SACDTRL2");
        for (i, start) in starts.iter().enumerate() {
            times[8 + 4 * i..11 + 4 * i].copy_from_slice(start);
            times[1028 + 4 * i + 1] = 10;
        }
        iso
    }

    #[test]
    fn span_offsets_of_a_track_before_the_first() {
        let good = Temp::new("good.iso", &sacd_iso(&[[0, 2, 0], [0, 10, 0]]));
        let o = span_offsets(&good.path(), 1, 2).unwrap();
        assert!(o.len() == 2 && o[0] == (1, 0.0) && o[1].0 == 2 && (o[1].1 - 8.0).abs() < 0.01, "{o:?}");
        // A damaged TOC that puts the second track before the first.
        let bad = Temp::new("bad.iso", &sacd_iso(&[[0, 10, 0], [0, 2, 0]]));
        let e = span_offsets(&bad.path(), 1, 2).unwrap_err();
        assert!(e.to_string().contains("starts before"), "{e}");
    }
}
