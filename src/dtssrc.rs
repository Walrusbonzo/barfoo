//! DTS-HD Master Audio for the decoder: the packets of a Blu-ray playlist or a file, decoded by
//! barfoo's own decoder (`dts`). FFmpeg only takes the packets out. Streams without the lossless
//! part, and those of a kind barfoo doesn't decode, stay with FFmpeg's decoder.

use crate::decode::PcmFormat;
use crate::dts;
use crate::mlpsrc::first_time;
use anyhow::{bail, Result};
use ffmpeg_next as ff;
use std::collections::VecDeque;

pub struct Dts {
    ictx: ff::format::context::Input,
    stream: usize,
    tb: f64,
    /// Of the file, or of the disc's clip being read.
    start: f64,
    length: Option<f64>,
    /// For a Blu-ray playlist, which is sought by libbluray's entry points.
    bd: Option<Box<crate::bluray::Seeker>>,
    decoder: dts::Decoder,
    pub fmt: PcmFormat,
    /// Packets read ahead, with their times.
    ahead: VecDeque<(Vec<u8>, Option<f64>)>,
    /// Lossless audio came since the start or the last seek. Until then packets that can't be
    /// decoded are passed over, and what is lossy isn't damage.
    settled: bool,
    /// Samples per channel since `base`, a time in seconds. The packets give their own time until
    /// it is settled.
    base: f64,
    count: u64,
    /// The packet last read, interleaved and left-justified, and where it starts.
    pub data: Vec<i32>,
    at: f64,
    damage: Vec<f64>,
}

/// How many packets may come before the first lossless one, which has the format.
const SEARCH: usize = 64;
/// How many packets are read after a seek to learn its time.
const AHEAD: usize = 32;
/// Seconds decoded before the place sought. The core's bands are predicted from their past, which
/// is right again after a few packets.
const PREROLL: f64 = 0.5;

/// Is the stream DTS with the lossless part?
pub fn is_lossless(ictx: &ff::format::context::Input, stream: usize) -> bool {
    use ff::ffi::{AV_PROFILE_DTS_HD_MA, AV_PROFILE_DTS_HD_MA_X, AV_PROFILE_DTS_HD_MA_X_IMAX};
    ictx.stream(stream).is_some_and(|s| {
        let p = s.parameters();
        let profile = unsafe { (*p.as_ptr()).profile } as i64;
        p.id() == ff::codec::Id::DTS && [AV_PROFILE_DTS_HD_MA as i64, AV_PROFILE_DTS_HD_MA_X as i64, AV_PROFILE_DTS_HD_MA_X_IMAX as i64].contains(&profile)
    })
}

impl Dts {
    /// The `stream` of a file FFmpeg opened; `length` in seconds when it is known. None when it
    /// is one for FFmpeg.
    pub fn contained(ictx: ff::format::context::Input, stream: usize, length: Option<f64>) -> Result<Option<Self>> {
        let Some(st) = ictx.stream(stream) else { bail!("no such stream") };
        let tb = f64::from(st.time_base());
        let start = if st.start_time() == ff::ffi::AV_NOPTS_VALUE { 0.0 } else { st.start_time() as f64 * tb };
        Self::new(ictx, stream, tb, start, length, None)
    }

    /// The `stream` of a Blu-ray playlist, opened at its beginning.
    pub fn bluray(ictx: ff::format::context::Input, stream: usize, seeker: Box<crate::bluray::Seeker>) -> Result<Option<Self>> {
        let Some(st) = ictx.stream(stream) else { bail!("no such stream") };
        let (tb, start) = (f64::from(st.time_base()), seeker.title.offset_at(0.0));
        Self::new(ictx, stream, tb, start, None, Some(seeker))
    }

    fn new(ictx: ff::format::context::Input, stream: usize, tb: f64, start: f64, length: Option<f64>, bd: Option<Box<crate::bluray::Seeker>>) -> Result<Option<Self>> {
        let mut s = Dts {
            ictx,
            stream,
            tb,
            start,
            length,
            bd,
            decoder: dts::Decoder::new(),
            fmt: PcmFormat { rate: 0, channels: 0, bits: 0, chmap: vec![], spdif: None },
            ahead: VecDeque::new(),
            settled: false,
            base: 0.0,
            count: 0,
            data: Vec::new(),
            at: 0.0,
            damage: Vec::new(),
        };
        // The packets before the first lossless one are to come in its format too.
        while s.decoder.format().is_none() && s.ahead.len() < SEARCH {
            let Some(packet) = s.take()? else { break };
            let got = s.decoder.decode(&packet.0, &mut s.data);
            s.ahead.push_back(packet);
            if matches!(got, Err(dts::Error::Unsupported(_))) {
                return Ok(None);
            }
        }
        let Some(f) = s.decoder.format() else { return Ok(None) };
        s.fmt = PcmFormat { rate: f.rate, channels: f.channels() as u16, bits: f.bits as u8, chmap: f.chmap(), spdif: None };
        s.decoder.reset();
        Ok(Some(s))
    }

