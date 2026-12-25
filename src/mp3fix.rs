//! Utilities > Rebuild MP3 stream: a real repair of an MP3's audio, done here rather than by
//! FFmpeg so that nothing is lost.
//!
//! - Every MPEG Layer III frame is found and checked; whatever sits between, before or after
//!   the frames that isn't audio (junk, damaged or cut-off frames, stray tags) is dropped.
//! - The Xing/Info header frame is written again with the true frame count, byte count and seek
//!   table, keeping its LAME tag (which carries the encoder delay and padding that gapless
//!   playback needs) with its checksums recomputed. A VBR file without one gets one; a VBRI
//!   header is replaced by a Xing one.
//! - The tags at the start (ID3v2) and the end (APEv2, Lyrics3, ID3v1) are kept byte for byte.
//!
//! The audio frames themselves are copied untouched.

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use anyhow::{bail, Context, Result};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Header {
    /// 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5.
    version: u8,
    bitrate_index: u8,
    rate_index: u8,
    padding: bool,
    mono: bool,
}

const RATES: [[u32; 3]; 4] = [[11025, 12000, 8000], [0, 0, 0], [22050, 24000, 16000], [44100, 48000, 32000]];
const KBPS_V1: [u32; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
const KBPS_V2: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

impl Header {
    /// A Layer III frame header (free-format bitrate is not supported).
    fn parse(b: &[u8]) -> Option<Header> {
        if b.len() < 4 || b[0] != 0xff || b[1] & 0xe0 != 0xe0 {
            return None;
        }
        let version = (b[1] >> 3) & 3;
        let layer = (b[1] >> 1) & 3;
        let bitrate_index = b[2] >> 4;
        let rate_index = (b[2] >> 2) & 3;
        if version == 1 || layer != 1 || bitrate_index == 0 || bitrate_index == 15 || rate_index == 3 || b[3] & 3 == 2 {
            return None;
        }
        Some(Header { version, bitrate_index, rate_index, padding: b[2] & 2 != 0, mono: b[3] >> 6 == 3 })
    }

    fn rate(&self) -> u32 {
        RATES[self.version as usize][self.rate_index as usize]
    }

    fn kbps(&self) -> u32 {
        let table = if self.version == 3 { KBPS_V1 } else { KBPS_V2 };
        table[self.bitrate_index as usize]
    }

    fn len(&self) -> usize {
        let per = if self.version == 3 { 144_000 } else { 72_000 };
        (per * self.kbps() / self.rate()) as usize + self.padding as usize
    }

    /// Where the Xing/Info word sits: after the header and the side information.
    fn xing_offset(&self) -> usize {
        4 + match (self.version == 3, self.mono) {
            (true, true) => 17,
            (true, false) => 32,
            (false, true) => 9,
            (false, false) => 17,
        }
    }

    /// Frames of one stream share version and sample rate.
    fn same_stream(&self, o: &Header) -> bool {
        self.version == o.version && self.rate_index == o.rate_index
    }
}

/// CRC-16 as the LAME tag uses it (polynomial 0x8005, reflected, starting at 0).
fn crc16(data: &[u8]) -> u16 {
    crc16_more(0, data)
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Where the audio lies between the tags: (start, end).
pub fn audio_region(d: &[u8]) -> (usize, usize) {
    let mut start = 0;
    // ID3v2 tags (there may be more than one).
    while d.len() >= start + 10 && &d[start..start + 3] == b"ID3" {
        let s = &d[start + 6..start + 10];
        if s.iter().any(|b| b & 0x80 != 0) {
            break;
        }
        let size = ((s[0] as usize) << 21) | ((s[1] as usize) << 14) | ((s[2] as usize) << 7) | s[3] as usize;
        let footer = if d[start + 5] & 0x10 != 0 { 10 } else { 0 };
        start = (start + 10 + size + footer).min(d.len());
    }
    let mut end = d.len();
    if end >= start + 128 && &d[end - 128..end - 125] == b"TAG" {
        end -= 128;
    }
    loop {
        if end >= start + 32 && &d[end - 32..end - 24] == b"APETAGEX" {
            // The size counts the 32-byte footer, so a smaller one is damage, not a tag.
            let size = le32(&d[end - 20..end - 16]) as usize;
            let header = if le32(&d[end - 12..end - 8]) & 0x8000_0000 != 0 { 32 } else { 0 };
            if size >= 32 && size + header <= end - start {
                end -= size + header;
                continue;
            }
        }
        if end >= start + 15 && &d[end - 9..end] == b"LYRICS200" {
            if let Some(size) = std::str::from_utf8(&d[end - 15..end - 9]).ok().and_then(|s| s.parse::<usize>().ok()) {
                if size + 15 <= end - start {
                    end -= size + 15;
                    continue;
                }
            }
        }
        break;
    }
    (start, end)
}

/// The kind of header frame found at the start of the audio.
#[derive(Clone, Copy, Debug, PartialEq)]
enum InfoKind {
    /// "Xing" or "Info", with the word's offset in the frame.
    Xing(usize),
    Vbri,
}

fn info_kind(frame: &[u8], h: &Header) -> Option<InfoKind> {
    let x = h.xing_offset();
    if frame.len() >= x + 8 && (&frame[x..x + 4] == b"Xing" || &frame[x..x + 4] == b"Info") {
        return Some(InfoKind::Xing(x));
    }
    if frame.len() >= 40 && &frame[36..40] == b"VBRI" {
        return Some(InfoKind::Vbri);
    }
    None
}

/// Does an existing Xing/Info frame give the right frame count, and a byte count that is the
/// stream's (header frame included) or, as some encoders write it, everything after the
/// leading tags?
fn counts_right(frame: &[u8], x: usize, audio: &[(usize, usize)], info_len: usize, from_start: usize) -> bool {
    let flags = be32(&frame[x + 4..x + 8]);
    if flags & 3 != 3 || frame.len() < x + 16 {
        return false;
    }
    let total = info_len + audio.iter().map(|(_, l)| l).sum::<usize>();
    let bytes = be32(&frame[x + 12..x + 16]) as usize;
    be32(&frame[x + 8..x + 12]) as usize == audio.len() && (bytes == total || bytes == from_start)
}

/// The parts of an existing Xing/Info frame worth keeping.
struct OldInfo {
    word: [u8; 4],
    quality: Option<[u8; 4]>,
    /// The 36-byte LAME (or FFmpeg "Lavf") tag, when its checksum shows it is genuine.
    lame: Option<Vec<u8>>,
}

fn old_info(frame: &[u8], x: usize) -> OldInfo {
    let flags = be32(&frame[x + 4..x + 8]);
    let mut p = x + 8;
    for (bit, size) in [(1, 4), (2, 4), (4, 100)] {
        if flags & bit != 0 {
            p += size;
        }
    }
    let quality = (flags & 8 != 0 && frame.len() >= p + 4).then(|| [frame[p], frame[p + 1], frame[p + 2], frame[p + 3]]);
    if quality.is_some() {
        p += 4;
    }
    // Genuine when its checksum agrees, or (the checksum also covers the counts, which may be
    // what was damaged) when it starts with an encoder's name ("LAME3.100", "Lavf", "GOGO"...).
    let lame = (frame.len() >= p + 36
        && (crc16(&frame[..p + 34]) == u16::from_be_bytes([frame[p + 34], frame[p + 35]])
            || frame[p..p + 4].iter().all(|b| b.is_ascii_alphanumeric())))
    .then(|| frame[p..p + 36].to_vec());
    OldInfo { word: [frame[x], frame[x + 1], frame[x + 2], frame[x + 3]], quality, lame }
}

/// A new Xing/Info frame for `frames` (offset, length) of `d`, modelled on `base` (the old
/// header frame's header, else the first audio frame's).
/// `cut_off`: the stream's last frame was lost, and the encoder padding with it.
fn build_info(d: &[u8], frames: &[(usize, usize)], base: &[u8], old: Option<&OldInfo>, vbr: bool, cut_off: bool) -> Vec<u8> {
    let mut hb = [base[0], base[1] | 1, base[2] & !2, base[3]]; // no CRC, no padding
    let h0 = Header::parse(&hb).expect("a frame header");
    let x = h0.xing_offset();
    let quality = old.and_then(|o| o.quality);
    let lame = old.and_then(|o| o.lame.clone());
    let need = x + 8 + 4 + 4 + 100 + quality.map_or(0, |_| 4) + lame.as_ref().map_or(0, |_| 36);
    // A higher bitrate (a longer frame) if what has to go in doesn't fit.
    let mut h = h0;
    while h.len() < need && h.bitrate_index < 14 {
        h.bitrate_index += 1;
    }
    hb[2] = (hb[2] & 0x0f) | (h.bitrate_index << 4);
    let len = h.len();
    let mut f = vec![0u8; len];
    f[..4].copy_from_slice(&hb);
    let word = old.map(|o| o.word).unwrap_or(if vbr { *b"Xing" } else { *b"Info" });
    f[x..x + 4].copy_from_slice(&word);
    let flags: u32 = 1 | 2 | 4 | if quality.is_some() { 8 } else { 0 };
    f[x + 4..x + 8].copy_from_slice(&flags.to_be_bytes());
    let audio: usize = frames.iter().map(|(_, l)| l).sum();
    let total = len + audio;
    f[x + 8..x + 12].copy_from_slice(&(frames.len() as u32).to_be_bytes());
    f[x + 12..x + 16].copy_from_slice(&(total as u32).to_be_bytes());
    // Seek table: where each hundredth of the playing time starts, from the first audio frame,
    // in 256ths of the stream (as LAME writes it, so the first entry is 0).
    let mut offsets = Vec::with_capacity(frames.len());
    let mut at = 0;
    for (_, l) in frames {
        offsets.push(at);
        at += l;
    }
    for i in 0..100 {
        let o = offsets.get(i * frames.len() / 100).copied().unwrap_or(total);
        f[x + 16 + i] = ((o as u64 * 256 / total as u64).min(255)) as u8;
    }
    let mut p = x + 116;
    if let Some(q) = quality {
        f[p..p + 4].copy_from_slice(&q);
        p += 4;
    }
    if let Some(l) = lame {
        f[p..p + 36].copy_from_slice(&l);
        if cut_off {
            // Encoder delay (12 bits) stays; the padding (12 bits) was in the lost frame, and
            // trimming it now would cut real audio from the new last frame.
            f[p + 22] &= 0xf0;
            f[p + 23] = 0;
        }
        f[p + 28..p + 32].copy_from_slice(&(total as u32).to_be_bytes());
        let mut music = 0u16;
        // CRC of all the audio after the header frame, carried on frame by frame.
        for (o, l) in frames {
            music = crc16_more(music, &d[*o..o + l]);
        }
        f[p + 32..p + 34].copy_from_slice(&music.to_be_bytes());
        let tag = crc16(&f[..p + 34]);
        f[p + 34..p + 36].copy_from_slice(&tag.to_be_bytes());
    }
    f
}

fn crc16_more(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xa001 } else { crc >> 1 };
        }
    }
    crc
}

