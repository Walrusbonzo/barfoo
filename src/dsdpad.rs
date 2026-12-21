//! Native DSD for the DLNA renderer, packaged as DSF on the fly. Nothing is converted to PCM.
//!
//! `Dsd51` presents a 3.0, 4.0 or 5.0 DSD64 file (DSF or DFF) as 5.1 by inserting silent
//! channels, because the renderer plays native multichannel DSD only as 5.1.
//! `DsfStream` does the same packaging for sources that come as SACD-style frames: SACD ISO
//! tracks and DST-compressed DFF files, with DST unpacked back to the original DSD bits.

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

impl Dsd51 {
    /// Some only for uncompressed DSD64 with 3, 4 or 5 channels.
    pub fn open(path: &str) -> Result<Option<Self>> {
        let mut file = File::open(path)?;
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
            (Layout::Dsf, 92u64, (le64(&head, 84).saturating_sub(12)) / channels as u64, le64(&head, 64), channels as usize)
        } else if &head[..4] == b"FRM8" && &head[12..16] == b"DSD " {
            let (mut pos, mut channels, mut freq, mut plain, mut data) = (16usize, 0u16, 0u32, false, None);
            while pos + 12 <= head.len() {
                let (id, size) = (&head[pos..pos + 4], be64(&head, pos + 4) as usize);
                match id {
                    b"PROP" => {
                        let end = (pos + 12 + size).min(head.len());
                        let mut p = pos + 16;
                        while p + 12 <= end {
                            let (sid, ssize) = (&head[p..p + 4], be64(&head, p + 4) as usize);
                            match sid {
                                b"FS  " if p + 16 <= end => freq = u32::from_be_bytes(head[p + 12..p + 16].try_into().unwrap()),
                                b"CHNL" if p + 14 <= end => channels = u16::from_be_bytes([head[p + 12], head[p + 13]]),
                                b"CMPR" if p + 16 <= end => plain = &head[p + 12..p + 16] == b"DSD ",
                                _ => {}
                            }
                            p += 12 + ssize + (ssize & 1);
                        }
                    }
                    b"DSD " => {
                        data = Some((pos as u64 + 12, size as u64));
                        break;
                    }
                    _ => {}
                }
                pos += 12 + size + (size & 1);
            }
            let Some((off, size)) = data else { return Ok(None) };
            if !(3..=5).contains(&channels) || freq != 2_822_400 || !plain {
                return Ok(None);
            }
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
    Sacd { frames: crate::sacd::TrackFrames, dst: Option<crate::dst::DstDecoder> },
    /// DST-compressed DFF: (file offset, length) of every frame.
    DffDst { file: File, index: Vec<(u64, u32)>, dst: crate::dst::DstDecoder },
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
        out.push((sub, (from - origin) as f64 * 8.0 / area.dsd_rate as f64));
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
    /// Some when the track can be sent as native DSD: an SACD ISO track or a DST-compressed
    /// DFF, at DSD64, in stereo or with 3 to 6 channels.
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
            let dst = area.dst.then(|| crate::dst::DstDecoder::new(ch, FRAME));
            let (from, to) = sacd_span(area, track, disc.locate(last).map(|l| l.1).unwrap_or(track));
            (Frames::Sacd { frames: crate::sacd::TrackFrames::new(path, area, track)?, dst }, ch, from, to.saturating_sub(from))
        } else if lower.ends_with(".dff") {
            let Some((file, index, ch)) = dff_dst_index(path)? else { return Ok(None) };
            let frames = index.len() as u64;
            (Frames::DffDst { file, index, dst: crate::dst::DstDecoder::new(ch, FRAME) }, ch, 0, frames * FRAME as u64)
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
        Ok(Some(DsfStream { src, in_ch, out_ch, first, total, header, cached: None, label: crate::errlog::source(path, subtrack), bad: Default::default() }))
    }

    /// Channels in the source, and in the DSF (3 to 5 become 5.1, the missing ones silent).
    pub fn channels(&self) -> (usize, usize) {
        (self.in_ch, self.out_ch)
    }

    pub fn len(&self) -> u64 {
        HEADER as u64 + self.total.div_ceil(BLOCK as u64) * (self.out_ch * BLOCK) as u64
    }

    /// Source frame `index` as plain DSD (an SACD area's timecode, or a DFF's frame number);
    /// silence if it cannot be read or unpacked.
    fn fetch(&mut self, index: u64) -> Result<()> {
        if self.cached.as_ref().is_some_and(|c| c.0 == index) {
            return Ok(());
        }
        let size = FRAME * self.in_ch;
        let mut dsd = vec![SILENCE; size];
        match &mut self.src {
            Frames::Sacd { frames, dst } => match frames.frame_at(index as u32)? {
                Some(f) => match dst {
                    Some(d) => {
                        if d.decode(&f.data, &mut dsd).is_err() {
                            dsd.fill(SILENCE);
                            self.bad.insert(index);
                        }
                    }
                    None => {
                        let n = f.data.len().min(size);
                        dsd[..n].copy_from_slice(&f.data[..n]);
                    }
                },
                None => {
                    self.bad.insert(index);
                }
            },
            Frames::DffDst { file, index: table, dst } => {
                if let Some((off, len)) = table.get(index as usize) {
                    let mut packed = vec![0u8; *len as usize];
                    file.seek(SeekFrom::Start(*off))?;
                    file.read_exact(&mut packed)?;
                    if dst.decode(&packed, &mut dsd).is_err() {
                        dsd.fill(SILENCE);
                        self.bad.insert(index);
                    }
                }
            }
        }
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
                    let (sid, slen) = (&prop[p..p + 4], be64(&prop, p + 4) as usize);
                    match sid {
                        b"FS  " if p + 16 <= prop.len() => freq = u32::from_be_bytes(prop[p + 12..p + 16].try_into().unwrap()),
                        b"CHNL" if p + 14 <= prop.len() => channels = u16::from_be_bytes([prop[p + 12], prop[p + 13]]) as usize,
                        b"CMPR" if p + 16 <= prop.len() => is_dst = &prop[p + 12..p + 16] == b"DST ",
                        _ => {}
                    }
                    p += 12 + slen + (slen & 1);
                }
            }
            b"DST " => dst_chunk = Some((pos + 12, len)),
            b"DSTI" => {
                let mut raw = vec![0u8; len as usize];
                file.read_exact(&mut raw)?;
                index = raw.chunks_exact(12).map(|e| (be64(e, 0), u32::from_be_bytes(e[8..12].try_into().unwrap()))).collect();
            }
            _ => {}
        }
        pos += 12 + len + (len & 1);
        if pos >= size {
            break;
        }
    }
    let Some((start, len)) = dst_chunk else { return Ok(None) };
    if !is_dst || freq != 2_822_400 {
        return Ok(None);
    }
    if index.is_empty() {
        let (mut p, end) = (start, start + len);
        while p + 12 <= end {
            let Some((id, n)) = chunk(&mut file, p) else { break };
            if &id == b"DSTF" {
                index.push((p + 12, n as u32));
            }
            p += 12 + n + (n & 1);
        }
    }
    Ok(Some((file, index, channels)))
}
