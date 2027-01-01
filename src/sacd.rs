//! SACD ISO (Scarlet Book) reader: disc/area TOCs, track text, and audio frame extraction.
//! Layout knowledge follows sacd-ripper and foo_input_sacd (Maxim V. Anisiutkin); see Credits
//! in README.md.

use crate::dvd::{be16, be32};
use crate::vfs::File;
use anyhow::{anyhow, bail, Result};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

const LSN: usize = 2048;
/// Where the master TOC is, and where its copies are.
const MASTER_TOCS: [u32; 3] = [510, 520, 530];
pub const FRAMES_PER_SEC: u32 = 75;
/// How many frames may lie between two tracks and still be the first one's.
const LONGEST_GAP: u32 = FRAMES_PER_SEC;

/// The master TOC or a copy of it: how large the image's sectors are, how much of each comes before its content, and which
/// sector it is. `is_toc` tells of a place in the image whether one begins there.
pub(crate) fn find_toc(mut is_toc: impl FnMut(u64) -> bool) -> Option<(u64, u64, u32)> {
    let places = MASTER_TOCS.iter().flat_map(|&toc| [(2048, 0, toc), (2064, 12, toc)]);
    places.into_iter().find(|&(size, skip, toc)| is_toc(toc as u64 * size + skip))
}

/// NUL-terminated disc text. Charsets 1/2/7 are ISO 646 / 8859-1, 3 to 6 Japanese, Korean and Chinese ones.
fn text(d: &[u8], off: usize, charset: u8) -> String {
    if off == 0 || off >= d.len() {
        return String::new();
    }
    let s = &d[off..];
    let s = &s[..s.iter().position(|b| *b == 0).unwrap_or(s.len())];
    match charset {
        1 | 2 | 7 => s.iter().map(|b| *b as char).collect::<String>().trim().to_string(),
        // What is told of them isn't always so.
        _ => std::str::from_utf8(s).map(str::to_string).ok().or_else(|| foreign(s, charset)).unwrap_or_else(|| String::from_utf8_lossy(s).into_owned()).trim().to_string(),
    }
}

/// Text in Shift-JIS, or the Korean and Chinese sets, by the system's own tables. None where it isn't that, or there are none.
#[cfg(windows)]
fn foreign(s: &[u8], charset: u8) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(page: u32, flags: u32, from: *const u8, len: i32, to: *mut u16, room: i32) -> i32;
    }
    const ONLY_VALID: u32 = 8;
    let page = [932, 949, 936, 950][usize::from(charset).checked_sub(3).filter(|i| *i < 4)?];
    // No character takes more units than bytes.
    let mut out = vec![0u16; s.len()];
    // SAFETY: both lengths are those of the slices.
    let n = unsafe { MultiByteToWideChar(page, ONLY_VALID, s.as_ptr(), i32::try_from(s.len()).ok()?, out.as_mut_ptr(), out.len() as i32) };
    (n > 0).then(|| String::from_utf16_lossy(&out[..n as usize]))
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn foreign(s: &[u8], charset: u8) -> Option<String> {
    use std::ffi::{c_char, c_int, c_void};
    extern "C" {
        fn iconv_open(to: *const c_char, from: *const c_char) -> *mut c_void;
        fn iconv(set: *mut c_void, from: *mut *mut c_char, left: *mut usize, to: *mut *mut c_char, room: *mut usize) -> usize;
        fn iconv_close(set: *mut c_void) -> c_int;
    }
    let name = [c"CP932", c"CP949", c"CP936", c"CP950"][usize::from(charset).checked_sub(3).filter(|i| *i < 4)?];
    // No character takes more than three bytes for each it has here.
    let mut out = vec![0u8; 3 * s.len()];
    let (mut from, mut left) = (s.as_ptr() as *mut c_char, s.len());
    let (mut to, mut room) = (out.as_mut_ptr() as *mut c_char, out.len());
    // SAFETY: `iconv` reads and writes as much as `left` and `room` say, which are the slices' lengths.
    let failed = unsafe {
        let set = iconv_open(c"UTF-8".as_ptr(), name.as_ptr());
        if set as isize == -1 {
            return None;
        }
        let failed = iconv(set, &mut from, &mut left, &mut to, &mut room) == usize::MAX;
        iconv_close(set);
        failed
    };
    out.truncate(out.len() - room);
    String::from_utf8(out).ok().filter(|_| !failed)
}