/// What a repair found and did.
#[derive(Debug, Default, PartialEq)]
pub struct Report {
    pub frames: usize,
    /// Bytes dropped that weren't audio (junk, damaged or cut-off frames, stray tags).
    pub junk: usize,
    pub header: HeaderChange,
    /// The repaired file differs from the original.
    pub changed: bool,
}

#[derive(Debug, Default, PartialEq)]
pub enum HeaderChange {
    #[default]
    None,
    Updated,
    Added,
    ReplacedVbri,
}

impl Report {
    /// A line for the progress window, or None when the file was already sound.
    pub fn note(&self) -> Option<String> {
        if !self.changed {
            return None;
        }
        let mut parts = Vec::new();
        if self.junk > 0 {
            parts.push(format!("dropped {} bytes that weren't audio", self.junk));
        }
        match self.header {
            HeaderChange::None => {}
            HeaderChange::Updated => parts.push("corrected the frame count and seek table".into()),
            HeaderChange::Added => parts.push("added a VBR header (frame count and seek table)".into()),
            HeaderChange::ReplacedVbri => parts.push("replaced the VBRI header with a Xing one".into()),
        }
        if parts.is_empty() {
            parts.push("rewrote the stream".into());
        }
        Some(format!("{} frames; {}", self.frames, parts.join(", ")))
    }
}

