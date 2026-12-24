//! SACD ISO (Scarlet Book) reader: disc/area TOCs, track text, and audio frame extraction.
//! Layout knowledge follows sacd-ripper and foo_input_sacd (Maxim V. Anisiutkin); see Credits
//! in README.md.

use anyhow::{anyhow, bail, Result};
use crate::vfs::File;
use std::io::{Read, Seek, SeekFrom};

const LSN: usize = 2048;
const MASTER_TOC: u32 = 510;
pub const FRAMES_PER_SEC: u32 = 75;

fn be16(d: &[u8], o: usize) -> usize {
    u16::from_be_bytes([d[o], d[o + 1]]) as usize
}
fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

/// NUL-terminated disc text. Charsets 1/2/7 are ISO 646 / 8859-1; others are tried as UTF-8.
fn text(d: &[u8], off: usize, charset: u8) -> String {
    if off == 0 || off >= d.len() {
        return String::new();
    }
    let s = &d[off..];
    let s = &s[..s.iter().position(|b| *b == 0).unwrap_or(s.len())];
    match charset {
        1 | 2 | 7 => s.iter().map(|b| *b as char).collect::<String>().trim().to_string(),
        _ => String::from_utf8_lossy(s).trim().to_string(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct SacdTrack {
    pub title: String,
    pub performer: String,
    /// Start and length in 1/75 s frames on the area timeline.
    pub start: u32,
    pub frames: u32,
    pub start_lsn: u32,
    pub length_lsn: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Area {
    pub channels: u16,
    pub dst: bool,
    /// DSD sample rate in Hz (2822400 for standard SACD).
    pub dsd_rate: u32,
    /// The area's sectors, `first_lsn..=last_lsn`: at least one, and none past the end of the
    /// image, so `last_lsn + 1` fits in a u32.
    pub first_lsn: u32,
    pub last_lsn: u32,
    pub tracks: Vec<SacdTrack>,
}

#[derive(Clone, Debug, Default)]
pub struct Disc {
    pub album: String,
    pub artist: String,
    pub year: String,
    pub stereo: Option<Area>,
    pub multi: Option<Area>,
}

pub struct Image {
    file: File,
    sector_size: u64,
    skip: u64,
}

impl Image {
    pub fn open(path: &str) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut id = [0u8; 8];
        for (sector_size, skip) in [(2048u64, 0u64), (2064, 12)] {
            file.seek(SeekFrom::Start(MASTER_TOC as u64 * sector_size + skip))?;
            if file.read_exact(&mut id).is_ok() && &id == b"SACDMTOC" {
                return Ok(Image { file, sector_size, skip });
            }
        }
        bail!("{path} is not an SACD image")
    }

    fn read(&mut self, lsn: u32, count: usize) -> Result<Vec<u8>> {
        let mut out = vec![0u8; count * LSN];
        if self.skip == 0 {
            self.file.seek(SeekFrom::Start(lsn as u64 * self.sector_size))?;
            self.file.read_exact(&mut out)?;
        } else {
            for i in 0..count {
                self.file.seek(SeekFrom::Start((lsn as u64 + i as u64) * self.sector_size + self.skip))?;
                self.file.read_exact(&mut out[i * LSN..(i + 1) * LSN])?;
            }
        }
        Ok(out)
    }

    /// The 10 master TOC sectors (510-519) as stored: what the SACD metabase's store id is
    /// the MD5 of.
    pub fn master_toc(&mut self) -> Result<Vec<u8>> {
        self.read(MASTER_TOC, 10)
    }

    pub fn disc(&mut self) -> Result<Disc> {
        let m = self.read(MASTER_TOC, 2)?;
        let charset = m[138] & 7;
        let t = &m[LSN..];
        let mut disc = Disc::default();
        if &t[..8] == b"SACDText" {
            let s = |pos: usize| text(t, be16(t, pos), charset);
            disc.album = [s(16), s(32)].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
            disc.artist = [s(18), s(34)].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
        }
        let year = be16(&m, 120);
        if year > 0 {
            disc.year = year.to_string();
        }
        // Whole sectors in the image, at most as many as a sector number counts. Seeking to
        // the end gives the size of a block device too.
        let sectors = (self.file.seek(SeekFrom::End(0))? / self.sector_size).min(u32::MAX as u64) as u32;
        for (start, size) in [(be32(&m, 64), be16(&m, 84)), (be32(&m, 72), be16(&m, 86))] {
            if start == 0 || size == 0 {
                continue;
            }
            let Ok(data) = self.read(start, size.min(96)) else { continue };
            if let Ok((area, stereo)) = parse_area(&data, sectors) {
                if stereo {
                    disc.stereo = Some(area);
                } else {
                    disc.multi = Some(area);
                }
            }
        }
        if disc.stereo.is_none() && disc.multi.is_none() {
            bail!("no readable audio area");
        }
        Ok(disc)
    }
}

/// An area TOC, in an image of `sectors` sectors: the area is cut at the image's last sector.
fn parse_area(d: &[u8], sectors: u32) -> Result<(Area, bool)> {
    if &d[..8] != b"TWOCHTOC" && &d[..8] != b"MULCHTOC" {
        bail!("bad area TOC");
    }
    let channels = d[32] as u16;
    if !(1..=6).contains(&channels) {
        bail!("bad channel count");
    }
    let (first_lsn, last_lsn) = (be32(d, 72), be32(d, 76));
    // An area that ends before it starts, or starts past the end of the image, has nothing to
    // read. One that runs past the end of the image is cut there.
    if first_lsn > last_lsn || first_lsn >= sectors {
        bail!("bad area TOC");
    }
    let last_lsn = last_lsn.min(sectors - 1);
    let count = d[69] as usize;
    let charset = d[90] & 7;
    let mut area = Area {
        channels,
        dst: d[21] & 0x0f == 0,
        dsd_rate: match d[20] {
            5 => 128 * 44100,
            6 => 256 * 44100,
            _ => 64 * 44100,
        },
        first_lsn,
        last_lsn,
        tracks: vec![SacdTrack::default(); count],
    };
    let stereo = channels == 2 && d[33] & 0x1f == 0;
    let end = (be16(d, 10) * LSN).min(d.len());
    let (mut pos, mut have_lsn, mut have_time, mut have_text) = (LSN, false, false, false);
    while pos + LSN <= end {
        let p = &d[pos..end];
        match &p[..8] {
            b"SACDTTxt" => {
                if !have_text {
                    have_text = true;
                    for (i, tr) in area.tracks.iter_mut().enumerate() {
                        let mut tp = be16(p, 8 + 2 * i);
                        if tp == 0 || tp + 4 > p.len() {
                            continue;
                        }
                        let items = p[tp];
                        tp += 4;
                        for j in 0..items {
                            if tp + 2 >= p.len() {
                                break;
                            }
                            let kind = p[tp];
                            tp += 2;
                            match kind {
                                1 => tr.title = text(p, tp, charset),
                                2 => tr.performer = text(p, tp, charset),
                                _ => {}
                            }
                            if j + 1 < items {
                                while tp < p.len() && p[tp] != 0 {
                                    tp += 1;
                                }
                                while tp < p.len() && p[tp] == 0 {
                                    tp += 1;
                                }
                            }
                        }
                    }
                }
                pos += LSN;
            }
            b"SACD_IGL" => pos += 2 * LSN,
            b"SACD_ACC" => pos += 32 * LSN,
            b"SACDTRL1" => {
                for (i, tr) in area.tracks.iter_mut().enumerate() {
                    tr.start_lsn = be32(p, 8 + 4 * i);
                    tr.length_lsn = be32(p, 8 + 1020 + 4 * i);
                }
                have_lsn = true;
                pos += LSN;
            }
            b"SACDTRL2" => {
                let tc = |o: usize| (p[o] as u32 * 60 + p[o + 1] as u32) * FRAMES_PER_SEC + p[o + 2] as u32;
                for (i, tr) in area.tracks.iter_mut().enumerate() {
                    tr.start = tc(8 + 4 * i);
                    tr.frames = tc(8 + 1020 + 4 * i);
                }
                have_time = true;
                pos += LSN;
            }
            _ => break,
        }
    }
    if count > 0 && !(have_lsn && have_time) {
        bail!("area has no track list");
    }
    Ok((area, stereo))
}

/// One audio frame (1/75 s): its timecode in frames and the raw DSD or DST payload.
pub struct Frame {
    pub time: u32,
    pub data: Vec<u8>,
}

/// More data than a frame holds, with room to spare: six channels of DSD256 take 112,896
/// bytes a frame. A frame that grows past this is damage.
const MAX_FRAME: usize = 1 << 20;

/// Sequential frame reader over an audio area.
pub struct FrameReader {
    img: Image,
    next_lsn: u32,
    last_lsn: u32,
    buf: Vec<u8>,
    /// Sectors currently held in `buf`, and the index of the next one to parse.
    held: usize,
    at: usize,
    cur: Option<Frame>,
    pending: std::collections::VecDeque<Frame>,
}

impl FrameReader {
    pub fn new(path: &str, area: &Area, lsn: u32) -> Result<Self> {
        let mut r = FrameReader {
            img: Image::open(path)?,
            next_lsn: 0,
            last_lsn: area.last_lsn,
            buf: Vec::new(),
            held: 0,
            at: 0,
            cur: None,
            pending: Default::default(),
        };
        r.jump(lsn.clamp(area.first_lsn, area.last_lsn));
        Ok(r)
    }

    pub fn jump(&mut self, lsn: u32) {
        self.next_lsn = lsn;
        self.held = 0;
        self.at = 0;
        self.cur = None;
        self.pending.clear();
    }

    /// Next complete frame, or None at the end of the area.
    pub fn next(&mut self) -> Result<Option<Frame>> {
        loop {
            if let Some(f) = self.pending.pop_front() {
                return Ok(Some(f));
            }
            if self.at == self.held {
                if self.next_lsn > self.last_lsn {
                    return Ok(self.cur.take());
                }
                let n = ((self.last_lsn - self.next_lsn + 1) as usize).min(64);
                self.buf = self.img.read(self.next_lsn, n)?;
                self.next_lsn += n as u32;
                self.held = n;
                self.at = 0;
            }
            let s = &self.buf[self.at * LSN..(self.at + 1) * LSN];
            self.at += 1;
            let dst = s[0] & 1 != 0;
            let frame_infos = ((s[0] >> 2) & 7) as usize;
            let packets = ((s[0] >> 5) & 7) as usize;
            let info_size = if dst { 4 } else { 3 };
            let mut off = 1 + 2 * packets + info_size * frame_infos;
            let mut starts = 0;
            for i in 0..packets {
                let (a, b) = (s[1 + 2 * i], s[2 + 2 * i]);
                let (start, kind, len) = (a & 0x80 != 0, (a >> 3) & 7, ((a as usize & 7) << 8) | b as usize);
                if off + len > LSN {
                    self.cur = None; // damaged sector: drop the frame in progress
                    break;
                }
                if kind == 2 {
                    if start {
                        let fi = 1 + 2 * packets + info_size * starts.min(frame_infos.saturating_sub(1));
                        let time = (s[fi] as u32 * 60 + s[fi + 1] as u32) * FRAMES_PER_SEC + s[fi + 2] as u32;
                        starts += 1;
                        if let Some(f) = self.cur.replace(Frame { time, data: Vec::with_capacity(32768) }) {
                            self.pending.push_back(f);
                        }
                    }
                    if let Some(f) = self.cur.as_mut() {
                        f.data.extend_from_slice(&s[off..off + len]);
                        if f.data.len() > MAX_FRAME {
                            self.cur = None; // a frame that never ends: drop it
                        }
                    }
                }
                off += len;
            }
        }
    }
}

pub fn open_disc(path: &str) -> Result<Disc> {
    Image::open(path)?.disc()
}

impl Disc {
    /// Area for a playlist subtrack number (1000s digit: 0 = stereo, 1 = multichannel).
    pub fn locate(&self, subtrack: u32) -> Result<(&Area, &SacdTrack)> {
        let area = if subtrack >= 1000 { &self.multi } else { &self.stereo };
        let area = area.as_ref().ok_or_else(|| anyhow!("area missing"))?;
        let tr = area.tracks.get(((subtrack % 1000) as usize).wrapping_sub(1)).ok_or_else(|| anyhow!("track missing"))?;
        Ok((area, tr))
    }
}

/// Random access to the audio frames of one track, by frame number within the track.
pub struct TrackFrames {
    reader: FrameReader,
    track: SacdTrack,
    first_lsn: u32,
    /// Area timecode of the frame `reader.next()` will return, when known.
    upcoming: Option<u32>,
}

impl TrackFrames {
    pub fn new(path: &str, area: &Area, track: &SacdTrack) -> Result<Self> {
        Ok(TrackFrames {
            reader: FrameReader::new(path, area, track.start_lsn)?,
            track: track.clone(),
            first_lsn: area.first_lsn,
            upcoming: None,
        })
    }

    /// The frame at area time `want` (1/75 s units): this track's, or one just before or after
    /// it (None where the area has none).
    pub fn frame_at(&mut self, want: u32) -> Result<Option<Frame>> {
        if self.upcoming != Some(want) {
            // Land a little before the frame by sector estimate, backing off if that overshoots.
            let index = want as i64 - self.track.start as i64;
            let guess = self.track.start_lsn as i64
                + index * self.track.length_lsn as i64 / self.track.frames.max(1) as i64;
            let mut est = (guess.max(0) as u32).saturating_sub(32).max(self.first_lsn);
            loop {
                self.reader.jump(est);
                let Some(mut f) = self.reader.next()? else { return Ok(None) };
                if f.time > want && est > self.first_lsn {
                    est = est.saturating_sub((f.time - want) * 16 + 64).max(self.first_lsn);
                    continue;
                }
                while f.time < want {
                    match self.reader.next()? {
                        Some(n) => f = n,
                        None => return Ok(None),
                    }
                }
                self.upcoming = Some(f.time + 1);
                return Ok((f.time == want).then_some(f));
            }
        }
        let f = self.reader.next()?;
        self.upcoming = f.as_ref().map(|f| f.time + 1);
        Ok(f.filter(|f| f.time == want))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the test images keep their stereo area's TOC.
    const AREA_TOC: u32 = 544;

    /// A test image's file, removed when dropped.
    struct TestImage(String);

    impl Drop for TestImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// An image of `sectors` sectors of 2048 bytes: a master TOC, a stereo area TOC that
    /// gives the area as sectors `first..=last` and one track starting at `first`, and the
    /// sectors in `audio`, by number.
    fn image(name: &str, sectors: u32, first: u32, last: u32, audio: &[(u32, Vec<u8>)]) -> TestImage {
        let mut img = vec![0u8; sectors as usize * LSN];
        let mut put = |lsn: u32, at: usize, bytes: &[u8]| {
            let o = lsn as usize * LSN + at;
            img[o..o + bytes.len()].copy_from_slice(bytes);
        };
        put(MASTER_TOC, 0, b"SACDMTOC");
        put(MASTER_TOC, 64, &AREA_TOC.to_be_bytes()); // the stereo area's TOC
        put(MASTER_TOC, 84, &3u16.to_be_bytes()); // and its sectors
        put(AREA_TOC, 0, b"TWOCHTOC");
        put(AREA_TOC, 10, &3u16.to_be_bytes());
        put(AREA_TOC, 21, &[1]); // plain DSD
        put(AREA_TOC, 32, &[2]); // two channels
        put(AREA_TOC, 69, &[1]); // one track
        put(AREA_TOC, 72, &first.to_be_bytes());
        put(AREA_TOC, 76, &last.to_be_bytes());
        put(AREA_TOC + 1, 0, b"SACDTRL1");
        put(AREA_TOC + 1, 8, &first.to_be_bytes()); // the track's first sector
        put(AREA_TOC + 1, 8 + 1020, &100u32.to_be_bytes()); // and how many it has
        put(AREA_TOC + 2, 0, b"SACDTRL2");
        put(AREA_TOC + 2, 8 + 1020, &[0, 10, 0]); // the track is 10 s long, from 0
        for (lsn, sector) in audio {
            put(*lsn, 0, sector);
        }
        let path = std::env::temp_dir().join(format!("barfoo-sacd-{name}-{}.iso", std::process::id()));
        std::fs::write(&path, img).unwrap();
        TestImage(path.to_string_lossy().into_owned())
    }

    /// An audio sector of plain DSD with one packet of `len` bytes: the start of a frame at
    /// area time `start` (in 1/75 s), or more of the frame in progress.
    fn audio(start: Option<u32>, len: usize) -> Vec<u8> {
        let mut s = vec![0u8; LSN];
        let infos = start.is_some() as usize;
        s[0] = ((1 << 5) | (infos << 2)) as u8; // one packet, and a frame's time if one starts
        s[1] = ((infos << 7) | (2 << 3) | (len >> 8)) as u8; // audio, a frame's start or not
        s[2] = len as u8;
        if let Some(t) = start {
            s[3..6].copy_from_slice(&[(t / 75 / 60) as u8, (t / 75 % 60) as u8, (t % 75) as u8]);
        }
        let off = 3 + 3 * infos;
        s[off..off + len].fill(0x69);
        s
    }

    /// Track 1 read as decode.rs and dsdpad.rs read it: its frames from its start to the end
    /// of the area as (time, bytes), and the time of the frame found by seeking to `want`.
    fn play(path: &str, want: u32) -> Result<(Vec<(u32, usize)>, Option<u32>)> {
        let disc = open_disc(path)?;
        let (area, track) = disc.locate(1)?;
        let mut reader = FrameReader::new(path, area, track.start_lsn)?;
        let mut frames = Vec::new();
        while let Some(f) = reader.next()? {
            frames.push((f.time, f.data.len()));
        }
        let found = TrackFrames::new(path, area, track)?.frame_at(want)?;
        Ok((frames, found.map(|f| f.time)))
    }

    /// An area that ends before it starts, or starts past the end of the image, is refused:
    /// there is nothing in it to read.
    #[test]
    fn area_ending_before_its_start() {
        for (first, last) in [(700, 600), (5000, 6000), (u32::MAX, u32::MAX)] {
            let img = image("backwards", 1000, first, last, &[]);
            let err = play(&img.0, 0).unwrap_err();
            assert!(err.to_string().contains("no readable audio area"), "{first}..={last}: {err}");
        }
    }

    /// An area that runs to the last sector number there is: read to the end of the image,
    /// the frame in its last sector included, and no further.
    #[test]
    fn area_running_past_the_image() {
        let img = image("long-area", 1000, 0, u32::MAX, &[(999, audio(Some(150), 1000))]);
        let (frames, found) = play(&img.0, 150).unwrap();
        assert_eq!(frames, [(150, 1000)]);
        assert_eq!(found, Some(150));
    }

    /// A frame whose data runs on past the most a frame holds is dropped, and the frame after
    /// it is read as usual.
    #[test]
    fn frame_that_never_ends() {
        let first = 600;
        let more = (MAX_FRAME / 2045 + 1) as u32;
        let mut sectors = vec![(first, audio(Some(75), 2042))];
        sectors.extend((1..=more).map(|i| (first + i, audio(None, 2045))));
        let last = first + more + 1;
        sectors.push((last, audio(Some(76), 1000)));
        let img = image("long-frame", last + 1, first, last, &sectors);
        let (frames, found) = play(&img.0, 76).unwrap();
        assert_eq!(frames, [(76, 1000)]);
        assert_eq!(found, Some(76));
    }

    /// The converter's DSD reader gives a track its whole length: frames that are missing or cut
    /// short are filled with silence, so that the rest keeps its time.
    #[test]
    fn plain_dsd_keeps_its_time() {
        let sector = |time, len| {
            let mut s = audio(Some(time), len);
            s[6..6 + len].fill(0x35);
            s
        };
        let img = image("raw-dsd", 1000, 600, 999, &[(600, sector(0, 1000)), (601, sector(1, 900)), (602, sector(5, 1000))]);
        let t = crate::track::Track { path: img.0.clone(), subtrack: 1, ..Default::default() };
        let mut dsd = crate::dsdsrc::Dsd::open(&t).unwrap().unwrap();
        let mut all = Vec::new();
        while let Some(data) = dsd.next().unwrap() {
            all.extend(data);
        }
        let frame = 4704 * 2;
        let mut expected = vec![0x69; 750 * frame];
        for (at, len) in [(0, 1000), (1, 900), (5, 1000)] {
            expected[at * frame..at * frame + len].fill(0x35);
        }
        assert!(all == expected, "{}", all.len());
    }
}
