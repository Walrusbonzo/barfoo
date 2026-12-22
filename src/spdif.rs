//! Bitstream passthrough: compressed frames are wrapped as IEC 61937 bursts (by libavformat's
//! spdif muxer) and delivered as 16-bit words for a non-audio HDMI stream. Nothing is decoded.

use crate::decode::{open_input, Chunk, PcmFormat};
use anyhow::{anyhow, Result};
use ffmpeg_next as ff;
use ff::packet::Mut as _;
use std::ffi::{c_int, c_void, CString};

const DTS_PROFILE_HD_HRA: i32 = 50;

unsafe extern "C" fn sink_write(opaque: *mut c_void, buf: *const u8, len: c_int) -> c_int {
    let sink = &mut *(opaque as *mut Vec<u8>);
    sink.extend_from_slice(std::slice::from_raw_parts(buf, len as usize));
    len
}

/// libavformat spdif muxer writing into memory.
struct Mux {
    octx: *mut ff::ffi::AVFormatContext,
    avio: *mut ff::ffi::AVIOContext,
    sink: *mut Vec<u8>,
}

impl Mux {
    /// `dtshd_rate`: DTS goes out as DTS-HD bursts at this IEC 60958 rate (Hz).
    unsafe fn new(par: *const ff::ffi::AVCodecParameters, dtshd_rate: Option<u32>) -> Result<Self> {
        let mut octx = std::ptr::null_mut();
        let name = CString::new("spdif").unwrap();
        if ff::ffi::avformat_alloc_output_context2(&mut octx, std::ptr::null_mut(), name.as_ptr(), std::ptr::null()) < 0 {
            return Err(anyhow!("FFmpeg lacks the spdif muxer"));
        }
        let sink = Box::into_raw(Box::new(Vec::<u8>::new()));
        let size = 65536;
        let buffer = ff::ffi::av_malloc(size) as *mut u8;
        let avio = ff::ffi::avio_alloc_context(buffer, size as c_int, 1, sink as *mut c_void, None, Some(sink_write), None);
        let mux = Mux { octx, avio, sink };
        (*octx).pb = avio;
        (*octx).flags |= ff::ffi::AVFMT_FLAG_CUSTOM_IO;
        let st = ff::ffi::avformat_new_stream(octx, std::ptr::null());
        if st.is_null() || ff::ffi::avcodec_parameters_copy((*st).codecpar, par) < 0 {
            return Err(anyhow!("spdif stream setup failed"));
        }
        let mut opts = std::ptr::null_mut();
        if let Some(rate) = dtshd_rate {
            let (k, v) = (CString::new("dtshd_rate").unwrap(), CString::new(rate.to_string()).unwrap());
            ff::ffi::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
        }
        let r = ff::ffi::avformat_write_header(octx, &mut opts);
        ff::ffi::av_dict_free(&mut opts);
        if r < 0 {
            return Err(anyhow!("spdif muxer rejected the stream"));
        }
        Ok(mux)
    }

    /// Wrap one compressed packet; returns whatever bursts are complete, or why the muxer
    /// refused the packet.
    unsafe fn write(&mut self, pkt: *mut ff::ffi::AVPacket) -> Result<Vec<u8>, ff::Error> {
        (*pkt).stream_index = 0;
        (*pkt).pts = ff::ffi::AV_NOPTS_VALUE;
        (*pkt).dts = ff::ffi::AV_NOPTS_VALUE;
        let r = ff::ffi::av_write_frame(self.octx, pkt);
        ff::ffi::avio_flush(self.avio);
        let bytes = std::mem::take(&mut *self.sink);
        if r < 0 {
            return Err(ff::Error::from(r));
        }
        Ok(bytes)
    }
}

impl Drop for Mux {
    fn drop(&mut self) {
        unsafe {
            ff::ffi::avformat_free_context(self.octx);
            ff::ffi::av_freep(&mut (*self.avio).buffer as *mut *mut u8 as *mut c_void);
            ff::ffi::avio_context_free(&mut self.avio);
            drop(Box::from_raw(self.sink));
        }
    }
}

pub struct Spdif {
    ictx: ff::format::context::Input,
    stream: usize,
    tb: f64,
    start: f64,
    mux: Mux,
    /// DTS-HD's IEC 60958 rate, for the muxer.
    dtshd_rate: Option<u32>,
    /// Packets the muxer refused in a row.
    refused: u32,
    pos: f64,
    /// Blu-ray: the playlist's seeker, and the chapter's (start, length) on its timeline.
    bd: Option<(Box<crate::bluray::Seeker>, f64, f64)>,
    /// Packets before this time (on the playlist) are passed over after a seek.
    skip_to: f64,
    /// For the decode-problem log: the track's name there, where its audio should end (file
    /// time, when the file says), and whether an early end was already reported.
    pub label: String,
    expected: Option<f64>,
    ended: bool,
    pub fmt: PcmFormat,
    pub codec: String,
}
unsafe impl Send for Spdif {}

