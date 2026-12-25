//! MLP and TrueHD for the decoder: the access units of a DVD-Audio track, a Blu-ray playlist or a
//! file, decoded by barfoo's own decoder (`mlp`). FFmpeg only cuts a playlist, a `.mlp` or `.thd`
//! file or another container into the units. Dolby Atmos is rendered here for the speakers the
//! settings name (`atmos`).

use crate::atmos;
use crate::decode::PcmFormat;
use crate::dvda;
use crate::mlp;
use anyhow::{bail, Result};
use ffmpeg_next as ff;
use std::collections::VecDeque;

/// Where the access units come from.
enum Units {
    Disc { reader: dvda::Reader, first_pts: u32, length: f64 },
    /// `bd`: a Blu-ray playlist, sought by libbluray's entry points; `start` then follows the clip
    /// being read. `rest`: what a packet has after the unit last taken from it.
    File {
        ictx: ff::format::context::Input,
        stream: usize,
        tb: f64,
        start: f64,
        length: Option<f64>,
        bd: Option<Box<crate::bluray::Seeker>>,
        rest: Vec<u8>,
    },
}

pub struct Mlp {
    units: Units,
    decoder: mlp::Decoder,
    /// The first major sync's, which everything is delivered in.
    format: Option<mlp::Format>,
    pub fmt: PcmFormat,
    /// Units still to come that lie before the track: decoded for what follows, not heard.
    lead: usize,
    /// Units read ahead to learn where a seek has led; the first has the time found out.
    ahead: VecDeque<(Vec<u8>, Option<f64>)>,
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
    /// What Atmos is to be rendered for, and how, once it has come; then `data` is at a quarter of its
    /// level until the limiter has seen it.
    wanted: String,
    renderer: Option<Box<atmos::Renderer>>,
    limiter: atmos::Limiter,
}

/// Take the first access unit off a packet, which may hold several, and leave the others in `rest`.
fn cut(mut packet: Vec<u8>, rest: &mut Vec<u8>) -> Vec<u8> {
    let len = packet.first_chunk().map_or(0, |[a, b]: &[u8; 2]| 2 * ((*a as usize & 15) << 8 | *b as usize));
    if len >= 4 && len < packet.len() {
        *rest = packet.split_off(len);
    }
    packet
}

/// How many units are read after a seek to learn its time: more than twice what a transport
/// stream's packet holds.
const AHEAD: usize = 64;

