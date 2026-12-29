//! DVD-Audio ISO reader: ISO 9660 lookup of AUDIO_TS, ATS title tables, and extraction of
//! MLP access units / LPCM from the AOB program stream.

use anyhow::{anyhow, bail, Result};
use std::collections::VecDeque;
use crate::vfs::File;
use std::io::{Read, Seek, SeekFrom};

const SECTOR: usize = 2048;
const MLP_SYNC: [u8; 4] = [0xf8, 0x72, 0x6f, 0xbb];

pub(crate) fn be16(d: &[u8], o: usize) -> usize {
    u16::from_be_bytes([d[o], d[o + 1]]) as usize
}
pub(crate) fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
pub(crate) fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

pub(crate) fn read_at(f: &mut File, lsn: u64, sectors: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; sectors * SECTOR];
    f.seek(SeekFrom::Start(lsn * SECTOR as u64))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// The ISO 9660 volume descriptor of an image.
pub(crate) fn volume(f: &mut File, path: &str) -> Result<Vec<u8>> {
    let size = f.len()?;
    if size >= 17 * SECTOR as u64 {
        let pvd = read_at(f, 16, 1)?;
        if &pvd[1..6] == b"CD001" {
            return Ok(pvd);
        }
    }
    if blank(f, size)? {
        bail!("{path}: the file is empty{}", if size > 0 { " (it holds only zeros, as after a download or copy that failed)" } else { "" });
    }
    bail!("{path}: no ISO 9660 filesystem")
}