/// (Not by iconv: another library of that name may be linked, whose functions are called otherwise.)
#[cfg(target_os = "macos")]
fn foreign(s: &[u8], charset: u8) -> Option<String> {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithBytes(with: *const c_void, from: *const u8, len: isize, set: u32, marked: u8) -> *const c_void;
        fn CFStringGetCString(s: *const c_void, to: *mut u8, room: isize, set: u32) -> u8;
        fn CFRelease(what: *const c_void);
    }
    const UTF8: u32 = 0x0800_0100;
    // Windows' code pages 932, 949, 936 and 950.
    let set = [0x420, 0x422, 0x421, 0x423][usize::from(charset).checked_sub(3).filter(|i| *i < 4)?];
    // No character takes more than three bytes for each it has here, and a zero ends them.
    let mut out = vec![0u8; 3 * s.len() + 1];
    // SAFETY: both lengths are those of the slices, and the string is ours to release.
    let done = unsafe {
        let text = CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, set, 0);
        if text.is_null() {
            return None;
        }
        let done = CFStringGetCString(text, out.as_mut_ptr(), out.len() as isize, UTF8);
        CFRelease(text);
        done
    };
    out.truncate(out.iter().position(|b| *b == 0)?);
    String::from_utf8(out).ok().filter(|_| done != 0)
}

#[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
fn foreign(_: &[u8], _: u8) -> Option<String> {
    None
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
    /// The sector of the master TOC that can be read.
    toc: u32,
    /// Sectors read, and those that can't be.
    #[cfg(test)]
    count: usize,
    #[cfg(test)]
    bad: std::ops::Range<u32>,
}

