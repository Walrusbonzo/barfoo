//! MLP for the decoder: a DVD-Audio track's or a file's access units, decoded by barfoo's own
//! decoder (`mlp`). FFmpeg only cuts a `.mlp` file (or another container) into its units.

use crate::decode::PcmFormat;
use crate::dvda;
use crate::mlp;
use anyhow::{bail, Result};
use ffmpeg_next as ff;

/// Where the access units come from.
enum Units {
    Disc { reader: dvda::Reader, first_pts: u32, length: f64 },
    File { ictx: ff::format::context::Input, stream: usize, tb: f64, start: f64, length: Option<f64> },
}

pub struct Mlp {
    units: Units,
    decoder: mlp::Decoder,
    /// The first major sync's, which everything is delivered in.
    format: Option<mlp::Format>,
    pub fmt: PcmFormat,
    /// Units still to come that lie before the track: decoded for what follows, not heard.
    lead: usize,
    /// Audio came since the start or the last seek. Until then units that can't be decoded are
    /// passed over, as decoding only begins at a sync point; after that they are silence.
    settled: bool,
    /// Samples per channel handed out or passed over since `base`, a time in seconds. A file's
    /// packets give their own time until audio comes.
    base: f64,
    count: u64,
    /// The units last read, interleaved and left-justified, and where it starts.
    pub data: Vec<i32>,
    at: f64,
    damage: Vec<f64>,
    /// What went wrong after `data`, for the next `read`.
    failed: Option<anyhow::Error>,
}

/// Samples per channel read at a time, or a little more: a unit has as few as 40, and everything
/// after this costs something for each piece.
const AT_ONCE: usize = 1024;

impl Mlp {
    pub fn disc(path: &str, title: &dvda::Title, track: usize) -> Result<Self> {
        let reader = dvda::Reader::new(path, title, track)?;
        let info = &title.tracks[track];
        Ok(Self::new(Units::Disc { reader, first_pts: info.first_pts, length: info.pts_len as f64 / 90000.0 }))
    }

    /// The MLP `stream` of a file FFmpeg opened; `length` in seconds when it is known.
    pub fn contained(ictx: ff::format::context::Input, stream: usize, length: Option<f64>) -> Result<Self> {
        let Some(st) = ictx.stream(stream) else { bail!("no such stream") };
        let tb = f64::from(st.time_base());
        let start = if st.start_time() == ff::ffi::AV_NOPTS_VALUE { 0.0 } else { st.start_time() as f64 * tb };
        Ok(Self::new(Units::File { ictx, stream, tb, start, length }))
    }

    fn new(units: Units) -> Self {
        Mlp {
            units,
            decoder: mlp::Decoder::new(),
            format: None,
            fmt: PcmFormat { rate: 0, channels: 0, bits: 0, chmap: vec![], spdif: None },
            lead: 0,
            settled: false,
            base: 0.0,
            count: 0,
            data: Vec::new(),
            at: 0.0,
            damage: Vec::new(),
            failed: None,
        }
    }

    /// The next access unit, and its time when it has one.
    fn unit(&mut self) -> Result<Option<(Vec<u8>, Option<f64>)>> {
        match &mut self.units {
            Units::Disc { reader, .. } => {
                let unit = reader.next()?;
                // Known as soon as there is a unit.
                self.lead += std::mem::take(&mut reader.pre_units);
                Ok(unit.map(|u| (u, None)))
            }
            Units::File { ictx, stream, tb, start, .. } => loop {
                let mut pkt = ff::Packet::empty();
                match pkt.read(ictx) {
                    Ok(()) if pkt.stream() == *stream => {
                        let time = pkt.pts().map(|t| (t as f64 * *tb - *start).max(0.0));
                        return Ok(Some((pkt.data().unwrap_or_default().to_vec(), time)));
                    }
                    Ok(()) => {}
                    Err(ff::Error::Eof) => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
            },
        }
    }

    /// Decode the next access units into `data`. False at the end.
    pub fn read(&mut self) -> Result<bool> {
        self.data.clear();
        if let Some(e) = self.failed.take() {
            return Err(e);
        }
        let enough = AT_ONCE * self.fmt.channels.max(1) as usize;
        while self.data.len() < enough {
            match self.read_unit() {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) if self.data.is_empty() => return Err(e),
                Err(e) => {
                    self.failed = Some(e);
                    break;
                }
            }
        }
        Ok(!self.data.is_empty())
    }

    /// Add an access unit that has something to hear to `data`. False at the end.
    fn read_unit(&mut self) -> Result<bool> {
        let before = self.data.len();
        loop {
            let Some((unit, time)) = self.unit()? else { return Ok(false) };
            if let Some(t) = time.filter(|_| !self.settled) {
                (self.base, self.count) = (t, 0);
            }
            let at = self.base + self.count as f64 / self.fmt.rate.max(1) as f64;
            let got = self.decoder.decode(&unit, &mut self.data);
            if let Some(now) = self.decoder.format() {
                match self.format {
                    None => {
                        let mut chmap = dvda::channel_order(now.assignment).to_vec();
                        chmap.sort();
                        let bits = if now.bits == 16 { 16 } else { 24 };
                        self.fmt = PcmFormat { rate: now.rate, channels: now.channels() as u16, bits, chmap, spdif: None };
                        self.format = Some(now);
                    }
                    Some(f) if f != now => bail!("the MLP stream's format changes at {at:.1} s"),
                    _ => {}
                }
            }
            if self.decoder.mismatched() && self.lead == 0 {
                self.damage.push(at);
            }
            let whole = self.format.map_or(0, |f| f.unit());
            let samples = match got {
                Ok(n) => n,
                Err(e @ mlp::Error::Unsupported(_)) => return Err(e.into()),
                Err(_) => {
                    if self.settled && self.lead == 0 {
                        // Silence for its length, so that what follows keeps its time.
                        self.damage.push(at);
                        self.data.resize(before + whole * self.fmt.channels as usize, 0);
                    }
                    whole
                }
            };
            if self.lead > 0 {
                self.lead -= 1;
                self.settled |= got.is_ok();
                self.data.truncate(before);
                continue;
            }
            self.count += samples as u64;
            if self.data.len() == before {
                continue;
            }
            self.settled = true;
            if before == 0 {
                self.at = at;
            }
            return Ok(true);
        }
    }

    /// Where `data` starts, in seconds.
    pub fn at(&self) -> f64 {
        self.at
    }

    /// Where damage was passed over since the last call.
    pub fn damage(&mut self) -> Vec<f64> {
        std::mem::take(&mut self.damage)
    }

    pub fn duration(&self) -> Option<f64> {
        match &self.units {
            Units::Disc { length, .. } => Some(*length),
            Units::File { length, .. } => *length,
        }
    }

    /// Go to a place near `secs`, as a rule before it: `at` tells where, after the next `read`.
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        self.base = match &mut self.units {
            // Early enough for a sync point before the target: `Reader::seek` lands within 0.3 s,
            // and there is one every 0.1 s or so.
            Units::Disc { reader, first_pts, length } => reader.seek((secs - 0.4).max(0.0), *first_pts, *length)?,
            Units::File { ictx, start, .. } => {
                let ts = ((secs + *start) * ff::ffi::AV_TIME_BASE as f64) as i64;
                ictx.seek(ts, ..ts + 1)?;
                secs
            }
        };
        self.count = 0;
        self.lead = 0;
        self.settled = false;
        self.failed = None;
        self.decoder.reset();
        Ok(())
    }
}