/// Are there only zeros in a file, by samples from all over it?
fn blank(f: &mut File, size: u64) -> Result<bool> {
    const SAMPLES: u64 = 64;
    let mut buf = Vec::new();
    for i in 0..SAMPLES {
        f.seek(SeekFrom::Start((size as u128 * i as u128 / SAMPLES as u128) as u64))?;
        buf.clear();
        f.by_ref().take(SECTOR as u64).read_to_end(&mut buf)?;
        if buf.iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// ISO 9660 directory listing: upper-cased name -> (extent, size, is_dir).
pub(crate) fn list_dir(f: &mut File, extent: u32, size: u32) -> Result<Vec<(String, u32, u32, bool)>> {
    let d = read_at(f, extent as u64, (size as usize).div_ceil(SECTOR).clamp(1, 64))?;
    let (mut o, mut out) = (0, Vec::new());
    while o + 34 <= d.len() {
        let len = d[o] as usize;
        if len == 0 {
            o = (o / SECTOR + 1) * SECTOR;
            continue;
        }
        let nlen = d[o + 32] as usize;
        if o + 33 + nlen > d.len() {
            break;
        }
        let name: String = d[o + 33..o + 33 + nlen].iter().map(|b| *b as char).collect();
        let name = name.split(';').next().unwrap_or("").trim_end_matches('.').to_ascii_uppercase();
        if nlen > 1 || d[o + 33] > 1 {
            out.push((name, le32(&d, o + 2), le32(&d, o + 10), d[o + 25] & 2 != 0));
        }
        o += len;
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct DvdaTrack {
    pub first_pts: u32,
    pub pts_len: u32,
    /// Sector range relative to the start of the title set's AOB data.
    pub first_sector: u32,
    pub last_sector: u32,
}

#[derive(Clone, Debug)]
pub struct Title {
    pub titleset: u32,
    pub title: u32,
    pub tracks: Vec<DvdaTrack>,
    pub mlp: bool,
    pub rate: u32,
    pub bits: u8,
    pub assignment: u8,
    /// Copy protection of the disc, found out at the MKB file: none, CPPM or CPRM. Keys come from
    /// the disc itself, read through a CD-ROM drive while its image plays.
    cps: crate::cpxm::Cpxm,
    /// AOB files of the title set as (absolute start sector, sector count).
    extents: Vec<(u64, u32)>,
}

/// Stream channel order per DVD-Audio channel assignment, as FFmpeg AVChannel ids
/// (FL=0 FR=1 FC=2 LFE=3 BL=4 BR=5 BC=8).
pub fn channel_order(assignment: u8) -> &'static [i32] {
    match assignment {
        0 => &[2],
        1 => &[0, 1],
        2 => &[0, 1, 8],
        3 => &[0, 1, 4, 5],
        4 => &[0, 1, 3],
        5 => &[0, 1, 3, 8],
        6 => &[0, 1, 3, 4, 5],
        7 => &[0, 1, 2],
        8 => &[0, 1, 2, 8],
        9 => &[0, 1, 2, 4, 5],
        10 => &[0, 1, 2, 3],
        11 => &[0, 1, 2, 3, 8],
        12 => &[0, 1, 2, 3, 4, 5],
        13 => &[0, 1, 2, 8],
        14 => &[0, 1, 2, 4, 5],
        15 => &[0, 1, 2, 3],
        16 => &[0, 1, 2, 3, 8],
        17 => &[0, 1, 2, 3, 4, 5],
        18 => &[0, 1, 4, 5, 3],
        19 => &[0, 1, 4, 5, 2],
        _ => &[0, 1, 4, 5, 2, 3],
    }
}

/// Channels in the first channel group of an assignment (the rest form group 2).
fn group1_channels(assignment: u8) -> usize {
    match assignment {
        0 => 1,
        1..=12 => 2,
        13..=17 => 3,
        _ => 4,
    }
}

fn rate_of(code: u8) -> u32 {
    match code {
        0 => 48000,
        1 => 96000,
        2 => 192000,
        8 => 44100,
        9 => 88200,
        10 => 176400,
        _ => 0,
    }
}

impl Title {
    pub fn channels(&self) -> u16 {
        channel_order(self.assignment).len() as u16
    }
    pub fn duration(&self) -> f64 {
        self.tracks.iter().map(|t| t.pts_len as f64).sum::<f64>() / 90000.0
    }
    fn total_sectors(&self) -> u32 {
        self.extents.iter().map(|e| e.1).sum()
    }
    fn locate(&self, mut rel: u32) -> Option<u64> {
        for (start, count) in &self.extents {
            if rel < *count {
                return Some(start + rel as u64);
            }
            rel -= count;
        }
        None
    }
}

/// One private-stream-1 audio packet from a 2048-byte pack.
struct Packet<'a> {
    mlp: bool,
    pts: Option<u64>,
    /// Sub-header bytes (after the length byte) and the audio payload.
    header: &'a [u8],
    data: &'a [u8],
}

fn parse_pack(s: &[u8]) -> Option<Packet<'_>> {
    if s.len() < SECTOR || s[..4] != [0, 0, 1, 0xba] {
        return None;
    }
    let mut i = 14 + (s[13] & 7) as usize;
    while i + 9 < SECTOR && s[i..i + 3] == [0, 0, 1] {
        let (sid, len) = (s[i + 3], be16(s, i + 4));
        let end = (i + 6 + len).min(SECTOR);
        if sid == 0xbd {
            let p = i + 9 + s[i + 8] as usize;
            if p + 4 <= end && (s[p] == 0xa0 || s[p] == 0xa1) {
                let hl = s[p + 3] as usize;
                if p + 4 + hl <= end {
                    // The PTS is read only when its five bytes lie inside the packet.
                    let pts = (s[i + 7] & 0x80 != 0 && i + 14 <= end).then(|| {
                        let b = &s[i + 9..i + 14];
                        ((b[0] as u64 >> 1) & 7) << 30
                            | (b[1] as u64) << 22
                            | (b[2] as u64 >> 1) << 15
                            | (b[3] as u64) << 7
                            | b[4] as u64 >> 1
                    });
                    return Some(Packet { mlp: s[p] == 0xa1, pts, header: &s[p + 4..p + 4 + hl], data: &s[p + 4 + hl..end] });
                }
            }
        }
        i = end;
    }
    None
}

/// Most sectors of AUDIO_TS.IFO read (1 MiB): far more than a real one holds, so a real one
/// is read whole and the disc's identity stays the same, while a damaged directory entry
/// can't ask for gigabytes.
const AUDIO_TS_IFO_SECTORS: usize = 512;

/// The image, opened, and what its AUDIO_TS folder holds.
fn audio_ts(path: &str) -> Result<(File, Vec<(String, u32, u32, bool)>)> {
    let mut f = File::open(path)?;
    let pvd = volume(&mut f, path)?;
    let root = list_dir(&mut f, le32(&pvd, 158), le32(&pvd, 166))?;
    let (_, ext, size, _) = root
        .iter()
        .find(|e| e.0 == "AUDIO_TS" && e.3)
        .ok_or_else(|| anyhow!("{path}: not a DVD-Audio image (no AUDIO_TS)"))?;
    let files = list_dir(&mut f, *ext, *size)?;
    Ok((f, files))
}

/// The contents of AUDIO_TS/AUDIO_TS.IFO: identifies the disc for its metabase file.
pub fn audio_ts_ifo(path: &str) -> Result<Vec<u8>> {
    let (mut f, files) = audio_ts(path)?;
    let ifo = files.iter().find(|e| e.0 == "AUDIO_TS.IFO").ok_or_else(|| anyhow!("{path}: no AUDIO_TS.IFO"))?;
    let mut d = read_at(&mut f, ifo.1 as u64, (ifo.2 as usize).div_ceil(SECTOR).clamp(1, AUDIO_TS_IFO_SECTORS))?;
    d.truncate(ifo.2 as usize);
    Ok(d)
}

/// All titles that have audio in AOB files.
pub(crate) fn open_disc(path: &str) -> Result<Vec<Title>> {
    let (mut f, files) = audio_ts(path)?;
    // A copy-protected disc keeps its MKB file in the image, but its keys can only be got
    // from the disc itself, read through a CD-ROM drive while its image plays.
    let cps = match files.iter().find(|e| e.0 == "DVDAUDIO.MKB" || e.0 == "DVDAUDIO.BUP") {
        None => crate::cpxm::Cpxm::none(),
        Some(e) => {
            let d = read_at(&mut f, e.1 as u64, (e.2 as usize).div_ceil(SECTOR).clamp(1, 256))?;
            crate::cpxm::open(&d[..(e.2 as usize).min(d.len())], crate::config::cdrom())?
        },
    };
    let mut titles = Vec::new();
    for ts in 1..=99u32 {
        let Some(ifo) = files.iter().find(|e| e.0 == format!("ATS_{ts:02}_0.IFO")) else { break };
        let extents: Vec<(u64, u32)> = (1..=9)
            .filter_map(|n| files.iter().find(|e| e.0 == format!("ATS_{ts:02}_{n}.AOB")))
            .map(|e| (e.1 as u64, e.2.div_ceil(SECTOR as u32)))
            .collect();
        if extents.is_empty() {
            continue; // title set that points into VIDEO_TS
        }
        let d = read_at(&mut f, ifo.1 as u64, (ifo.2 as usize).div_ceil(SECTOR).clamp(2, 64))?;
        if &d[..12] != b"DVDAUDIO-ATS" {
            continue;
        }
        let t = &d[SECTOR..];
        // The title count is trusted only as far as its search pointers fit in what was read.
        for n in 0..be16(t, 0).min((t.len() - 8) / 8) {
            let off = be32(t, 8 + 8 * n + 4) as usize;
            if off + 16 > t.len() {
                continue;
            }
            let r = &t[off..];
            let (ntracks, nidx, so) = (r[2] as usize, r[3] as usize, be16(r, 12));
            if ntracks == 0 || 16 + 20 * ntracks > r.len() || so + 12 * nidx > r.len() {
                continue;
            }
            let idx = |i: usize| (be32(r, so + 12 * i + 4), be32(r, so + 12 * i + 8));
            let first_idx: Vec<usize> = (0..ntracks).map(|j| (r[16 + 20 * j + 4] as usize).max(1) - 1).collect();
            let mut tracks = Vec::new();
            for j in 0..ntracks {
                let last = if j + 1 < ntracks { first_idx[j + 1].max(1) - 1 } else { nidx.max(1) - 1 };
                if first_idx[j] >= nidx || last >= nidx {
                    continue;
                }
                let e = 16 + 20 * j;
                tracks.push(DvdaTrack {
                    first_pts: be32(r, e + 6),
                    pts_len: be32(r, e + 10),
                    first_sector: idx(first_idx[j]).0,
                    last_sector: idx(last).1,
                });
            }
            if tracks.is_empty() {
                continue;
            }
            let mut title =
                Title { titleset: ts, title: n as u32 + 1, tracks, mlp: false, rate: 0, bits: 0, assignment: 0, cps: cps.clone(), extents: extents.clone() };
            // Stream parameters come from the first audio packet of the title.
            let first = title.tracks[0].first_sector;
            for rel in first..first.saturating_add(64).min(title.total_sectors()) {
                let Some(lsn) = title.locate(rel) else { break };
                let mut s = read_at(&mut f, lsn, 1)?;
                cps.decrypt(s.as_mut());
                let Some(p) = parse_pack(&s) else { continue };
                let info: Option<[u8; 4]> = if p.mlp {
                    p.data
                        .windows(4)
                        .position(|w| w == MLP_SYNC)
                        .and_then(|i| p.data.get(i + 4..i + 8))
                        .map(|i| [i[0], i[1], i[2], i[3]])
                } else if p.header.len() >= 7 {
                    // Group 2 at a different depth or rate than group 1 is not handled.
                    let (bits, rates) = (p.header[3], p.header[4]);
                    let same = |v: u8| v & 0x0f == 0x0f || v & 0x0f == v >> 4;
                    if group1_channels(p.header[6] & 0x1f) < channel_order(p.header[6] & 0x1f).len()
                        && !(same(bits) && same(rates))
                    {
                        break;
                    }
                    Some([bits, rates, 0, p.header[6]])
                } else {
                    None
                };
                if let Some(i) = info {
                    title.mlp = p.mlp;
                    title.bits = 16 + 4 * (i[0] >> 4).min(2);
                    title.rate = rate_of(i[1] >> 4);
                    title.assignment = i[3] & 0x1f;
                    break;
                }
            }
            if title.rate != 0 {
                titles.push(title);
            }
        }
    }
    if titles.is_empty() {
        bail!("{path}: no playable DVD-Audio titles");
    }
    Ok(titles)
}

impl Title {
    /// The title's format, for ISO Track Loading.
    pub fn format(&self) -> crate::isoformat::Format {
        let order = channel_order(self.assignment);
        let lfe = order.iter().filter(|c| **c == 3).count() as u8;
        crate::isoformat::Format {
            codec: if self.mlp { "MLP" } else { "PCM" }.to_string(),
            bits: self.bits,
            rate: self.rate,
            main: order.len() as u8 - lfe,
            lfe,
        }
    }
}

/// Offset in a packet's payload of the first MLP access unit that starts there.
fn first_unit(p: &Packet) -> Option<usize> {
    if p.header.len() < 2 {
        return None;
    }
    let off = (be16(p.header, 0) + 1).checked_sub(p.header.len())?;
    (off < p.data.len()).then_some(off)
}

/// MLP start-up state: a track may begin between sync points, so decoding starts at an
/// earlier sync and the units before the track are flagged for the caller to discard.
enum Lead {
    None,
    /// Collecting units before sector `target`; `left` counts bytes still belonging to them.
    Pre { target: u32, units: Vec<Vec<u8>>, left: Option<usize> },
}

/// Yields decoder packets for one track: MLP access units, or LPCM repacked as plain
/// big-endian interleaved samples (16-bit, or 24-bit for 20/24-bit sources).
pub struct Reader {
    file: File,
    title: Title,
    first: u32,
    last: u32,
    next: u32,
    /// Sectors of the image read ahead, and the first one's number.
    ahead: Vec<u8>,
    ahead_lsn: u64,
    buf: Vec<u8>,
    synced: bool,
    lead: Lead,
    out: VecDeque<Vec<u8>>,
    done: bool,
    /// Leading MLP units that precede the track; their decoded audio must be dropped.
    pub pre_units: usize,
    /// PTS of the packet where reading (re)started.
    pub start_pts: Option<u64>,
    /// The PTS the track starts at, and how many of its seconds a second of the PTS is; found out
    /// at the first seek.
    clock: Option<(f64, f64)>,
}

const LEAD_SECTORS: u32 = 48;

/// The PTS a track of `length` seconds starts at, and how many of its seconds a second of the PTS
/// is (0 where the times hardly move and mean nothing), from the PTS `told` for its start, that of its first packet and that
/// at a `share` of its sectors.
fn clock_of(told: f64, from: f64, to: f64, share: f64, length: f64) -> (f64, f64) {
    let start = if (from - told).abs() < 9000.0 { told } else { from };
    let (passed, long) = ((to - from) / 90000.0, length * share);
    if passed < 0.1 * long {
        return (start, 0.0);
    }
    // The rate of the data varies, so the share of the sectors tells the time only roughly.
    if (2.0 * passed - long).abs() < 1.0 + 0.1 * long && (passed - long).abs() > 1.0 + 0.1 * long {
        return (start, 2.0);
    }
    (told, 1.0)
}

/// Sectors read from the image at a time.
const AHEAD_SECTORS: u64 = 32;

impl Reader {
    pub fn new(path: &str, title: &Title, track: usize) -> Result<Self> {
        let t = title.tracks.get(track).ok_or_else(|| anyhow!("track missing"))?;
        let last = t.last_sector.min(title.total_sectors().saturating_sub(1));
        // A track that starts past the AOB sectors there are (an AOB file missing from the rip)
        // or past its own last sector (a damaged sector pointer) has no audio to read.
        if t.first_sector > last {
            bail!("{path}: the audio of title set {} title {} track {} is missing", title.titleset, title.title, track + 1);
        }
        let mut r = Reader {
            file: File::open(path)?,
            title: title.clone(),
            first: t.first_sector,
            last,
            next: t.first_sector,
            ahead: Vec::new(),
            ahead_lsn: 0,
            buf: Vec::new(),
            synced: false,
            lead: Lead::None,
            out: VecDeque::new(),
            done: false,
            pre_units: 0,
            start_pts: None,
            clock: None,
        };
        r.jump(0.0)?;
        Ok(r)
    }

    /// Restart reading at a fraction (0..1) of the track's sectors.
    pub fn jump(&mut self, fraction: f64) -> Result<()> {
        let span = (self.last - self.first) as f64;
        self.next = self.first + (span * fraction.clamp(0.0, 1.0)) as u32;
        self.buf.clear();
        self.out.clear();
        self.synced = false;
        self.done = false;
        self.start_pts = None;
        self.pre_units = 0;
        self.lead = Lead::None;
        if self.title.mlp && self.next == self.first && self.first > 0 {
            // Does the track open on a sync point? If not, lead in from an earlier one.
            let on_sync = self.sector(self.first)?.is_some_and(|s| {
                parse_pack(&s).is_some_and(|p| {
                    first_unit(&p).is_some_and(|o| p.data.get(o + 4..o + 8) == Some(&MLP_SYNC[..]))
                })
            });
            if !on_sync {
                self.next = self.first.saturating_sub(LEAD_SECTORS);
                self.lead = Lead::Pre { target: self.first, units: Vec::new(), left: None };
            }
        }
        Ok(())
    }

    fn sector(&mut self, rel: u32) -> Result<Option<Vec<u8>>> {
        let Some(lsn) = self.title.locate(rel) else { return Ok(None) };
        let held = |ahead: &[u8], first: u64| -> Option<Vec<u8>> {
            let from = usize::try_from(lsn.checked_sub(first)?).ok()?.checked_mul(SECTOR)?;
            ahead.get(from..from.checked_add(SECTOR)?).map(<[u8]>::to_vec)
        };
        if let Some(mut s) = held(&self.ahead, self.ahead_lsn) {
            self.title.cps.decrypt(s.as_mut());
            return Ok(Some(s));
        }
        self.ahead.clear();
        self.ahead_lsn = lsn;
        self.file.seek(SeekFrom::Start(lsn * SECTOR as u64))?;
        // An error may belong to a later sector (a bad spot, the end of the image), and what was
        // read before it still counts: only a sector that wasn't got is read alone, and fails.
        let _ = (&mut self.file).take(AHEAD_SECTORS * SECTOR as u64).read_to_end(&mut self.ahead);
        match held(&self.ahead, lsn) {
            Some(mut s) => {
                self.title.cps.decrypt(s.as_mut());
                Ok(Some(s))
            }
            None => {
                let mut s = read_at(&mut self.file, lsn, 1)?;
                self.title.cps.decrypt(s.as_mut());
                Ok(Some(s))
            }
        }
    }

    fn take_units(&mut self, limit: usize) {
        let mut taken = 0;
        loop {
            if let Lead::Pre { units, left: Some(0), .. } = &mut self.lead {
                self.pre_units = units.len();
                self.out.extend(units.drain(..));
                self.lead = Lead::None;
            }
            if self.buf.len() < 4 || taken >= limit {
                return;
            }
            let len = (((self.buf[0] & 0x0f) as usize) << 8 | self.buf[1] as usize) * 2;
            let misaligned = matches!(&self.lead, Lead::Pre { left: Some(l), .. } if len > *l);
            if len < 4 || misaligned {
                // Lost the unit chain: start again from the track's own first sector.
                self.buf.clear();
                self.synced = false;
                if let Lead::Pre { target, .. } = self.lead {
                    self.next = target;
                    self.start_pts = None;
                }
                self.lead = Lead::None;
                return;
            }
            if self.buf.len() < len {
                return;
            }
            let unit: Vec<u8> = self.buf.drain(..len).collect();
            match &mut self.lead {
                Lead::Pre { units, left, .. } => {
                    if unit.get(4..8) == Some(&MLP_SYNC[..]) {
                        units.clear();
                        units.push(unit);
                    } else if !units.is_empty() {
                        units.push(unit);
                    }
                    if let Some(l) = left {
                        *l -= len;
                    }
                }
                Lead::None => {
                    self.out.push_back(unit);
                    taken += 1;
                }
            }
        }
    }

    fn feed(&mut self, sector: u32, s: &[u8], tail: bool) {
        let Some(p) = parse_pack(s) else { return };
        if p.mlp != self.title.mlp {
            return;
        }
        if self.start_pts.is_none() && !matches!(self.lead, Lead::Pre { .. }) {
            self.start_pts = p.pts;
        }
        if p.mlp {
            if let Lead::Pre { target, left, .. } = &mut self.lead {
                if *target == sector {
                    match (self.synced, first_unit(&p)) {
                        (true, Some(o)) => *left = Some(self.buf.len() + o),
                        _ => {
                            self.lead = Lead::None;
                            self.buf.clear();
                            self.synced = false;
                        }
                    }
                    self.start_pts = p.pts;
                }
            }
            if self.synced {
                self.buf.extend_from_slice(p.data);
            } else if !tail {
                if let Some(off) = first_unit(&p) {
                    self.buf.extend_from_slice(&p.data[off..]);
                    self.synced = true;
                }
            }
            self.take_units(if tail { 1 } else { usize::MAX });
        } else {
            self.buf.extend_from_slice(p.data);
            // LPCM is stored in units of two frames. Within a unit channel group 2 comes
            // first, then group 1; each group holds its samples for frame 0 then frame 1 as
            // big-endian high+mid bytes, followed (20/24-bit) by the low bytes or nibbles.
            let ch = self.title.channels() as usize;
            let bits = self.title.bits;
            let (width, per_sample) = if bits == 16 { (2, 4) } else { (3, if bits == 20 { 5 } else { 6 }) };
            let group = per_sample * ch;
            let whole = self.buf.len() / group * group;
            let raw: Vec<u8> = self.buf.drain(..whole).collect();
            if raw.is_empty() {
                return;
            }
            let g1 = group1_channels(self.title.assignment).min(ch);
            let mut pcm = Vec::with_capacity(raw.len() / group * 2 * width * ch);
            let mut unit = vec![0u8; 2 * width * ch];
            for g in raw.chunks_exact(group) {
                let mut off = 0;
                for (n, base) in [(ch - g1, g1), (g1, 0)] {
                    let lows = off + 4 * n;
                    for k in 0..2 * n {
                        let at = ((k / n) * ch + base + k % n) * width;
                        unit[at] = g[off + 2 * k];
                        unit[at + 1] = g[off + 2 * k + 1];
                        match bits {
                            16 => {}
                            20 => unit[at + 2] = (g[lows + k / 2] >> if k % 2 == 0 { 4 } else { 0 }) << 4,
                            _ => unit[at + 2] = g[lows + k],
                        }
                    }
                    off = lows + match bits {
                        16 => 0,
                        20 => n,
                        _ => 2 * n,
                    };
                }
                pcm.extend_from_slice(&unit);
            }
            self.out.push_back(pcm);
        }
    }

    /// Read one more sector into the packet queue (or mark the track finished).
    fn fill(&mut self) -> Result<()> {
        if self.next <= self.last {
            let n = self.next;
            self.next += 1;
            if let Some(s) = self.sector(n)? {
                self.feed(n, &s, false);
                return Ok(());
            }
        }
        // Past the track: finish the access unit that began inside it, then stop.
        if self.title.mlp && self.synced && !self.buf.is_empty() && self.next.saturating_sub(self.last) < 64 {
            let n = self.next.max(self.last + 1);
            self.next = n + 1;
            if let Some(s) = self.sector(n)? {
                self.feed(n, &s, true);
                if self.out.is_empty() {
                    return Ok(());
                }
            }
        }
        self.done = true;
        Ok(())
    }

    /// How the packets' times run. On some home-made discs it is at half the speed, over all of the
    /// disc, so that they lie before the time told for the track's start.
    fn clock(&mut self, first_pts: u32, length: f64) -> (f64, f64) {
        if let Some(clock) = self.clock {
            return clock;
        }
        let near_end = 1.0 - 64.0 / ((self.last - self.first) as f64).max(128.0);
        let mut time_at = |fraction: f64| -> Option<f64> {
            self.jump(fraction).and_then(|()| self.prime()).ok()?;
            self.start_pts.map(|p| p as f64)
        };
        let told = first_pts as f64;
        let clock = match (time_at(0.0), time_at(near_end)) {
            (Some(from), Some(to)) => clock_of(told, from, to, near_end, length),
            // Nothing to learn from what can't be read.
            _ => (told, 1.0),
        };
        self.clock = Some(clock);
        clock
    }

    /// Go near `secs` of a track that is `length` seconds long and starts at `first_pts`. Says
    /// where it landed. MLP's rate varies: go by the share of the sectors, read the packet's
    /// time, and correct until close.
    pub fn seek(&mut self, secs: f64, first_pts: u32, length: f64) -> Result<f64> {
        let length = length.max(0.001);
        let (first, speed) = self.clock(first_pts, length);
        let (mut fraction, mut at) = (secs / length, secs);
        if speed == 0.0 {
            self.jump(fraction)?;
            self.prime()?;
            return Ok(at);
        }
        for _ in 0..5 {
            self.jump(fraction)?;
            self.prime()?;
            let Some(pts) = self.start_pts else { break };
            at = ((pts as f64 - first) / 90000.0 * speed).clamp(0.0, length);
            if (secs - at).abs() < 0.3 || fraction <= 0.0 {
                break;
            }
            fraction = (fraction + (secs - at) / length).clamp(0.0, 1.0);
        }
        if (secs - at).abs() > 5.0 && (fraction <= 0.0 || fraction >= 1.0) {
            // Times that mean nothing: by the share of the sectors alone.
            self.jump(secs / length)?;
            at = secs;
        }
        Ok(at)
    }

    /// Read ahead until the first packet is queued, so `start_pts` is known.
    pub fn prime(&mut self) -> Result<()> {
        while self.out.is_empty() && !self.done {
            self.fill()?;
        }
        Ok(())
    }

    pub fn next(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(p) = self.out.pop_front() {
                return Ok(Some(p));
            }
            if self.done {
                return Ok(None);
            }
            self.fill()?;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A disc image in the temporary folder, removed when the test ends (also when it fails).
    pub(crate) struct Temp(std::path::PathBuf);

    impl Temp {
        pub(crate) fn new(tag: &str, data: &[u8]) -> Self {
            let p = std::env::temp_dir().join(format!("barfoo-dvda-{tag}-{}.iso", std::process::id()));
            std::fs::write(&p, data).unwrap();
            Temp(p)
        }
        pub(crate) fn path(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// An ISO 9660 directory record.
    fn record(name: &str, extent: u32, size: u32, dir: bool) -> Vec<u8> {
        let mut r = vec![0u8; 33];
        r.extend(name.as_bytes());
        if r.len() % 2 == 1 {
            r.push(0);
        }
        r[0] = r.len() as u8;
        r[2..6].copy_from_slice(&extent.to_le_bytes());
        r[6..10].copy_from_slice(&extent.to_be_bytes());
        r[10..14].copy_from_slice(&size.to_le_bytes());
        r[14..18].copy_from_slice(&size.to_be_bytes());
        r[25] = if dir { 2 } else { 0 };
        r[32] = name.len() as u8;
        r
    }

    /// An ISO image whose AUDIO_TS holds the files given as (name, size its directory entry
    /// claims, contents), each from a sector of its own after the directories.
    fn image(files: &[(&str, u32, Vec<u8>)]) -> Vec<u8> {
        image_with("AUDIO_TS", files)
    }

    /// The same with another folder.
    pub(crate) fn image_with(folder: &str, files: &[(&str, u32, Vec<u8>)]) -> Vec<u8> {
        let (pvd, root, audio_ts) = (16 * SECTOR, 18u32, 19u32);
        let mut img = vec![0u8; 20 * SECTOR];
        img[pvd] = 1;
        img[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        img[pvd + 158..pvd + 162].copy_from_slice(&root.to_le_bytes());
        img[pvd + 166..pvd + 170].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        let r = record(folder, audio_ts, SECTOR as u32, true);
        img[root as usize * SECTOR..][..r.len()].copy_from_slice(&r);
        let mut dir = Vec::new();
        for (name, size, data) in files {
            dir.extend(record(name, (img.len() / SECTOR) as u32, *size, false));
            img.extend(data);
            img.resize(img.len().div_ceil(SECTOR) * SECTOR, 0);
        }
        img[audio_ts as usize * SECTOR..][..dir.len()].copy_from_slice(&dir);
        img
    }

    #[test]
    fn blank_images_are_told() {
        let error = |tag: &str, data: &[u8]| open_disc(&Temp::new(tag, data).path()).err().unwrap().to_string();
        assert!(error("zeros", &vec![0; 100 * SECTOR]).contains("only zeros"));
        assert!(error("nothing", &[]).ends_with("the file is empty"));
        let mut other = vec![0; 100 * SECTOR];
        other[50 * SECTOR..].fill(1);
        assert!(error("other", &other).ends_with("no ISO 9660 filesystem"));
        assert!(error("short", &[1; 100]).ends_with("no ISO 9660 filesystem"));
    }

    /// A pack holding one LPCM packet with a PTS: 16-bit stereo at 48 kHz.
    fn lpcm_pack(pts: u64) -> Vec<u8> {
        let mut s = vec![0u8; SECTOR];
        s[..4].copy_from_slice(&[0, 0, 1, 0xba]);
        let i = 14;
        s[i..i + 4].copy_from_slice(&[0, 0, 1, 0xbd]);
        s[i + 4..i + 6].copy_from_slice(&((SECTOR - i - 6) as u16).to_be_bytes());
        s[i + 6] = 0x81;
        s[i + 7] = 0x80;
        s[i + 8] = 5;
        s[i + 9..i + 14].copy_from_slice(&[
            0x21 | ((pts >> 29) & 0x0e) as u8,
            (pts >> 22) as u8,
            0x01 | ((pts >> 14) & 0xfe) as u8,
            (pts >> 7) as u8,
            0x01 | ((pts << 1) & 0xfe) as u8,
        ]);
        let p = i + 14;
        s[p] = 0xa0;
        s[p + 3] = 8;
        // Sub-header: 16-bit and 48 kHz for channel group 1, no group 2, channel assignment 1.
        s[p + 7] = 0x0f;
        s[p + 8] = 0x0f;
        s[p + 10] = 1;
        s
    }

    /// ATS_01_0.IFO of two sectors: the title count, then the titles as (offset in the title
    /// table, their tracks as sector ranges of one index each).
    fn ats_ifo(count: u16, titles: &[(usize, &[(u32, u32)])]) -> Vec<u8> {
        let mut d = vec![0u8; 2 * SECTOR];
        d[..12].copy_from_slice(b"DVDAUDIO-ATS");
        let t = &mut d[SECTOR..];
        t[..2].copy_from_slice(&count.to_be_bytes());
        for (n, (off, tracks)) in titles.iter().enumerate() {
            t[12 + 8 * n..16 + 8 * n].copy_from_slice(&(*off as u32).to_be_bytes());
            let r = &mut t[*off..];
            let so = 16 + 20 * tracks.len();
            r[2] = tracks.len() as u8;
            r[3] = tracks.len() as u8;
            r[12..14].copy_from_slice(&(so as u16).to_be_bytes());
            for (j, (first, last)) in tracks.iter().enumerate() {
                let e = 16 + 20 * j;
                r[e + 4] = j as u8 + 1;
                r[e + 10..e + 14].copy_from_slice(&90_000u32.to_be_bytes());
                let x = so + 12 * j;
                r[x + 4..x + 8].copy_from_slice(&first.to_be_bytes());
                r[x + 8..x + 12].copy_from_slice(&last.to_be_bytes());
            }
        }
        d
    }

    /// A disc of one title set: its IFO and an AOB of `packs` LPCM packs.
    fn disc(tag: &str, ifo: Vec<u8>, packs: u64) -> Temp {
        let aob: Vec<u8> = (0..packs).flat_map(|n| lpcm_pack(90_000 * n)).collect();
        Temp::new(tag, &image(&[("ATS_01_0.IFO", ifo.len() as u32, ifo), ("ATS_01_1.AOB", aob.len() as u32, aob)]))
    }

    /// Times at half the speed over the whole disc, and times that never move: a seek lands where
    /// the time or, without one, the share of the sectors says, not at the track's end.
    #[test]
    fn seeks_where_times_run_wrong() {
        for (tag, step, near) in [("right", 90_000, 1.0), ("half", 45_000, 1.0), ("still", 0, 1.0)] {
            let mut ifo = ats_ifo(1, &[(256, &[(0, 99), (100, 399)])]);
            for (j, (first, len)) in [(0u32, 100u32), (100, 300)].into_iter().enumerate() {
                let e = SECTOR + 256 + 16 + 20 * j;
                ifo[e + 6..e + 10].copy_from_slice(&(90_000 * first).to_be_bytes());
                ifo[e + 10..e + 14].copy_from_slice(&(90_000 * len).to_be_bytes());
            }
            let aob: Vec<u8> = (0..400).flat_map(|n| lpcm_pack(step * n)).collect();
            let d = Temp::new(tag, &image(&[("ATS_01_0.IFO", ifo.len() as u32, ifo), ("ATS_01_1.AOB", aob.len() as u32, aob)]));
            let title = open_disc(&d.path()).unwrap().remove(0);
            for (track, len) in [(0, 100.0), (1, 300.0)] {
                let mut r = Reader::new(&d.path(), &title, track).unwrap();
                let (first_pts, first) = (title.tracks[track].first_pts, title.tracks[track].first_sector);
                for secs in [len * 0.8, 0.0, 10.0, len / 2.0] {
                    let at = r.seek(secs, first_pts, len).unwrap();
                    assert!((at - secs).abs() <= near, "{tag}, track {track}: {at} for {secs}");
                    let sector = (r.next - 1 - first) as f64;
                    assert!((sector - secs).abs() <= 2.5, "{tag}, track {track}: sector {sector} for {secs}");
                }
            }
        }
    }

    /// Asking which versions to add reads the disc itself: what `metabase` keeps of it doesn't tell them,
    /// and without them every version would be added.
    #[test]
    fn versions_are_told_of_a_disc_read_before() {
        let d = disc("versions", ats_ifo(1, &[(256, &[(0, 1), (2, 3)])]), 4);
        let kept = crate::isoformat::every(|| crate::decode::probe(&d.path())).unwrap();
        let (tracks, versions) = crate::decode::probe_versions(&d.path()).unwrap();
        assert_eq!((kept.len(), tracks.len(), versions.len()), (2, 2, 1));
        assert!(versions[0].picked && tracks.iter().all(|t| versions[0].has(t.subtrack)));
    }

    /// A title count larger than the table's one sector holds: the search pointers stop at
    /// the end of the sector, and the title that is there is still found.
    #[test]
    fn title_count_past_the_table() {
        let d = disc("count", ats_ifo(0xffff, &[(1900, &[(0, 1)])]), 2);
        let titles = open_disc(&d.path()).unwrap();
        assert_eq!(titles.len(), 1);
        assert_eq!((titles[0].title, titles[0].tracks.len(), titles[0].rate), (1, 1, 48_000));
    }

    /// A first sector at the top of the u32 range: the search for the title's stream
    /// parameters finds no sectors there, and the title is left out.
    #[test]
    fn first_sector_at_the_top_of_the_range() {
        let d = disc("top", ats_ifo(2, &[(256, &[(0, 1)]), (512, &[(0xffff_fff0, 0xffff_ffff)])]), 2);
        let titles = open_disc(&d.path()).unwrap();
        assert_eq!(titles.iter().map(|t| t.title).collect::<Vec<_>>(), [1]);
    }

    /// A track that starts past the AOB sectors there are (an AOB missing from the rip): no
    /// reader, and an error saying its audio is missing. The track before it plays.
    #[test]
    fn track_past_the_aob_sectors() {
        let d = disc("missing", ats_ifo(1, &[(256, &[(0, 1), (5, 9)])]), 2);
        let titles = open_disc(&d.path()).unwrap();
        assert_eq!(titles[0].tracks.len(), 2);
        let mut r = Reader::new(&d.path(), &titles[0], 0).unwrap();
        assert!(r.next().unwrap().is_some_and(|p| !p.is_empty()));
        let e = Reader::new(&d.path(), &titles[0], 1).err().expect("a reader for a track with no audio");
        assert!(e.to_string().contains("missing"), "{e}");
    }

    /// A track whose first sector comes after its last (a damaged sector pointer): no reader.
    #[test]
    fn track_ending_before_it_starts() {
        let d = disc("backwards", ats_ifo(1, &[(256, &[(0, 1), (1, 0)])]), 2);
        let titles = open_disc(&d.path()).unwrap();
        assert_eq!(titles[0].tracks.len(), 2);
        assert!(Reader::new(&d.path(), &titles[0], 1).is_err());
    }

    /// AUDIO_TS.IFO whose directory entry claims 4 GiB: only the first 1 MiB is read. One of
    /// a real size is read whole.
    #[test]
    fn audio_ts_ifo_read_is_capped() {
        let big: Vec<u8> = (0..AUDIO_TS_IFO_SECTORS * SECTOR).map(|n| (n % 251) as u8).collect();
        let d = Temp::new("amg-big", &image(&[("AUDIO_TS.IFO", u32::MAX, big.clone())]));
        let got = audio_ts_ifo(&d.path()).unwrap();
        assert!(got == big, "read {} bytes", got.len());
        let small: Vec<u8> = (0..5000).map(|n| (n % 251) as u8).collect();
        let d = Temp::new("amg-small", &image(&[("AUDIO_TS.IFO", small.len() as u32, small.clone())]));
        assert_eq!(audio_ts_ifo(&d.path()).unwrap(), small);
    }

    /// A PES header at the end of a pack, with the PTS flag set but no room for the PTS: the
    /// packet is read without one. An ordinary packet's PTS is still read.
    #[test]
    fn pts_past_the_end_of_the_pack() {
        assert_eq!(parse_pack(&lpcm_pack(123_456_789)).and_then(|p| p.pts), Some(123_456_789));
        let mut s = vec![0u8; SECTOR];
        s[..4].copy_from_slice(&[0, 0, 1, 0xba]);
        // A padding packet up to 2035, then private stream 1 to the end of the sector: no
        // header data, and an LPCM sub-header of length 0 at 2044.
        let i = 2035;
        s[14..18].copy_from_slice(&[0, 0, 1, 0xbe]);
        s[18..20].copy_from_slice(&((i - 20) as u16).to_be_bytes());
        s[i..i + 4].copy_from_slice(&[0, 0, 1, 0xbd]);
        s[i + 4..i + 6].copy_from_slice(&((SECTOR - i - 6) as u16).to_be_bytes());
        s[i + 7] = 0x80;
        s[i + 9] = 0xa0;
        let p = parse_pack(&s).expect("the packet");
        assert_eq!((p.pts, p.header.len(), p.data.len()), (None, 0, 0));
    }

    /// A pack holding a piece of an MLP stream, in which a unit begins at `first`.
    fn mlp_pack(pts: u64, data: &[u8], first: usize) -> Vec<u8> {
        let mut s = lpcm_pack(pts);
        // The PES packet and its header take 28 bytes, the MLP header 4 with its length and 5 more.
        s[28] = 0xa1;
        s[31] = 5;
        s[32..34].copy_from_slice(&((first + 4) as u16).to_be_bytes());
        s[34..37].fill(0);
        s[37..37 + data.len()].copy_from_slice(data);
        s[18..20].copy_from_slice(&((37 + data.len() - 20) as u16).to_be_bytes());
        s
    }

    /// Two tracks of one MLP stream, the second starting between sync points: played one after
    /// the other they give every sample once, and seeks in both land on the sample.
    #[test]
    fn mlp_tracks_meet_and_seek_exactly() {
        use crate::mlp;
        let mut rng = mlp::made::Rng(0x3141_5926_5358_9793);
        let units = mlp::made::random_stream(&mut rng, mlp::made::Plan { rate_code: 0, assignment: 20, units: 4800, spare: 0, loud: false, kind: mlp::made::MLP });
        let mut samples = Vec::new();
        let mut decoder = mlp::Decoder::new();
        for u in &units {
            decoder.decode(u, &mut samples).unwrap();
        }
        let mut starts = Vec::new();
        let mut stream = Vec::new();
        for u in &units {
            starts.push(stream.len());
            stream.extend_from_slice(u);
        }
        // Which unit is the first to begin in each pack.
        const PIECE: usize = SECTOR - 37;
        let firsts: Vec<usize> = (0..stream.len().div_ceil(PIECE)).map(|n| starts.partition_point(|s| *s < n * PIECE)).collect();
        assert!(firsts.iter().zip(stream.chunks(PIECE)).enumerate().all(|(n, (f, c))| starts[*f] < n * PIECE + c.len()));
        let aob: Vec<u8> =
            stream.chunks(PIECE).enumerate().flat_map(|(n, c)| mlp_pack(75 * firsts[n] as u64, c, starts[firsts[n]] - n * PIECE)).collect();
        let packs = firsts.len() as u32;
        let split = (packs / 3..packs).find(|n| units[firsts[*n as usize]].get(4..8) != Some(&MLP_SYNC[..])).unwrap();
        let middle = firsts[split as usize];
        let mut ifo = ats_ifo(1, &[(256, &[(0, split - 1), (split, packs - 1)])]);
        for (j, (from, to)) in [(0, middle), (middle, units.len())].into_iter().enumerate() {
            let e = SECTOR + 256 + 16 + 20 * j;
            ifo[e + 6..e + 10].copy_from_slice(&(75 * from as u32).to_be_bytes());
            ifo[e + 10..e + 14].copy_from_slice(&(75 * (to - from) as u32).to_be_bytes());
        }
        let d = Temp::new("mlp", &image(&[("ATS_01_0.IFO", ifo.len() as u32, ifo), ("ATS_01_1.AOB", aob.len() as u32, aob)]));
        let rest = |d: &mut crate::decode::Decoder| {
            let mut out = Vec::new();
            while let Some(c) = d.next().unwrap() {
                out.extend(c.data);
            }
            out
        };
        let (first, second) = samples.split_at(middle * 40 * 6);
        for (track, samples) in [(10101, first), (10102, second)] {
            let mut d = crate::decode::Decoder::open(&d.path(), track).unwrap();
            assert_eq!((d.codec.as_str(), d.fmt.rate, d.fmt.bits, d.fmt.chmap.as_slice()), ("mlp", 48000, 24, &[0, 1, 2, 3, 4, 5][..]));
            assert!(rest(&mut d) == samples, "track {track}");
            let frames = samples.len() / 6;
            for at in [frames / 2 + 7, 0, 1, 25_000, frames - 11] {
                d.seek(at as f64 / 48000.0).unwrap();
                assert!(rest(&mut d) == samples[at * 6..], "track {track} from {at}");
            }
        }
    }
}