/// Whether a track goes out untouched.
pub enum Tried {
    Yes(Spdif),
    /// Decode it instead: from this input (and audio stream), when it is already open.
    No(Option<(ff::format::context::Input, usize)>),
}

impl Spdif {
    /// Open `path` for passthrough if its codec is one the sink accepts (names as produced by
    /// `output::passthrough_codecs`: ac3, eac3, dts, dtshd, truehd). `No` means "decode instead".
    pub fn try_open(path: &str, sink: &[String]) -> Result<Tried> {
        if sink.is_empty() {
            return Ok(Tried::No(None));
        }
        let (ictx, stream) = open_input(path)?;
        let expected = unsafe {
            let p = ictx.as_ptr();
            ((*p).duration > 0 && (*p).duration_estimation_method != ff::ffi::AVDurationEstimationMethod::AVFMT_DURATION_FROM_BITRATE)
                .then(|| (*p).duration as f64 / ff::ffi::AV_TIME_BASE as f64)
        };
        Ok(match Self::from_input(ictx, stream, sink) {
            Ok(mut s) => {
                s.label = crate::errlog::source(path, 0);
                s.expected = expected;
                Tried::Yes(s)
            }
            Err(input) => Tried::No(Some(input)),
        })
    }

    /// A Blu-ray track for passthrough (see `try_open`).
    pub fn try_open_bluray(path: &str, subtrack: u32, sink: &[String]) -> Result<Tried> {
        if sink.is_empty() {
            return Ok(Tried::No(None));
        }
        let (playlist, si, chapter) = crate::bluray::locate(subtrack);
        let seeker = crate::bluray::Seeker::new(path, playlist)?;
        let pid = seeker.title.audio.get(si).ok_or_else(|| anyhow!("audio stream {si} missing"))?.pid;
        let (from, len) = *seeker.title.songs().get(chapter.wrapping_sub(1)).ok_or_else(|| anyhow!("chapter {chapter} missing"))?;
        let (ictx, stream) = crate::bluray::open_input(path, playlist, pid)?;
        let Ok(mut s) = Self::from_input(ictx, stream, sink) else { return Ok(Tried::No(None)) };
        s.label = crate::errlog::source(path, subtrack);
        s.expected = Some(from + len);
        s.start = seeker.title.offset_at(0.0);
        s.bd = Some((Box::new(seeker), from, len));
        s.seek(0.0)?;
        Ok(Tried::Yes(s))
    }

    /// The input comes back, as it was given, when its codec isn't one to pass through.
    fn from_input(ictx: ff::format::context::Input, stream: usize, sink: &[String]) -> Result<Self, (ff::format::context::Input, usize)> {
        let st = ictx.stream(stream).unwrap();
        let par = st.parameters();
        let (rate, profile) = unsafe { ((*par.as_ptr()).sample_rate as u32, (*par.as_ptr()).profile) };
        let name = par.id().name();
        let dts_hd = name == "dts" && profile >= DTS_PROFILE_HD_HRA;
        // (name the sink must advertise, carrier rate, carrier channels)
        let (key, carrier, channels) = match name {
            "ac3" => ("ac3", rate, 2),
            "eac3" => ("eac3", rate * 4, 2),
            "dts" if dts_hd => ("dtshd", if rate % 44100 == 0 { 176400 } else { 192000 }, 8),
            "dts" => ("dts", rate, 2),
            "truehd" => ("truehd", if rate % 44100 == 0 { 176400 } else { 192000 }, 8),
            _ => return Err((ictx, stream)),
        };
        if rate == 0 || !sink.iter().any(|c| c == key) {
            return Err((ictx, stream));
        }
        // DTS-HD's bursts go at four times the carrier rate (eight channels): 768 kHz, or 705.6
        // for the 44.1 kHz family. The muxer works out the burst period from it, and refuses a
        // rate that gives the stream no valid one.
        let dtshd_rate = dts_hd.then_some(carrier * 4);
        let Ok(mux) = (unsafe { Mux::new(par.as_ptr(), dtshd_rate) }) else { return Err((ictx, stream)) };
        let tb = f64::from(st.time_base());
        let start = if st.start_time() == ff::ffi::AV_NOPTS_VALUE { 0.0 } else { st.start_time() as f64 * tb };
        Ok(Spdif {
            ictx,
            stream,
            tb,
            start,
            mux,
            dtshd_rate,
            refused: 0,
            pos: 0.0,
            bd: None,
            skip_to: 0.0,
            label: String::new(),
            expected: None,
            ended: false,
            fmt: PcmFormat { rate: carrier, channels, bits: 16, chmap: Vec::new(), spdif: Some(key) },
            codec: key.to_string(),
        })
    }