/// The repaired bytes of an MP3 file, and what was done.
pub fn rebuild(d: &[u8]) -> Result<(Vec<u8>, Report)> {
    let (start, end) = audio_region(d);
    let mut frames: Vec<(usize, usize)> = Vec::new();
    let mut stream: Option<Header> = None;
    let mut junk = 0usize;
    let mut pos = start;
    while pos + 4 <= end {
        if let Some(h) = Header::parse(&d[pos..end]) {
            let len = h.len();
            let fits = pos + len <= end;
            let next = |at: usize| at == end || Header::parse(&d[at..end]).is_some_and(|n| n.same_stream(&h));
            let ok = fits
                && match stream {
                    // The stream starts where three frames follow one another.
                    None => next(pos + len) && (pos + len == end || {
                        let h2 = Header::parse(&d[pos + len..end]).unwrap();
                        pos + len + h2.len() <= end && next(pos + len + h2.len())
                    }),
                    Some(s) if !s.same_stream(&h) => false,
                    // Where the next frame confirms it; or straight after the previous frame
                    // (in step) when no run of real frames starts inside it, which makes it
                    // the last frame before junk or the end rather than a stray header in
                    // junk that would swallow the frame after it.
                    Some(_) => {
                        next(pos + len)
                            || (frames.last().is_some_and(|(o, l)| o + l == pos)
                                && !(pos + 1..pos + len).any(|q| {
                                    Header::parse(&d[q..end]).is_some_and(|h2| {
                                        h2.same_stream(&h) && q + h2.len() <= end && next(q + h2.len())
                                    })
                                }))
                    }
                };
            if ok {
                stream.get_or_insert(h);
                frames.push((pos, len));
                pos += len;
                continue;
            }
        }
        // Where three frames of another kind follow one another, it is audio and not junk.
        if let (Some(s), Some(h)) = (stream, Header::parse(&d[pos..end])) {
            let (mut at, mut run) = (pos, 0);
            while run < 3 && Header::parse(&d[at..end]).is_some_and(|n| n.same_stream(&h) && at + n.len() <= end) {
                at += Header::parse(&d[at..end]).unwrap().len();
                run += 1;
            }
            if run == 3 && !s.same_stream(&h) {
                bail!("the file joins audio of different kinds (another sample rate, say); left alone");
            }
        }
        pos += 1;
        junk += 1;
    }
    // A cut-off frame of the stream after the last whole one: the end of the audio was lost.
    let last_end = frames.last().map_or(start, |(o, l)| o + l);
    let cut_off = stream.is_some_and(|s| Header::parse(&d[last_end..end]).is_some_and(|h| h.same_stream(&s)));
    junk += end.saturating_sub(pos);
    if frames.is_empty() {
        bail!("no MP3 (MPEG Layer III) audio found");
    }
    if junk > (end - start) / 2 {
        bail!("more than half the file isn't MP3 audio; left alone");
    }
    // A header frame at the start of the audio is replaced, not kept as audio.
    let first = Header::parse(&d[frames[0].0..]).unwrap();
    let kind = info_kind(&d[frames[0].0..frames[0].0 + frames[0].1], &first);
    let (old_frame, audio) = match kind {
        Some(k) => (Some((frames[0], k)), &frames[1..]),
        None => (None, &frames[..]),
    };
    if audio.is_empty() {
        bail!("the file holds no audio frames");
    }
    let vbr = audio.iter().any(|(o, _)| Header::parse(&d[*o..]).unwrap().bitrate_index != Header::parse(&d[audio[0].0..]).unwrap().bitrate_index);
    let (info, header) = match old_frame {
        // A header that already counts the frames and bytes right is kept as it is.
        Some(((o, l), InfoKind::Xing(x))) if counts_right(&d[o..o + l], x, audio, l, d.len() - start) => {
            (Some(d[o..o + l].to_vec()), HeaderChange::None)
        }
        Some(((o, l), InfoKind::Xing(x))) => {
            let old = old_info(&d[o..o + l], x);
            (Some(build_info(d, audio, &d[o..o + 4], Some(&old), vbr, cut_off)), HeaderChange::Updated)
        }
        Some(((o, _), InfoKind::Vbri)) => (Some(build_info(d, audio, &d[o..o + 4], None, true, cut_off)), HeaderChange::ReplacedVbri),
        None if vbr => (Some(build_info(d, audio, &d[audio[0].0..audio[0].0 + 4], None, true, cut_off)), HeaderChange::Added),
        None => (None, HeaderChange::None),
    };
    let mut out = Vec::with_capacity(d.len());
    out.extend_from_slice(&d[..start]);
    if let Some(i) = &info {
        out.extend_from_slice(i);
    }
    for (o, l) in audio {
        out.extend_from_slice(&d[*o..o + l]);
    }
    out.extend_from_slice(&d[end..]);
    let changed = out != d;
    let header = if changed { header } else { HeaderChange::None };
    Ok((out, Report { frames: audio.len(), junk, header, changed }))
}

