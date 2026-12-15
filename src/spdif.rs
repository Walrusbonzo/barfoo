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
    unsafe fn new(par: *const ff::ffi::AVCodecParameters, dts_hd: bool) -> Result<Self> {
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
        if dts_hd {
            let (k, v) = (CString::new("dtshd_rate").unwrap(), CString::new("768000").unwrap());
            ff::ffi::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
        }
        let r = ff::ffi::avformat_write_header(octx, &mut opts);
        ff::ffi::av_dict_free(&mut opts);
        if r < 0 {
            return Err(anyhow!("spdif muxer rejected the stream"));
        }
        Ok(mux)
    }

    /// Wrap one compressed packet; returns whatever bursts are complete.
    unsafe fn write(&mut self, pkt: *mut ff::ffi::AVPacket) -> Vec<u8> {
        (*pkt).stream_index = 0;
        (*pkt).pts = ff::ffi::AV_NOPTS_VALUE;
        (*pkt).dts = ff::ffi::AV_NOPTS_VALUE;
        ff::ffi::av_write_frame(self.octx, pkt);
        ff::ffi::avio_flush(self.avio);
        std::mem::take(&mut *self.sink)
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
    dts_hd: bool,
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

impl Spdif {
    /// Open `path` for passthrough if its codec is one the sink accepts (names as produced by
    /// `output::passthrough_codecs`: ac3, eac3, dts, dtshd, truehd). None means "decode instead".
    pub fn try_open(path: &str, sink: &[String]) -> Result<Option<Self>> {
        if sink.is_empty() {
            return Ok(None);
        }
        let (ictx, stream) = open_input(path)?;
        let expected = unsafe {
            let p = ictx.as_ptr();
            ((*p).duration > 0 && (*p).duration_estimation_method != ff::ffi::AVDurationEstimationMethod::AVFMT_DURATION_FROM_BITRATE)
                .then(|| (*p).duration as f64 / ff::ffi::AV_TIME_BASE as f64)
        };
        Ok(Self::from_input(ictx, stream, sink)?.map(|mut s| {
            s.label = crate::errlog::source(path, 0);
            s.expected = expected;
            s
        }))
    }

    /// A Blu-ray track for passthrough (see `try_open`).
    pub fn try_open_bluray(path: &str, subtrack: u32, sink: &[String]) -> Result<Option<Self>> {
        if sink.is_empty() {
            return Ok(None);
        }
        let (playlist, si, chapter) = crate::bluray::locate(subtrack);
        let seeker = crate::bluray::Seeker::new(path, playlist)?;
        let pid = seeker.title.audio.get(si).ok_or_else(|| anyhow!("audio stream {si} missing"))?.pid;
        let (from, len) = *seeker.title.songs().get(chapter.wrapping_sub(1)).ok_or_else(|| anyhow!("chapter {chapter} missing"))?;
        let (ictx, stream) = crate::bluray::open_input(path, playlist, pid)?;
        let Some(mut s) = Self::from_input(ictx, stream, sink)? else { return Ok(None) };
        s.label = crate::errlog::source(path, subtrack);
        s.expected = Some(from + len);
        s.start = seeker.title.offset_at(0.0);
        s.bd = Some((Box::new(seeker), from, len));
        s.seek(0.0)?;
        Ok(Some(s))
    }

    fn from_input(ictx: ff::format::context::Input, stream: usize, sink: &[String]) -> Result<Option<Self>> {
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
            _ => return Ok(None),
        };
        if rate == 0 || !sink.iter().any(|c| c == key) {
            return Ok(None);
        }
        let Ok(mux) = (unsafe { Mux::new(par.as_ptr(), dts_hd) }) else { return Ok(None) };
        let tb = f64::from(st.time_base());
        let start = if st.start_time() == ff::ffi::AV_NOPTS_VALUE { 0.0 } else { st.start_time() as f64 * tb };
        Ok(Some(Spdif {
            ictx,
            stream,
            tb,
            start,
            mux,
            dts_hd,
            pos: 0.0,
            bd: None,
            skip_to: 0.0,
            label: String::new(),
            expected: None,
            ended: false,
            fmt: PcmFormat { rate: carrier, channels, bits: 16, chmap: Vec::new(), spdif: Some(key) },
            codec: key.to_string(),
        }))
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
            let bytes = unsafe { self.mux.write(pkt.as_mut_ptr()) };
            if !bytes.is_empty() {
                return Ok(Some(bytes));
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
        self.mux = unsafe { Mux::new(par.as_ptr(), self.dts_hd)? };
        self.pos = self.bd.as_ref().map(|b| b.1).unwrap_or(0.0) + secs;
        Ok(())
    }
}