    /// Raw IEC 61937 bytes (little-endian 16-bit words) for the next complete burst(s).
    pub fn next_bytes(&mut self) -> Result<Option<Vec<u8>>> {
        let mut pkt = ff::Packet::empty();
        loop {
            match pkt.read(&mut self.ictx) {
                Ok(()) => {}
                Err(ff::Error::Eof) => {
                    self.check_end();
                    return Ok(None);
                }
                Err(e) => {
                    let at = crate::track::fmt_time(self.track_pos());
                    crate::errlog::report(&self.label, &format!("reading stopped at {at}: {e}"));
                    return Err(e.into());
                }
            }
            if pkt.stream() != self.stream {
                continue;
            }
            if let Some(pts) = pkt.pts() {
                self.pos = (pts as f64 * self.tb - self.start).max(0.0);
                if let Some((_, from, len)) = &self.bd {
                    // On the playlist's timeline: before the chapter (or the seek target), or
                    // past its end.
                    if self.pos + 0.001 < self.skip_to {
                        continue;
                    }
                    if self.pos >= from + len {
                        return Ok(None);
                    }
                }
            }
            match unsafe { self.mux.write(pkt.as_mut_ptr()) } {
                Ok(bytes) => {
                    self.refused = 0;
                    if !bytes.is_empty() {
                        return Ok(Some(bytes));
                    }
                }
                // A damaged packet is passed over; one refused after another means the muxer
                // won't take the stream, which would otherwise play as nothing at all.
                Err(e) => {
                    self.refused += 1;
                    if self.refused >= 32 {
                        let at = crate::track::fmt_time(self.track_pos());
                        crate::errlog::report(&self.label, &format!("passthrough stopped at {at}: {e}"));
                        return Err(anyhow!("passthrough: {e}"));
                    }
                }
            }
        }
    }

    /// Where in the track the stream is.
    fn track_pos(&self) -> f64 {
        (self.pos - self.bd.as_ref().map(|b| b.1).unwrap_or(0.0)).max(0.0)
    }

    /// The data ran out: if more than a second before the track should end, report it.
    fn check_end(&mut self) {
        if std::mem::replace(&mut self.ended, true) {
            return;
        }
        let start = self.bd.as_ref().map(|b| b.1).unwrap_or(0.0);
        if let Some(exp) = self.expected.filter(|e| self.pos + 1.0 < *e) {
            crate::errlog::report(&self.label, &crate::errlog::early_end(self.pos.max(start), exp, start));
        }
    }

    pub fn next(&mut self) -> Result<Option<Chunk>> {
        let pos = self.pos;
        let pos = match &self.bd {
            Some((_, from, _)) => (pos - from).max(0.0),
            None => pos,
        };
        Ok(self.next_bytes()?.map(|b| Chunk {
            data: b.chunks_exact(2).map(|w| (i16::from_le_bytes([w[0], w[1]]) as i32) << 16).collect(),
            pos,
        }))
    }

    pub fn seek(&mut self, secs: f64) -> Result<()> {
        if let Some((bd, from, _)) = &mut self.bd {
            let at = *from + secs;
            self.start = bd.seek(&mut self.ictx, at)?;
            self.skip_to = at;
        } else {
            let ts = ((secs + self.start) * ff::ffi::AV_TIME_BASE as f64) as i64;
            self.ictx.seek(ts, ..ts + 1)?;
        }
        // A fresh muxer drops any half-assembled burst.
        let par = self.ictx.stream(self.stream).unwrap().parameters();
        self.mux = unsafe { Mux::new(par.as_ptr(), self.dtshd_rate)? };
        self.pos = self.bd.as_ref().map(|b| b.1).unwrap_or(0.0) + secs;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DTS-HD bursts at 705.6 kHz for a 44.1 kHz stream: 768 kHz gives it no valid burst
    /// period, and the muxer refuses every packet. A DTS core stream made by FFmpeg's encoder
    /// stands in for DTS-HD, which HD mode wraps the same way.
    #[test]
    fn dts_hd_rate_at_44k1() {
        let dir = std::env::temp_dir().join(format!("barfoo-spdif-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.dts");
        let made = crate::config::tool("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=1:sample_rate=44100"])
            .args(["-ac", "2", "-c:a", "dca", "-strict", "-2", "-y"])
            .arg(&p)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("ffmpeg can't make a DTS file here: not tested");
            return;
        }
        let bursts = |rate: u32| -> Result<usize, ff::Error> {
            let (mut ictx, stream) = open_input(&p.to_string_lossy()).unwrap();
            let par = ictx.stream(stream).unwrap().parameters();
            let mut mux = unsafe { Mux::new(par.as_ptr(), Some(rate)) }.unwrap();
            let (mut n, mut pkt) = (0, ff::Packet::empty());
            while pkt.read(&mut ictx).is_ok() {
                n += unsafe { mux.write(pkt.as_mut_ptr()) }?.len();
            }
            Ok(n)
        };
        let (fits, too_fast) = (bursts(705_600), bursts(768_000));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(fits.unwrap() > 0);
        assert!(too_fast.is_err());
    }
}