/// Repair an MP3 file in place (through a temporary file, keeping its permissions). The file
/// is only rewritten when something needed repairing.
pub fn repair(path: &str) -> Result<Report> {
    let d = std::fs::read(path).with_context(|| format!("read {path}"))?;
    let (out, report) = rebuild(&d)?;
    if report.changed {
        crate::tags::replace(path, |_, to| std::fs::write(to, &out).context("write the repaired file"))?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Layer III frame: MPEG-1, 44.1 kHz, stereo, no CRC.
    fn frame(kbps_index: u8, fill: u8) -> Vec<u8> {
        let hb = [0xff, 0xfb, kbps_index << 4, 0x00];
        let h = Header::parse(&hb).unwrap();
        let mut f = vec![fill; h.len()];
        f[..4].copy_from_slice(&hb);
        f
    }

    #[test]
    fn header_maths() {
        let h = Header::parse(&[0xff, 0xfb, 0x90, 0x00]).unwrap();
        assert_eq!((h.kbps(), h.rate(), h.len(), h.xing_offset()), (128, 44100, 417, 36));
        assert_eq!(Header::parse(&[0xff, 0xfb, 0x92, 0x00]).unwrap().len(), 418);
        assert!(Header::parse(&[0xff, 0xfd, 0x90, 0x00]).is_none()); // Layer II
        assert_eq!(crc16(b"123456789"), 0xbb3d);
    }

    #[test]
    fn clean_cbr_is_left_alone() {
        let mut d = b"ID3\x03\x00\x00\x00\x00\x00\x05hello".to_vec();
        for _ in 0..10 {
            d.extend(frame(9, 0x55));
        }
        d.extend(b"TAG");
        d.extend(vec![0u8; 125]);
        let (out, r) = rebuild(&d).unwrap();
        assert!(!r.changed);
        assert_eq!(out, d);
        assert_eq!(r.frames, 10);
    }

    #[test]
    fn junk_and_cut_off_frame_go_tags_stay() {
        let id3 = b"ID3\x03\x00\x00\x00\x00\x00\x05hello".to_vec();
        let mut d = id3.clone();
        d.extend(b"garbage\xff\xfb");
        for i in 0..6 {
            d.extend(frame(9, 0x10 + i));
            if i == 2 {
                d.extend(b"\x00\x00junk junk");
            }
        }
        let cut = frame(9, 0x77);
        d.extend(&cut[..100]);
        let tail = [b"TAG".to_vec(), vec![1u8; 125]].concat();
        d.extend(&tail);
        let (out, r) = rebuild(&d).unwrap();
        assert!(r.changed);
        assert_eq!(r.frames, 6);
        assert_eq!(r.junk, 9 + 11 + 100);
        assert!(out.starts_with(&id3));
        assert!(out.ends_with(&tail));
        assert_eq!(out.len(), id3.len() + 6 * 417 + tail.len());
        // Repairing again changes nothing.
        let (again, r2) = rebuild(&out).unwrap();
        assert!(!r2.changed);
        assert_eq!(again, out);
    }

    #[test]
    fn stray_header_in_junk_does_not_swallow_a_frame() {
        let mut clean = Vec::new();
        for i in 0..8 {
            clean.extend(frame(9, 0x20 + i));
        }
        let mut d = clean[..417 * 4].to_vec();
        d.extend(b"\xff\xfb\xb0\x00junk"); // looks like a 192 kbit/s frame
        d.extend(&clean[417 * 4..]);
        let (out, r) = rebuild(&d).unwrap();
        assert_eq!(out, clean);
        assert_eq!((r.frames, r.junk), (8, 8));
    }

    #[test]
    fn vbr_gets_a_header_and_a_wrong_one_is_corrected() {
        let mut d = Vec::new();
        for i in 0..20 {
            d.extend(frame(if i % 2 == 0 { 9 } else { 11 }, 0x33));
        }
        let (out, r) = rebuild(&d).unwrap();
        assert_eq!(r.header, HeaderChange::Added);
        let h = Header::parse(&out).unwrap();
        let x = h.xing_offset();
        assert_eq!(&out[x..x + 4], b"Xing");
        assert_eq!(be32(&out[x + 8..]), 20);
        assert_eq!(be32(&out[x + 12..]) as usize, out.len());
        assert_eq!(out[x + 16], 0);
        // Spoil the frame count: the repair puts it right, and stops there.
        let mut bad = out.clone();
        bad[x + 11] = 99;
        let (fixed, r2) = rebuild(&bad).unwrap();
        assert_eq!(r2.header, HeaderChange::Updated);
        assert_eq!(fixed, out);
        assert!(!rebuild(&fixed).unwrap().1.changed);
    }

    #[test]
    fn lame_tag_kept_with_fresh_checksums() {
        let mut audio = Vec::new();
        for _ in 0..8 {
            audio.extend(frame(9, 0x42));
        }
        // An Info frame with a LAME tag (delay/padding bytes 0xab 0xcd 0xef), counts wrong.
        let mut info = frame(9, 0);
        let x = 36;
        info[x..x + 4].copy_from_slice(b"Info");
        info[x + 4..x + 8].copy_from_slice(&15u32.to_be_bytes());
        info[x + 8..x + 12].copy_from_slice(&3u32.to_be_bytes());
        let p = x + 120;
        info[p..p + 9].copy_from_slice(b"LAME3.100");
        info[p + 21..p + 24].copy_from_slice(&[0xab, 0xcd, 0xef]);
        let c = crc16(&info[..p + 34]);
        info[p + 34..p + 36].copy_from_slice(&c.to_be_bytes());
        let d = [info.clone(), audio.clone()].concat();
        let (out, r) = rebuild(&d).unwrap();
        assert_eq!(r.header, HeaderChange::Updated);
        assert_eq!(be32(&out[x + 8..]), 8);
        assert_eq!(&out[p..p + 9], b"LAME3.100");
        assert_eq!(&out[p + 21..p + 24], &[0xab, 0xcd, 0xef]);
        assert_eq!(u16::from_be_bytes([out[p + 32], out[p + 33]]), crc16(&audio));
        assert_eq!(u16::from_be_bytes([out[p + 34], out[p + 35]]), crc16(&out[..p + 34]));
        assert_eq!(&out[info.len()..], &audio[..]);
    }

    #[test]
    fn tail_tags_found() {
        let mut d = frame(9, 0x55);
        let ape_start = d.len();
        let mut ape = vec![0u8; 50];
        let mut footer = b"APETAGEX".to_vec();
        footer.extend(2000u32.to_le_bytes());
        footer.extend(((50 + 32) as u32).to_le_bytes());
        footer.extend(1u32.to_le_bytes());
        footer.extend(0u32.to_le_bytes());
        footer.extend([0u8; 8]);
        ape.extend(footer);
        d.extend(&ape);
        d.extend(b"TAG");
        d.extend(vec![0u8; 125]);
        assert_eq!(audio_region(&d), (0, ape_start));
    }

    #[test]
    fn damaged_ape_footer_is_audio() {
        // A footer whose size is too small to count itself (0 here): not a tag, and no loop.
        let mut d = frame(9, 0x55);
        let mut footer = b"APETAGEX".to_vec();
        footer.extend(2000u32.to_le_bytes());
        footer.extend(0u32.to_le_bytes());
        footer.extend(0u32.to_le_bytes());
        footer.extend(0u32.to_le_bytes());
        footer.extend([0u8; 8]);
        d.extend(&footer);
        assert_eq!(audio_region(&d), (0, d.len()));
    }
}

#[cfg(test)]
mod live {
    /// BARFOO_MP3_IN=<file> BARFOO_MP3_OUT=<file> cargo test mp3fix::live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn rebuild_file() {
        let d = std::fs::read(std::env::var("BARFOO_MP3_IN").unwrap()).unwrap();
        let (out, r) = super::rebuild(&d).unwrap();
        println!("REPORT {:?} {:?}", r, r.note());
        std::fs::write(std::env::var("BARFOO_MP3_OUT").unwrap(), out).unwrap();
    }
}