    /// The next packet from the file, and its time when it has one.
    fn take(&mut self) -> Result<Option<(Vec<u8>, Option<f64>)>> {
        let mut pkt = ff::Packet::empty();
        loop {
            match pkt.read(&mut self.ictx) {
                Ok(()) if pkt.stream() == self.stream => {
                    let time = pkt.pts().map(|t| t as f64 * self.tb - self.start);
                    return Ok(Some((pkt.data().unwrap_or_default().to_vec(), time)));
                }
                Ok(()) => {}
                Err(ff::Error::Eof) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Decode the next packet into `data`. False at the end.
    pub fn read(&mut self) -> Result<bool> {
        self.data.clear();
        loop {
            let next = match self.ahead.pop_front() {
                Some(p) => Some(p),
                None => self.take()?,
            };
            let Some((packet, time)) = next else { return Ok(false) };
            if let Some(t) = time.filter(|_| !self.settled) {
                (self.base, self.count) = (t.max(0.0), 0);
            }
            let at = self.base + self.count as f64 / self.fmt.rate.max(1) as f64;
            match self.decoder.decode(&packet, &mut self.data) {
                Ok(got) => {
                    if self.settled && !got.sound {
                        self.damage.push(at);
                    }
                    self.settled |= got.sound;
                }
                Err(e @ dts::Error::Unsupported(_)) => return Err(e.into()),
                Err(_) if self.settled => {
                    // Silence for its length, so that what follows keeps its time.
                    self.damage.push(at);
                    self.data.clear();
                    self.data.resize(self.decoder.unit() * self.fmt.channels as usize, 0);
                }
                Err(_) => self.data.clear(),
            }
            if !self.data.is_empty() {
                self.count += (self.data.len() / self.fmt.channels as usize) as u64;
                self.at = at;
                return Ok(true);
            }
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
        self.length
    }

    /// Read some packets ahead and give the first its true time, which is returned.
    fn look_ahead(&mut self) -> Result<Option<f64>> {
        let unit = self.decoder.unit() as f64 / self.fmt.rate as f64;
        let mut times: Vec<Option<f64>> = Vec::new();
        while self.ahead.len() < AHEAD {
            let Some((data, time)) = self.take()? else { break };
            // A disc's next clip has times of its own.
            let other = matches!((times.first(), time), (Some(Some(a)), Some(b)) if (b - a - times.len() as f64 * unit).abs() > 0.25);
            self.ahead.push_back((data, None));
            if other {
                break;
            }
            times.push(time);
        }
        let mut first = first_time(&times, unit);
        if self.bd.is_none() {
            // The file's times are rounded, to a millisecond in Matroska. Where they are a whole
            // number of packets from its start but for that, that's what they are.
            first = first.map(|t| {
                let whole = (t / unit).round() * unit;
                if (t - whole).abs() < 1.5 * self.tb { whole } else { t }
            });
        }
        if let Some(p) = self.ahead.front_mut() {
            p.1 = first;
        }
        Ok(first)
    }

    /// Go to a place somewhat before `secs`: `at` tells where, after the next `read`.
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        let to = (secs - PREROLL).max(0.0);
        self.go(to)?;
        // What was found may lie later.
        if self.look_ahead()?.is_some_and(|t| t > (secs - PREROLL / 2.0).max(1e-6)) && to > 0.0 {
            self.go((to - 2.0 * PREROLL).max(0.0))?;
            self.look_ahead()?;
        }
        Ok(())
    }

    fn go(&mut self, secs: f64) -> Result<()> {
        self.ahead.clear();
        if let Some(bd) = &mut self.bd {
            self.start = bd.seek(&mut self.ictx, secs)?;
        } else {
            let ts = ((secs + self.start) * ff::ffi::AV_TIME_BASE as f64) as i64;
            self.ictx.seek(ts, ..ts + 1)?;
        }
        (self.base, self.count) = (secs, 0);
        self.settled = false;
        self.decoder.reset();
        Ok(())
    }
}