/// Where the first of some units starts, from the times they came with; each lasts `unit` seconds.
/// After a seek in a transport stream, FFmpeg gives the time of the first unit in a packet to the
/// first sync point there, which may be several units later. From the next packet on the times are
/// right. Matroska's are rounded to a millisecond, more than a unit may last. So the middle one of
/// the later half's answers it is.
pub(crate) fn first_time(times: &[Option<f64>], unit: f64) -> Option<f64> {
    let mut starts: Vec<f64> = times.iter().enumerate().skip(times.len() / 2).filter_map(|(i, t)| t.map(|t| t - i as f64 * unit)).collect();
    starts.sort_by(f64::total_cmp);
    starts.get(starts.len() / 2).copied()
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

    /// The MLP or TrueHD `stream` of a file FFmpeg opened; `length` in seconds when it is known.
    pub fn contained(ictx: ff::format::context::Input, stream: usize, length: Option<f64>) -> Result<Self> {
        let Some(st) = ictx.stream(stream) else { bail!("no such stream") };
        let tb = f64::from(st.time_base());
        let start = crate::decode::start_of(&st);
        Ok(Self::new(Units::File { ictx, stream, tb, start, length, bd: None, rest: vec![] }))
    }

    /// The TrueHD `stream` of a Blu-ray playlist, opened at its beginning.
    pub fn bluray(ictx: ff::format::context::Input, stream: usize, seeker: Box<crate::bluray::Seeker>) -> Result<Self> {
        let Some(st) = ictx.stream(stream) else { bail!("no such stream") };
        let (tb, start) = (f64::from(st.time_base()), seeker.title.offset_at(0.0));
        Ok(Self::new(Units::File { ictx, stream, tb, start, length: None, bd: Some(seeker), rest: vec![] }))
    }

    fn new(units: Units) -> Self {
        let wanted = crate::config::atmos();
        Mlp {
            units,
            decoder: if wanted.is_empty() { mlp::Decoder::new() } else { mlp::Decoder::with_objects() },
            wanted,
            renderer: None,
            limiter: Default::default(),
            format: None,
            fmt: PcmFormat { rate: 0, channels: 0, bits: 0, chmap: vec![], spdif: None },
            lead: 0,
            ahead: VecDeque::new(),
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
        if let Some(unit) = self.ahead.pop_front() {
            return Ok(Some(unit));
        }
        match &mut self.units {
            Units::Disc { reader, .. } => {
                let unit = reader.next()?;
                // Known as soon as there is a unit.
                self.lead += std::mem::take(&mut reader.pre_units);
                Ok(unit.map(|u| (u, None)))
            }
            Units::File { ictx, stream, tb, start, rest, .. } => loop {
                if !rest.is_empty() {
                    let unit = std::mem::take(rest);
                    return Ok(Some((cut(unit, rest), None)));
                }
                let mut pkt = ff::Packet::empty();
                match pkt.read(ictx) {
                    Ok(()) if pkt.stream() == *stream => {
                        let time = pkt.pts().map(|t| t as f64 * *tb - *start);
                        return Ok(Some((cut(pkt.data().unwrap_or_default().to_vec(), rest), time)));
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
        let mut last = false;
        // The first unit tells how many channels there are.
        while self.data.len() < AT_ONCE * self.fmt.channels.max(1) as usize {
            match self.read_unit() {
                Ok(true) => {}
                Ok(false) => {
                    last = true;
                    break;
                }
                Err(e) if self.data.is_empty() && self.renderer.is_none() => return Err(e),
                Err(e) => {
                    self.failed = Some(e);
                    last = true;
                    break;
                }
            }
        }
        if self.renderer.is_some() {
            self.at = self.limiter.run(&mut self.data, self.at, self.fmt.channels as usize, self.fmt.rate, last);
            if let Some(e) = self.failed.take_if(|_| self.data.is_empty()) {
                return Err(e);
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
                (self.base, self.count) = (t.max(0.0), 0);
            }
            let at = self.base + self.count as f64 / self.fmt.rate.max(1) as f64;
            let got = self.decoder.decode(&unit, &mut self.data);
            if let Some(now) = self.decoder.format() {
                match self.format {
                    None => {
                        self.renderer = now.objects.and_then(|_| atmos::Renderer::new(&self.wanted, now.rate)).map(Box::new);
                        let bits = if now.bits == 16 && self.renderer.is_none() { 16 } else { 24 };
                        let chmap = self.renderer.as_ref().map_or_else(|| now.chmap(), |r| r.chmap());
                        let channels = if self.renderer.is_some() { chmap.len() } else { now.channels() };
                        self.fmt = PcmFormat { rate: now.rate, channels: channels as u16, bits, chmap, spdif: None };
                        self.format = Some(now);
                        if self.renderer.is_none() {
                            // Objects that begin later would come in the middle of a track.
                            self.decoder.without_objects();
                        }
                    }
                    // The renderer takes all there is.
                    Some(f) if self.renderer.is_some() && f.rate == now.rate => {}
                    // Which substreams the channels are made of doesn't matter.
                    Some(f) if (f.rate, f.chmap()) != (now.rate, now.chmap()) => {
                        // This unit's samples are laid out for the new format.
                        self.data.truncate(before);
                        bail!("the stream's format changes at {at:.1} s")
                    }
                    _ => {}
                }
            }
            if self.decoder.mismatched() && self.lead == 0 {
                self.damage.push(at);
            }
            let whole = self.format.map_or(0, |f| f.unit());
            if let (Some(r), Some(now), Ok(samples)) = (&mut self.renderer, self.decoder.format(), &got) {
                match (now.objects, self.decoder.objects()) {
                    (Some(bed), Some(o)) if *samples > 0 => r.render(&o.samples[..now.channels()], bed, &o.metadata, whole, *samples, &mut self.data),
                    (None, _) => r.channels(&now.chmap(), &mut self.data, before),
                    _ => {}
                }
            }
            let samples = match got {
                Ok(n) => n,
                Err(e @ mlp::Error::Unsupported(_)) => return Err(e.into()),
                Err(_) => {
                    if self.settled && self.lead == 0 {
                        // Silence for its length, so that what follows keeps its time.
                        self.damage.push(at);
                        self.data.resize(before + whole * self.fmt.channels as usize, 0);
                        if let Some(r) = &mut self.renderer {
                            r.pass(whole);
                        }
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

    /// The codec's name, as FFmpeg has it.
    pub fn codec(&self) -> &'static str {
        if self.format.is_some_and(|f| f.truehd) { "truehd" } else { "mlp" }
    }

    pub fn duration(&self) -> Option<f64> {
        match &self.units {
            Units::Disc { length, .. } => Some(*length),
            Units::File { length, .. } => *length,
        }
    }

    /// Read some units ahead and give the first its true time, which is returned.
    fn look_ahead(&mut self) -> Result<Option<f64>> {
        let (Units::File { tb, bd, .. }, Some(f)) = (&self.units, self.format) else { return Ok(None) };
        let unit = f.unit() as f64 / f.rate as f64;
        // Times too coarse for the units, which then begin at whole ones from the file's start.
        let coarse = *tb > unit / 4.0 && bd.is_none();
        let (mut units, mut times) = (VecDeque::new(), Vec::new());
        while units.len() < AHEAD {
            let Some((data, time)) = self.unit()? else { break };
            // A disc's next clip has times of its own.
            let other = matches!((times.first(), time), (Some(Some(a)), Some(b)) if (b - a - times.len() as f64 * unit).abs() > 0.25);
            units.push_back((data, None));
            if other {
                break;
            }
            times.push(time);
        }
        let mut first = first_time(&times, unit);
        if coarse {
            first = first.map(|t| (t / unit).round() * unit);
        }
        if let Some(u) = units.front_mut() {
            u.1 = first;
        }
        self.ahead = units;
        Ok(first)
    }

    /// Go to a place near `secs`, as a rule before it: `at` tells where, after the next `read`.
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        // Objects are silent until it is told where they are, a few times a second.
        let secs = if self.renderer.is_some() { (secs - 0.25).max(0.0) } else { secs };
        self.go(secs)?;
        // The sync point found may come after the place asked for.
        if self.look_ahead()?.is_some_and(|t| t > secs + 1e-6) && secs > 0.0 {
            self.go((secs - 0.25).max(0.0))?;
            self.look_ahead()?;
        }
        Ok(())
    }

    fn go(&mut self, secs: f64) -> Result<()> {
        self.ahead.clear();
        self.base = match &mut self.units {
            // Early enough for a sync point before the target: `Reader::seek` lands within 0.3 s,
            // and there is one every 0.1 s or so.
            Units::Disc { reader, first_pts, length } => reader.seek((secs - 0.4).max(0.0), *first_pts, *length)?,
            Units::File { ictx, start, bd: Some(bd), rest, .. } => {
                rest.clear();
                *start = bd.seek(ictx, secs)?;
                secs
            }
            Units::File { ictx, start, rest, .. } => {
                rest.clear();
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
        self.limiter.reset();
        if let Some(r) = &mut self.renderer {
            r.reset();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_units_time() {
        let unit = 40.0 / 48000.0;
        let near = |times: &[Option<f64>], to: f64, by: f64| (first_time(times, unit).unwrap() - to).abs() < by;
        // A transport stream: the first ten units are said to be seven too early.
        let times: Vec<_> = (0..AHEAD).map(|i| Some(5.0 + unit * if i < 10 { i as f64 - 7.0 } else { i as f64 })).collect();
        assert!(near(&times, 5.0, 1e-9));
        // Matroska: rounded to a millisecond.
        for start in 0..12 {
            let start = start as f64 * unit;
            let times: Vec<_> = (0..AHEAD).map(|i| Some(((start + i as f64 * unit) * 1000.0).round() / 1000.0)).collect();
            assert!(near(&times, start, unit / 2.0));
        }
        assert!(first_time(&[], unit).is_none() && first_time(&[None, None], unit).is_none());
    }
}