impl Image {
    pub fn open(path: &str) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut id = [0u8; 8];
        let found = find_toc(|at| file.seek(SeekFrom::Start(at)).is_ok() && file.read_exact(&mut id).is_ok() && &id == b"SACDMTOC");
        let Some((sector_size, skip, toc)) = found else { bail!("{path} is not an SACD image") };
        Ok(Image { file, sector_size, skip, toc, #[cfg(test)] count: 0, #[cfg(test)] bad: 0..0 })
    }

    /// Reads `count` sectors to the beginning of `out`, which only grows. Fewer where one can't be read, but one at least. Says
    /// how many.
    fn read_some(&mut self, lsn: u32, count: usize, out: &mut Vec<u8>) -> Result<usize> {
        #[cfg(test)]
        let count = if self.bad.contains(&lsn) { bail!("a bad spot") } else if lsn < self.bad.start { count.min((self.bad.start - lsn) as usize) } else { count };
        #[cfg(test)]
        { self.count += count; }
        let step = self.sector_size as usize;
        // Without what the last sector has behind its data.
        let want = (count * step).saturating_sub(step - LSN);
        if out.len() < want.max(LSN) {
            out.resize(want.max(LSN), 0);
        }
        let from = SeekFrom::Start(lsn as u64 * self.sector_size + self.skip);
        self.file.seek(from)?;
        let mut got = (crate::vfs::read_most(&mut self.file, &mut out[..want]) + step - LSN) / step;
        if got == 0 {
            // Once more by itself, also for the error.
            self.file.seek(from)?;
            self.file.read_exact(&mut out[..LSN])?;
            got = 1;
        }
        if step > LSN {
            for i in 1..got {
                out.copy_within(i * step..i * step + LSN, i * LSN);
            }
        }
        Ok(got)
    }

    fn read(&mut self, lsn: u32, count: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let got = self.read_some(lsn, count, &mut out)?;
        if got < count {
            bail!("sector {} can't be read", lsn as usize + got);
        }
        out.truncate(count * LSN);
        Ok(out)
    }

    /// The 10 master TOC sectors (510-519) as stored: what the SACD metabase's store id is
    /// the MD5 of.
    pub fn master_toc(&mut self) -> Result<Vec<u8>> {
        self.read(self.toc, 10)
    }

    pub fn disc(&mut self) -> Result<Disc> {
        let m = self.read(self.toc, 2)?;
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
        for (at, size) in [(64, be16(&m, 84)), (72, be16(&m, 86))] {
            // Each area's TOC is there twice.
            let mut starts = [be32(&m, at), be32(&m, at + 4)].into_iter().filter(|start| *start != 0 && size != 0);
            let found = starts.find_map(|start| parse_area(&self.read(start, size.min(96)).ok()?, sectors).ok());
            match found {
                Some((area, true)) => disc.stereo = Some(area),
                Some((area, false)) => disc.multi = Some(area),
                None => {}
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
    // Many discs give their tracks some frames too few, and what lies between two of them is music all the
    // same: it belongs to the one before. A longer gap is a pause.
    for t in &mut area.tracks {
        t.frames = t.frames.min(u32::MAX - t.start);
    }
    for i in 1..count {
        let next = area.tracks[i].start;
        let t = &mut area.tracks[i - 1];
        if (1..=LONGEST_GAP).contains(&next.saturating_sub(t.start + t.frames)) {
            t.frames = next - t.start;
        }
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

/// Sectors read at a time: few after a jump, then twice as many each time.
const FEW: usize = 64;
const MOST: usize = 512;

/// How often in a row reading goes on after a sector that can't be read, each time twice as far on: a thousand sectors in all.
const TRIES: u32 = 10;

/// Sequential frame reader over an audio area.
pub struct FrameReader {
    img: Image,
    next_lsn: u32,
    last_lsn: u32,
    step: usize,
    buf: Vec<u8>,
    /// Sectors currently held in `buf`, and the index of the next one to parse.
    held: usize,
    at: usize,
    cur: Option<Frame>,
    pending: VecDeque<Frame>,
    /// How often in a row a sector couldn't be read.
    bad: u32,
}

impl FrameReader {
    pub fn new(path: &str, area: &Area, lsn: u32) -> Result<Self> {
        let mut r = FrameReader {
            img: Image::open(path)?,
            next_lsn: 0,
            last_lsn: area.last_lsn,
            step: FEW,
            buf: Vec::new(),
            held: 0,
            at: 0,
            cur: None,
            pending: Default::default(),
            bad: 0,
        };
        r.jump(lsn.clamp(area.first_lsn, area.last_lsn));
        Ok(r)
    }

    pub fn jump(&mut self, lsn: u32) {
        self.next_lsn = lsn;
        self.step = FEW;
        self.held = 0;
        self.at = 0;
        self.cur = None;
        self.pending.clear();
        self.bad = 0;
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
                let n = ((self.last_lsn - self.next_lsn) as usize).saturating_add(1).min(self.step);
                self.step = (2 * self.step).min(MOST);
                let n = match self.img.read_some(self.next_lsn, n, &mut self.buf) {
                    Ok(n) => n,
                    // Not here, but perhaps further on. Frames have times, so what is missing shows.
                    Err(_) if self.bad < TRIES => {
                        self.next_lsn = self.next_lsn.saturating_add(1 << self.bad);
                        self.bad += 1;
                        self.step = FEW;
                        self.pending.extend(self.cur.take());
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                self.bad = 0;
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

/// The speakers of an area's channels, in their order. None for a number that no disc has.
pub fn speakers(channels: u16) -> Option<&'static [i32]> {
    Some(match channels {
        1 => &[2],
        2 => &[0, 1],
        3 => &[0, 1, 2],
        4 => &[0, 1, 4, 5],
        5 => &[0, 1, 2, 4, 5],
        6 => &[0, 1, 2, 3, 4, 5],
        _ => return None,
    })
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

/// What there is at a time on an area's clock.
pub enum At {
    /// A frame's data. For plain DSD it is always as long as a frame is: `cut` when some of it couldn't be
    /// read, and is silence.
    Frame { data: Vec<u8>, cut: bool },
    /// A frame that can't be read.
    Missing,
    /// The area has ended before.
    End,
}

/// How many sectors before the place where a frame should be reading begins, and how many are too many to pass over.
const BEFORE: u32 = 32;
const FAR: u32 = 384;

/// How many frames are read ahead, to tell a wrong time code by those that follow.
const LOOK: usize = 4;

/// The audio frames at times on their area's clock. That goes on where frames can't be read, so that what
/// follows keeps its time.
pub struct TrackFrames {
    reader: FrameReader,
    track: SacdTrack,
    first_lsn: u32,
    /// Where the area's first track starts and its last one ends.
    tracks: (u32, u32),
    /// How long a frame of plain DSD is.
    whole: Option<usize>,
    /// Frames as they were read, and why there are no more.
    read: VecDeque<Frame>,
    failed: Option<anyhow::Error>,
    /// The time of the last one that was taken from them.
    last: Option<u32>,
    /// The next frame, with its right time.
    head: Option<Frame>,
    /// The time that comes next without a seek.
    next: Option<u32>,
}

impl TrackFrames {
    pub fn new(path: &str, area: &Area, track: &SacdTrack) -> Result<Self> {
        Ok(TrackFrames {
            reader: FrameReader::new(path, area, track.start_lsn)?,
            track: track.clone(),
            first_lsn: area.first_lsn,
            tracks: (area.tracks.iter().map(|t| t.start).min().unwrap_or(0), area.tracks.iter().map(|t| t.start + t.frames).max().unwrap_or(0)),
            whole: (!area.dst).then(|| (area.dsd_rate / 8 / FRAMES_PER_SEC) as usize * area.channels as usize),
            read: VecDeque::new(),
            failed: None,
            last: None,
            head: None,
            next: None,
        })
    }

    /// What there is at area time `want` (1/75 s units), in this track or before or after it. One after the
    /// other they are read without a seek.
    pub fn frame_at(&mut self, want: u32) -> Result<At> {
        self.go(want)?;
        self.next = Some(want + 1);
        Ok(match self.head.take() {
            None => At::End,
            Some(Frame { time, mut data }) if time == want => {
                let cut = self.whole.is_some_and(|w| data.len() != w);
                if let Some(whole) = self.whole {
                    data.resize(whole, crate::wavpack::DSD_SILENCE);
                }
                At::Frame { data, cut }
            }
            later => {
                self.head = later;
                At::Missing
            }
        })
    }

    /// The time of the first frame there is from `want` on.
    pub fn first_from(&mut self, want: u32) -> Result<Option<u32>> {
        self.go(want)?;
        Ok(self.head.as_ref().map(|f| f.time))
    }

    /// Reads on from a sector. The time of the first frame there.
    fn land(&mut self, lsn: u32) -> Result<Option<u32>> {
        self.reader.jump(lsn);
        self.read.clear();
        (self.failed, self.last) = (None, None);
        self.head = self.take()?;
        Ok(self.head.as_ref().map(|f| f.time))
    }

    /// Goes to a little before the frame at `want`, by what the sectors and times known say: DST takes more sectors where the
    /// music is loud.
    fn near(&mut self, want: u32) -> Result<()> {
        let t = &self.track;
        let index = want as i64 - t.start as i64;
        let guess = t.start_lsn as i64 + index * t.length_lsn as i64 / t.frames.max(1) as i64;
        let mut est = (guess - BEFORE as i64).clamp(self.first_lsn as i64, self.reader.last_lsn as i64) as u32;
        // A sector and a time after it.
        let mut after = (t.start_lsn.saturating_add(t.length_lsn), t.start + t.frames);
        // Back until it is one before.
        let mut time = loop {
            let time = self.land(est)?;
            if est == self.first_lsn || time.is_some_and(|t| t <= want) {
                break time;
            }
            if let Some(t) = time {
                after = (est, t);
            }
            est = match time {
                Some(t) => est.saturating_sub(((t - want) * 16).saturating_add(64)).max(self.first_lsn),
                None => self.first_lsn + (est - self.first_lsn) / 2,
            };
        };
        // Then nearer, where much would be read for nothing: by the times, or by halves where they are of little help.
        let (mut here, mut halve) = (est, false);
        for _ in 0..6 {
            let Some(from) = time.filter(|t| *t <= want && want < after.1 && est < after.0) else { break };
            let all = after.0 - est;
            let ahead = ((want - from) as u64 * all as u64 / (after.1 - from) as u64) as u32;
            if ahead < FAR {
                break;
            }
            let ahead = if halve { all / 2 } else { ahead };
            here = est + (ahead - ahead / 16).saturating_sub(BEFORE).max(1);
            match self.land(here) {
                Ok(Some(t)) if t <= want => (est, time) = (here, Some(t)),
                Ok(t) => after = (here, t.unwrap_or(after.1)),
                // A bad spot there says nothing about the frame that is wanted.
                Err(_) => break,
            }
            halve = after.0 - est > all / 2;
        }
        if here != est {
            self.land(est)?;
        }
        Ok(())
    }

    /// Makes `head` the first frame from `want` on.
    fn go(&mut self, want: u32) -> Result<()> {
        if self.next != Some(want) {
            self.next = None;
            self.near(want)?;
            self.next = Some(want);
        }
        while self.head.as_ref().is_none_or(|f| f.time < want) {
            self.head = self.take()?;
            if self.head.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// The next frame, later than the one before.
    fn take(&mut self) -> Result<Option<Frame>> {
        loop {
            while self.read.len() < LOOK && self.failed.is_none() {
                match self.reader.next() {
                    Ok(Some(f)) => self.read.push_back(f),
                    Ok(None) => break,
                    Err(e) => self.failed = Some(e),
                }
            }
            let Some(mut f) = self.read.pop_front() else { return self.failed.take().map_or(Ok(None), Err) };
            f.time = self.right_time(f.time);
            // One that comes again, or for which there is no room.
            if self.last.is_some_and(|last| f.time <= last) {
                continue;
            }
            self.last = Some(f.time);
            return Ok(Some(f));
        }
    }

    /// The time of a frame that says it is at `time`: another one where that can't be, going by the frame
    /// before it and those after it, in `read`.
    fn right_time(&self, time: u32) -> u32 {
        let after = |i: usize| self.read.get(i).map(|f| f.time);
        if self.last.is_some_and(|last| time == last + 1) || after(0) == Some(time + 1) {
            return time;
        }
        let later = self.last.map_or(time >= self.tracks.0, |last| time > last);
        // Two that follow each other are right.
        if let Some(i) = (0..LOOK).find(|&i| after(i).is_some_and(|t| after(i + 1) == Some(t + 1))) {
            let latest = self.read[i].time.saturating_sub(i as u32 + 1);
            return if later && time <= latest { time } else { latest };
        }
        let agree = self.read.iter().zip(1..).filter(|(f, i)| f.time >= time + i).count();
        if later && time <= self.tracks.1 && agree * 2 >= self.read.len() {
            return time;
        }
        self.last.map_or(time, |last| last + 1)
    }
}

/// Images for tests.
#[cfg(test)]
pub mod made {
    use super::*;

    /// The first sector with sound.
    pub const FIRST: usize = 550;
    /// How many a frame takes.
    pub const EACH: usize = 5;
    pub const WHOLE: usize = 9408;

    /// A frame of what sounds like noise.
    pub fn noise(seed: u32) -> Vec<u8> {
        let mut state = seed as u64 * 0x9e37_79b9 + 1;
        (0..WHOLE).map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        }).collect()
    }

    /// A time code.
    pub fn time(t: u32) -> [u8; 3] {
        [(t / 75 / 60) as u8, (t / 75 % 60) as u8, (t % 75) as u8]
    }

    /// An image with a stereo area of plain DSD64: where its tracks start and how long they are, and its
    /// frames with their times.
    pub fn stereo(tracks: &[(u32, u32)], frames: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut img = vec![0u8; (FIRST + frames.len() * EACH) * LSN];
        let mut put = |lsn: usize, at: usize, bytes: &[u8]| img[lsn * LSN + at..][..bytes.len()].copy_from_slice(bytes);
        put(510, 0, b"SACDMTOC");
        put(510, 64, &544u32.to_be_bytes());
        put(510, 84, &3u16.to_be_bytes());
        put(544, 0, b"TWOCHTOC");
        put(544, 10, &3u16.to_be_bytes());
        put(544, 21, &[1]);
        put(544, 32, &[2]);
        put(544, 69, &[tracks.len() as u8]);
        put(544, 72, &(FIRST as u32).to_be_bytes());
        put(544, 76, &((FIRST + frames.len() * EACH - 1) as u32).to_be_bytes());
        put(545, 0, b"SACDTRL1");
        put(546, 0, b"SACDTRL2");
        let first = frames.first().map_or(0, |f| f.0);
        for (i, (start, len)) in tracks.iter().enumerate() {
            put(545, 8 + 4 * i, &(FIRST as u32 + (start - first) * EACH as u32).to_be_bytes());
            put(545, 1028 + 4 * i, &(len * EACH as u32).to_be_bytes());
            put(546, 8 + 4 * i, &time(*start));
            put(546, 1028 + 4 * i, &time(*len));
        }
        for (i, (at, data)) in frames.iter().enumerate() {
            let mut rest = &data[..];
            for j in 0..EACH {
                let mut s = vec![0u8; if j == 0 { 6 } else { 3 }];
                let len = rest.len().min(LSN - s.len());
                s[0] = 1 << 5 | ((j == 0) as u8) << 2;
                s[1] = ((j == 0) as u8) << 7 | 2 << 3 | (len >> 8) as u8;
                s[2] = len as u8;
                if j == 0 {
                    s[3..].copy_from_slice(&time(*at));
                }
                s.extend(&rest[..len]);
                rest = &rest[len..];
                put(FIRST + i * EACH + j, 0, &s);
            }
        }
        img
    }

    /// Takes sectors of the frame that is number `i` away.
    pub fn wipe(img: &mut [u8], i: usize, sectors: std::ops::Range<usize>) {
        img[(FIRST + i * EACH + sectors.start) * LSN..(FIRST + i * EACH + sectors.end) * LSN].fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::made::{noise, stereo, time, wipe, EACH, WHOLE};
    use crate::dvda::tests::iso;
    use crate::testing::Temp;

    const MASTER_TOC: u32 = MASTER_TOCS[0];
    /// Where the test images keep their stereo area's TOC.
    const AREA_TOC: u32 = 544;

    /// An image of `sectors` sectors of 2048 bytes: a master TOC, a stereo area TOC that
    /// gives the area as sectors `first..=last` and one track starting at `first`, and the
    /// sectors in `audio`, by number.
    fn image(name: &str, sectors: u32, first: u32, last: u32, audio: &[(u32, Vec<u8>)]) -> Temp {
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
        iso(&format!("sacd-{name}"), &img)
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
            s[3..6].copy_from_slice(&time(t));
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
        Ok((frames, TrackFrames::new(path, area, track)?.first_from(want)?))
    }

    /// An area that ends before it starts, or starts past the end of the image, is refused:
    /// there is nothing in it to read.
    #[test]
    fn area_ending_before_its_start() {
        for (first, last) in [(700, 600), (5000, 6000), (u32::MAX, u32::MAX)] {
            let img = image("backwards", 1000, first, last, &[]);
            let err = play(&img.path(), 0).unwrap_err();
            assert!(err.to_string().contains("no readable audio area"), "{first}..={last}: {err}");
        }
    }

    /// An area that runs to the last sector number there is: read to the end of the image,
    /// the frame in its last sector included, and no further.
    #[test]
    fn area_running_past_the_image() {
        let img = image("long-area", 1000, 0, u32::MAX, &[(999, audio(Some(150), 1000))]);
        let (frames, found) = play(&img.path(), 150).unwrap();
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
        let (frames, found) = play(&img.path(), 76).unwrap();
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
        let t = crate::track::Track { path: img.path().into(), subtrack: 1, ..Default::default() };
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

    fn frames_of(path: &str) -> TrackFrames {
        let disc = open_disc(path).unwrap();
        let (area, track) = disc.locate(1).unwrap();
        TrackFrames::new(path, area, track).unwrap()
    }

    /// Some frames too few in the disc's table are the track's before them; a longer gap is a pause.
    #[test]
    fn short_gaps_belong_to_the_track_before() {
        for (gap, len) in [(0, 100), (1, 101), (75, 175), (76, 100), (300, 100)] {
            let frames: Vec<_> = (0..200 + gap).map(|t| (t, noise(t))).collect();
            let img = iso("sacd-gaps", &stereo(&[(0, 100), (100 + gap, 100)], &frames));
            let area = open_disc(&img.path()).unwrap().stereo.unwrap();
            assert_eq!([area.tracks[0].frames, area.tracks[1].frames], [len, 100], "{gap}");
        }
        // Tables that say nonsense are left alone.
        let img = iso("sacd-overlap", &stereo(&[(50, 100), (20, 100)], &[(0, noise(0))]));
        assert_eq!(open_disc(&img.path()).unwrap().stereo.unwrap().tracks[0].frames, 100);
    }

    /// Frames that are lost leave holes, and nothing after them moves.
    #[test]
    fn times_go_on_over_lost_frames() {
        let frames: Vec<_> = (150..450).map(|t| (t, noise(t))).collect();
        let mut img = stereo(&[(150, 300)], &frames);
        (100..103).for_each(|i| wipe(&mut img, i, 0..EACH));
        wipe(&mut img, 200, 2..3);
        let img = iso("sacd-holes", &img);
        let mut read = frames_of(&img.path());
        for want in (150..460).chain([249, 250, 251, 252, 253, 254, 150, 400]) {
            let i = want as usize - 150;
            match read.frame_at(want).unwrap() {
                At::Frame { data, cut } => {
                    assert_eq!((data.len(), cut), (WHOLE, i == 200), "{want}");
                    assert!(!(100..103).contains(&i) && (cut || data == frames[i].1), "{want}");
                }
                At::Missing => assert!((100..103).contains(&i), "{want}"),
                At::End => assert!(i >= 300, "{want}"),
            }
        }
        // The first of what follows a hole.
        assert_eq!(read.first_from(251).unwrap(), Some(253));
        assert_eq!(read.first_from(450).unwrap(), None);
    }

    /// Sectors that can't be read cost the frames that lie there and some after them. Too many of them are an error.
    #[test]
    fn bad_sectors_are_passed_over() {
        let frames: Vec<_> = (0..400).map(|t| (t, noise(t))).collect();
        let img = iso("sacd-scratched", &stereo(&[(0, 400)], &frames));
        let first = (made::FIRST + 100 * EACH) as u32;
        let mut read = frames_of(&img.path());
        read.reader.img.bad = first + 2..first + 40;
        for want in (0..400).chain([107, 99, 300, 120, 100]) {
            match read.frame_at(want).unwrap() {
                At::Frame { data, cut } => {
                    assert_eq!((data.len(), cut), (WHOLE, want == 100), "{want}");
                    assert!(cut || !(101..108).contains(&want) && data == frames[want as usize].1, "{want}");
                }
                At::Missing => assert!((101..113).contains(&want), "{want}"),
                At::End => panic!("{want}"),
            }
        }
        let mut read = frames_of(&img.path());
        read.reader.img.bad = first + 2..u32::MAX;
        assert_eq!((0..400).find(|&want| read.frame_at(want).is_err()), Some(101));
    }

    /// A time code that is wrong by itself loses no frame.
    #[test]
    fn wrong_time_codes_lose_nothing() {
        for (at, wrong) in [(100, 90 * 75 * 60), (100, 0), (100, 103), (100, 98), (100, 101), (0, 5000), (0, 0), (1, 0), (299, 7), (299, 100_000)] {
            let frames: Vec<_> = (150..450).map(|t| (if t == 150 + at { wrong } else { t }, noise(t))).collect();
            let mut made = stereo(&[(150, 300)], &(150..450).map(|t| (t, noise(t))).collect::<Vec<_>>());
            let sector = (made::FIRST + at as usize * EACH) * LSN;
            made[sector + 3..sector + 6].copy_from_slice(&time(wrong));
            let img = iso("sacd-code", &made);
            let mut read = frames_of(&img.path());
            for want in (150..450).chain([150 + at]) {
                assert!(matches!(read.frame_at(want).unwrap(), At::Frame { data, cut: false } if data == frames[want as usize - 150].1), "{at} as {wrong}: {want}");
            }
        }
    }

    /// A long hole is read across once.
    #[test]
    fn long_holes_are_read_once() {
        let mut img = stereo(&[(0, 600)], &(0..600).map(|t| (t, noise(t))).collect::<Vec<_>>());
        (100..500).for_each(|i| wipe(&mut img, i, 0..EACH));
        let img = iso("sacd-long-hole", &img);
        let mut read = frames_of(&img.path());
        let missing = (0..600).filter(|&t| matches!(read.frame_at(t).unwrap(), At::Missing)).count();
        assert_eq!(missing, 400);
        assert!(read.reader.img.count <= 600 * EACH + 64, "{}", read.reader.img.count);
    }

    /// The copies of the tables are used where the first ones are damaged, also in sectors of 2064 bytes.
    #[test]
    fn copies_of_the_tables() {
        let frames: Vec<_> = (0..20).map(|t| (t, noise(t))).collect();
        let mut img = stereo(&[(0, 20)], &frames);
        img.copy_within(510 * LSN..512 * LSN, 520 * LSN);
        img.copy_within(544 * LSN..547 * LSN, 530 * LSN);
        for toc in [510, 520] {
            img[toc * LSN + 68..][..4].copy_from_slice(&530u32.to_be_bytes());
        }
        let long = |img: &[u8]| -> Vec<u8> { img.chunks(LSN).flat_map(|s| [&[9; 12][..], s, &[7; 4]].concat()).collect() };
        let check = |tag: &str, img: &[u8]| {
            for img in [img.to_vec(), long(img)] {
                let f = iso(tag, &img);
                assert_eq!(crate::dvd::kind(&f.path()).unwrap(), crate::dvd::Kind::Sacd, "{tag}");
                let mut read = frames_of(&f.path());
                assert!(matches!(read.frame_at(7).unwrap(), At::Frame { data, .. } if data == frames[7].1), "{tag}");
            }
        };
        check("sacd-whole", &img);
        img[545 * LSN..546 * LSN].fill(0);
        check("sacd-area", &img);
        img[510 * LSN..511 * LSN].fill(0);
        check("sacd-master", &img);
    }

    /// Whatever the sectors that frames take, and wherever it is gone from, a place is found, and not by reading all before it.
    #[test]
    fn places_are_found_soon() {
        // Loud at the end: by the sectors its middle lies far too early. The other way round far too late.
        for turned in [false, true] {
            let long = |t: u32| if (t < 3000) != turned { 1 } else { 9 };
            let first = 600;
            let mut sectors = Vec::new();
            let mut lsn = first;
            for t in 0..6000 {
                sectors.push((lsn, audio(Some(t), 100)));
                (1..long(t)).for_each(|i| sectors.push((lsn + i, audio(None, 100))));
                lsn += long(t);
            }
            let mut img = std::fs::read(image("sacd-uneven", lsn, first, lsn - 1, &sectors).path()).unwrap();
            // DST, and the track's length in sectors and time.
            img[AREA_TOC as usize * LSN + 21] = 0;
            img[(AREA_TOC as usize + 1) * LSN + 1028..][..4].copy_from_slice(&(lsn - first).to_be_bytes());
            img[(AREA_TOC as usize + 2) * LSN + 1028..][..3].copy_from_slice(&time(6000));
            let img = iso("sacd-uneven-2", &img);
            let mut read = frames_of(&img.path());
            for want in [0, 5999, 3000, 2999, 1, 4500, 1500, 3100, 2900, 5000, 10] {
                let before = read.reader.img.count;
                match read.frame_at(want).unwrap() {
                    At::Frame { data, .. } => assert_eq!(data.len(), 100 * long(want) as usize, "{want}"),
                    _ => panic!("{want}"),
                }
                let count = read.reader.img.count - before;
                assert!(count <= 4000, "{want}: {count}");
            }
        }
    }

    /// Titles in the sets that discs name.
    #[test]
    fn text_of_all_sets() {
        assert_eq!(text(b"..Caf\xe9 \0x", 2, 2), "Caf\u{e9}");
        assert_eq!(text("..Caf\u{e9}\0".as_bytes(), 2, 3), "Caf\u{e9}");
        assert_eq!((text(b"..", 0, 1), text(b"..", 2, 1), text(b"..x", 2, 0)), (String::new(), String::new(), "x".into()));
        if cfg!(any(windows, target_os = "macos", all(target_os = "linux", target_env = "gnu"))) {
            for (set, stored, is) in [(3, &b"..\x83W\x83\x83\x83Y\0"[..], "\u{30b8}\u{30e3}\u{30ba}"), (4, b"..\xb0\xa1\0", "\u{ac00}"), (5, b"..\xd6\xd0\0", "\u{4e2d}"), (6, b"..\xa4\xa4\0", "\u{4e2d}")] {
                assert_eq!(text(stored, 2, set), is);
            }
        }
        // Neither that nor UTF-8.
        assert!(text(b"..a\x83\0", 2, 3).starts_with('a'));
        assert_eq!(text(b"..a\xff\0", 2, 0), "a\u{fffd}");
    }
}
