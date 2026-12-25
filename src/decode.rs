//! Decoding: FLAC, WavPack, MLP, TrueHD, DTS-HD Master Audio and DST with barfoo's own
//! decoders, everything else with FFmpeg. Integer PCM is passed through untouched (left-justified
//! in i32); only float-output codecs (lossy formats, DSD) are converted, and PCM above a rate
//! limit (for DLNA).

use crate::dsdpcm::{DsdPcm, Layout};
use crate::dvda;
use crate::flacsrc::Flac;
use crate::sacd::{self, Frame, FrameReader};
use crate::track::{fmt_time, Track};
use anyhow::{anyhow, bail, Context, Result};
use ffmpeg_next as ff;
use ff::format::sample::{Sample, Type};
use std::collections::{HashMap, VecDeque};

pub fn init() {
    ff::init().expect("ffmpeg init");
    ff::util::log::set_level(ff::util::log::Level::Error);
}

#[derive(Clone, Debug, PartialEq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u16,
    /// Valid bits per sample: 16, 24 or 32.
    pub bits: u8,
    /// FFmpeg AVChannel ids in stream order (FL=0, FR=1, FC=2, LFE=3, BL=4, BR=5, ... SL=9, SR=10).
    pub chmap: Vec<i32>,
    /// The samples are an IEC 61937 bitstream of this codec (as `output::passthrough_codecs` names
    /// them), not audio: the device must be opened non-audio.
    pub spdif: Option<&'static str>,
}

pub struct Chunk {
    /// Interleaved samples, left-justified in i32.
    pub data: Vec<i32>,
    /// Start time of this chunk in seconds.
    pub pos: f64,
}

/// DSD-derived float PCM (352.8 kHz and up) is decimated to this family of rates.
fn dsd_pcm_rate(rate: u32) -> u32 {
    if rate % 48000 == 0 { crate::config::DSD_PCM_RATE / 147 * 160 } else { crate::config::DSD_PCM_RATE }
}

/// Reduce a 32-bit sample to 24 bits (kept left-justified) with triangular (TPDF) dither of
/// one 24-bit step peak, which turns the rounding error into benign, signal-independent noise.
pub fn tpdf24(v: i32, state: &mut u64) -> i32 {
    let mut next = || {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 24) as i64 & 0xff
    };
    let noise = next() - next();
    (((v as i64 + noise + 128) >> 8).clamp(-0x80_0000, 0x7f_ffff) << 8) as i32
}

/// The TPDF dither's first state.
const DITHER_SEED: u64 = 0x2545_f491_4f6c_dd1d;

/// Sample-rate reducer (SoX engine via libswresample) producing 24-bit samples in i32.
pub struct Resampler {
    swr: *mut ff::ffi::SwrContext,
    ch: usize,
    /// Linear gain (1.0 except for the optional DSD level adjustment).
    gain: f64,
    /// TPDF dither state for the 24-bit output (PCM rate reduction only).
    dither: Option<u64>,
}
unsafe impl Send for Resampler {}

impl Resampler {
    /// SoX resampler at its highest precision (28-bit, "very high quality" linear-phase
    /// filter); FFmpeg's own resampler only if this build lacks it. `dither` adds TPDF dither
    /// to the 24-bit result (used for PCM; DSD's own ultrasonic noise makes it redundant).
    pub unsafe fn new(f: *const ff::ffi::AVFrame, out_rate: u32, gain: f64, dither: bool) -> Result<Self> {
        let mut r = match Self::build(f, out_rate, gain, true) {
            Ok(r) => r,
            Err(_) => Self::build(f, out_rate, gain, false)?,
        };
        if dither {
            r.dither = Some(DITHER_SEED);
        }
        Ok(r)
    }

    /// Start afresh (after a seek): an empty filter, and the dither from its first state. The
    /// rates and formats stay, so no frame is needed to set them up again.
    pub unsafe fn reset(&mut self) -> Result<()> {
        ff::ffi::swr_close(self.swr);
        if ff::ffi::swr_init(self.swr) < 0 {
            return Err(anyhow!("cannot set up sample rate conversion"));
        }
        if self.dither.is_some() {
            self.dither = Some(DITHER_SEED);
        }
        Ok(())
    }

    unsafe fn build(f: *const ff::ffi::AVFrame, out_rate: u32, gain: f64, soxr: bool) -> Result<Self> {
        let mut swr = std::ptr::null_mut();
        let r = ff::ffi::swr_alloc_set_opts2(
            &mut swr,
            &(*f).ch_layout,
            ff::ffi::AVSampleFormat::AV_SAMPLE_FMT_S32,
            out_rate as i32,
            &(*f).ch_layout,
            std::mem::transmute::<i32, ff::ffi::AVSampleFormat>((*f).format),
            (*f).sample_rate,
            0,
            std::ptr::null_mut(),
        );
        if r >= 0 && soxr {
            let (engine, precision) = (std::ffi::CString::new("resampler").unwrap(), std::ffi::CString::new("precision").unwrap());
            ff::ffi::av_opt_set_int(swr as *mut std::ffi::c_void, engine.as_ptr(), 1, 0);
            ff::ffi::av_opt_set_double(swr as *mut std::ffi::c_void, precision.as_ptr(), 28.0, 0);
        }
        if r < 0 || ff::ffi::swr_init(swr) < 0 {
            ff::ffi::swr_free(&mut swr);
            return Err(anyhow!("cannot set up sample rate conversion"));
        }
        Ok(Resampler { swr, ch: (*f).ch_layout.nb_channels as usize, gain, dither: None })
    }

    /// Convert one decoded frame, or drain the filter tail when `f` is null.
    pub unsafe fn run(&mut self, f: *const ff::ffi::AVFrame) -> Vec<i32> {
        let n = if f.is_null() { 0 } else { (*f).nb_samples };
        let cap = ff::ffi::swr_get_out_samples(self.swr, n).max(0);
        let mut out = vec![0i32; cap as usize * self.ch];
        let mut op = out.as_mut_ptr() as *mut u8;
        let input = if f.is_null() { std::ptr::null_mut() } else { (*f).extended_data };
        let got = ff::ffi::swr_convert(self.swr, &mut op as *mut *mut u8 as _, cap, input as _, n).max(0);
        out.truncate(got as usize * self.ch);
        let gain = self.gain;
        if let Some(state) = self.dither.as_mut() {
            for v in out.iter_mut() {
                *v = tpdf24(*v, state);
            }
        } else if gain == 1.0 {
            for v in out.iter_mut() {
                *v = (((*v).saturating_add(128) >> 8).min(0x7f_ffff)) << 8;
            }
        } else {
            for v in out.iter_mut() {
                let x = ((*v as f64 * gain) as i64 + 128) >> 8;
                *v = (x.clamp(-0x80_0000, 0x7f_ffff) << 8) as i32;
            }
        }
        out
    }
}

impl Drop for Resampler {
    fn drop(&mut self) {
        unsafe { ff::ffi::swr_free(&mut self.swr) }
    }
}

enum Source {
    /// `bd`: a Blu-ray playlist, sought by libbluray's entry points (FFmpeg's own timestamp
    /// search doesn't work across its clips); `start` then follows the clip being read.
    File { ictx: ff::format::context::Input, stream: usize, tb: f64, start: f64, bd: Option<Box<crate::bluray::Seeker>> },
    /// DST in a file (DFF), unpacked by barfoo's decoder as for an SACD. `times`: those of the
    /// frames read ahead.
    DstFile { ictx: ff::format::context::Input, stream: usize, tb: f64, start: f64, dst: OwnDst, times: VecDeque<Option<i64>> },
    /// `own_dst`: unpack DST with barfoo's decoder and hand FFmpeg plain DSD. This is the
    /// default; setting BARFOO_FFMPEG_DST lets FFmpeg decode DST itself, for comparison.
    Sacd { reader: FrameReader, held: Option<Frame>, track: sacd::SacdTrack, first_lsn: u32, own_dst: Option<OwnDst> },
    /// A DVD-Audio track in LPCM.
    Dvda { reader: dvda::Reader, first_pts: u32, duration: f64 },
    /// MLP or TrueHD from a disc or a file, decoded by barfoo itself.
    Mlp(Box<crate::mlpsrc::Mlp>),
    /// DTS-HD Master Audio, the same way.
    Dts(Box<crate::dtssrc::Dts>),
    /// FLAC, decoded by barfoo itself: FFmpeg is never asked to.
    Flac(Flac),
    WavPack(Box<crate::wavpack::Decoder>),
    /// DSD in WavPack: barfoo's decoder gives FFmpeg plain DSD, as for an SACD.
    WavPackDsd(Box<crate::wavpack::Decoder>),
    /// A DTS stream stored as 16-bit PCM (DTS-CD rips): `inner` yields the PCM, whose bytes
    /// are cut into DTS frames of `spacing` bytes.
    DtsPcm { inner: Box<Decoder>, buf: Vec<u8>, spacing: usize },
}

/// barfoo's DST decoder, which does several frames at a time, and those not yet used.
struct OwnDst {
    frames: crate::dst::DstFrames,
    ahead: std::collections::VecDeque<Result<Vec<u8>>>,
}

impl OwnDst {
    /// `rate`: bytes a second for each channel.
    fn new(channels: usize, rate: u32) -> Self {
        OwnDst { frames: crate::dst::DstFrames::new(channels, (rate / sacd::FRAMES_PER_SEC) as usize), ahead: Default::default() }
    }

    /// The next frame as plain DSD, or why it won't unpack. `read` gives the packed ones.
    fn next(&mut self, mut read: impl FnMut() -> Result<Option<Vec<u8>>>) -> Result<Option<Result<Vec<u8>>>> {
        if self.ahead.is_empty() {
            let mut packed = Vec::with_capacity(self.frames.at_once());
            while packed.len() < self.frames.at_once() {
                match read() {
                    Ok(Some(f)) => packed.push(f),
                    Ok(None) => break,
                    Err(e) if packed.is_empty() => return Err(e),
                    // What was read before comes first.
                    Err(_) => break,
                }
            }
            self.ahead.extend(self.frames.decode(&packed));
        }
        Ok(self.ahead.pop_front())
    }
}

/// A stream's start time in seconds, 0 when it isn't known.
pub fn start_of(st: &ff::format::stream::Stream) -> f64 {
    match st.start_time() {
        ff::ffi::AV_NOPTS_VALUE => 0.0,
        t => t as f64 * f64::from(st.time_base()),
    }
}

/// A file's length in seconds. None when it is only estimated from the bitrate (MP3 without a VBR
/// header): too rough to tell a short file from a damaged one.
pub fn length_of(ictx: &ff::format::context::Input) -> Option<f64> {
    // SAFETY: the context is open, and only read.
    unsafe {
        let p = ictx.as_ptr();
        ((*p).duration > 0 && (*p).duration_estimation_method != ff::ffi::AVDurationEstimationMethod::AVFMT_DURATION_FROM_BITRATE)
            .then(|| (*p).duration as f64 / ff::ffi::AV_TIME_BASE as f64)
    }
}

/// Offset of a DTS core sync word (14-bit or 16-bit, as little-endian PCM bytes).
fn dts_sync(b: &[u8]) -> Option<usize> {
    b.windows(6).position(|w| {
        (w[0] == 0xff && w[1] == 0x1f && w[2] == 0x00 && w[3] == 0xe8 && w[4] & 0xf0 == 0xf0 && w[5] == 0x07)
            || (w[0] == 0xfe && w[1] == 0x7f && w[2] == 0x01 && w[3] == 0x80)
    })
}

fn pcm16_bytes(samples: &[i32], out: &mut Vec<u8>) {
    for v in samples {
        out.extend_from_slice(&((*v >> 16) as i16).to_le_bytes());
    }
}

/// Frames decoded ahead of an SACD track start to settle the conversion filters.
const SACD_PREROLL: u32 = 8;
const SACD_BACKOFF_LSN: u32 = 160;

/// How many times in a row, with no good frame between, the decoder may fail to give a frame
/// before the track is given up. Damaged data fails a frame here and there; a decoder that
/// can't go on fails every time it is asked.
const FAILURES_IN_A_ROW: u32 = 1000;

/// What a decoder notices going wrong, for the decode-problem log (see `errlog`).
#[derive(Default)]
struct Diag {
    /// The track. Its name in the log is worked out when something is reported: that asks for
    /// the file, which on a share is a round trip.
    path: String,
    subtrack: u32,
    /// Damaged frames or packets passed over, and where the first was.
    bad: u64,
    first_bad: Option<f64>,
    /// Where the audio should end (file time), when the source says.
    expected: Option<f64>,
    /// An early end was already reported.
    ended: bool,
    /// Just after a seek, until the first good frame: a decoder dropped into the middle of a
    /// stream rejects the partial packet it lands on, which is normal, not damage.
    settling: bool,
}

impl Diag {
    fn new(path: &str, subtrack: u32) -> Self {
        Diag { path: path.to_string(), subtrack, ..Default::default() }
    }

    fn report(&self, what: &str) {
        crate::errlog::report(&crate::errlog::source(&self.path, self.subtrack), what);
    }

    fn damaged(&mut self, at: f64) {
        if !self.settling {
            self.bad += 1;
            self.first_bad.get_or_insert(at);
        }
    }
}

pub struct Decoder {
    src: Source,
    diag: Diag,
    /// Absent when the source has its own decoder, and for DSD.
    dec: Option<ff::decoder::Audio>,
    /// What makes PCM of DSD.
    dsd: Option<Box<DsdPcm>>,
    /// Why DSD could not be read any further, for when what came before it has been delivered.
    failed: Option<anyhow::Error>,
    frame: ff::frame::Audio,
    resampler: Option<Resampler>,
    /// Audio decoded but not yet delivered.
    pending: VecDeque<Vec<i32>>,
    eof_sent: bool,
    flushed: bool,
    resync: bool,
    pos: f64,
    /// Output frames still to drop, and (when bounded) output frames still to deliver.
    skip: u64,
    remain: Option<u64>,
    /// Cue-sheet range: where the track starts in the file, and how long it is.
    range_start: f64,
    range_len: Option<f64>,
    /// File time the next delivered sample must have; earlier decoded samples are dropped.
    trim_to: Option<f64>,
    pub fmt: PcmFormat,
    pub codec: String,
}

pub(crate) fn open_input(path: &str) -> Result<(ff::format::context::Input, usize)> {
    #[cfg(target_os = "android")]
    let ictx = if crate::vfs::is_remote(path) {
        crate::vfs::ffmpeg_input(path)?
    } else {
        ff::format::input(&path).with_context(|| format!("open {path}"))?
    };
    #[cfg(not(target_os = "android"))]
    let ictx = ff::format::input(&path).with_context(|| format!("open {path}"))?;
    let idx = ictx
        .streams()
        .best(ff::media::Type::Audio)
        .ok_or_else(|| anyhow!("no audio stream in {path}"))?
        .index();
    Ok((ictx, idx))
}

/// A sample rate divided by the smallest whole number that brings it to `max` or below.
fn under(rate: u32, max: u32) -> u32 {
    if rate > max { rate / rate.div_ceil(max) } else { rate }
}

impl PcmFormat {
    /// The format `open_limited` gives for a source that `open` gives in this one.
    pub fn limited(&self, max_rate: u32) -> PcmFormat {
        let rate = under(self.rate, max_rate);
        PcmFormat { rate, bits: if rate == self.rate { self.bits } else { 24 }, ..self.clone() }
    }
}

fn round_bits(b: i32) -> u8 {
    match b {
        1..=16 => 16,
        17..=24 => 24,
        _ => 32,
    }
}

/// A disc: an ISO image, or a Blu-ray folder (added by its BDMV/index.bdmv).
fn is_iso(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".iso") || crate::bluray::is_folder_disc(path)
}

impl Decoder {
    // Playback uses at least 16 bits. A lossless conversion can preserve the
    // original 8-bit WavPack storage without requantising those samples.
    pub fn is_wavpack_8bit(&self) -> bool {
        matches!(&self.src, Source::WavPack(w) if w.storage == 1)
    }

    pub fn open(path: &str, subtrack: u32) -> Result<Self> {
        Self::open_limited(path, subtrack, None)
    }

    /// Like `open`, but PCM above `max_rate` is divided down by a whole number to fit under it
    /// (352.8 kHz becomes 176.4 kHz). Used for DLNA, where the renderer is silent above 192 kHz;
    /// HDMI playback never passes a limit.
    pub fn open_limited(path: &str, subtrack: u32, max_rate: Option<u32>) -> Result<Self> {
        Self::open_opts(path, subtrack, max_rate, true)
    }

    /// `unwrap_dts`: when a 16-bit stereo PCM file really carries a DTS stream, decode that
    /// stream. With false the PCM is delivered untouched (a receiver fed bit-perfect PCM over
    /// HDMI can decode the DTS itself, and checksums need the raw samples).
    pub fn open_opts(path: &str, subtrack: u32, max_rate: Option<u32>, unwrap_dts: bool) -> Result<Self> {
        Self::open_from(path, subtrack, max_rate, unwrap_dts, None)
    }

    /// `open_opts`, from the file's input when it is already open (`open_input`).
    fn open_from(path: &str, subtrack: u32, max_rate: Option<u32>, unwrap_dts: bool, input: Option<(ff::format::context::Input, usize)>) -> Result<Self> {
        Self::open_checked(path, subtrack, max_rate, unwrap_dts, input).inspect_err(|e| crate::errlog::report(&crate::errlog::source(path, subtrack), &format!("can't be played: {e:#}")))
    }

    fn open_checked(path: &str, subtrack: u32, max_rate: Option<u32>, unwrap_dts: bool, input: Option<(ff::format::context::Input, usize)>) -> Result<Self> {
        let mut d = Self::open_plain(path, subtrack, max_rate, input)?;
        if !unwrap_dts {
            return Ok(d);
        }
        let candidate = matches!(d.src, Source::File { bd: None, .. } | Source::Flac(_) | Source::WavPack(_))
            && d.resampler.is_none()
            && d.fmt.bits == 16
            && d.fmt.channels == 2
            && matches!(d.fmt.rate, 44100 | 48000);
        if !candidate {
            return Ok(d);
        }
        // Cheap common case: the first chunk has audio in it and no sync word.
        let mut bytes = Vec::new();
        if let Some(first) = d.pending.front() {
            if first.iter().any(|v| *v != 0) {
                pcm16_bytes(first, &mut bytes);
                if dts_sync(&bytes).is_none() {
                    return Ok(d);
                }
                bytes.clear();
            }
        }
        // Otherwise read on (past any silent lead-in) and look for two sync words in a row.
        let limit = d.fmt.rate as usize * 4 * 5;
        let (mut total, mut found) = (0usize, None);
        let (from, mut heard) = (d.pos, VecDeque::new());
        while let Some(chunk) = d.next()? {
            total += chunk.data.len() * 2;
            let silent = bytes.is_empty() && chunk.data.iter().all(|v| *v == 0);
            if !silent {
                pcm16_bytes(&chunk.data, &mut bytes);
            }
            heard.push_back(chunk.data);
            if silent {
                if total > limit {
                    break;
                }
                continue;
            }
            if let Some(a) = dts_sync(&bytes) {
                if let Some(gap) = dts_sync(&bytes[a + 6..]) {
                    found = Some((a, gap + 6));
                    break;
                }
            }
            if bytes.len() > 65536 {
                break;
            }
        }
        let Some((at, spacing)) = found else {
            // Not DTS: what was decoded while looking is delivered first.
            d.pending = heard;
            d.pos = from;
            return Ok(d);
        };
        bytes.drain(..at);
        let codec = ff::decoder::find(ff::codec::Id::DTS).ok_or_else(|| anyhow!("FFmpeg lacks a DTS decoder"))?;
        let dec = ff::codec::context::Context::new_with_codec(codec).decoder().audio()?;
        let mut w = Decoder {
            src: Source::DtsPcm { inner: Box::new(d), buf: bytes, spacing },
            diag: Diag::new(path, subtrack),
            dec: Some(dec),
            dsd: None,
            failed: None,
            frame: ff::frame::Audio::empty(),
            resampler: None,
            pending: VecDeque::new(),
            eof_sent: false,
            flushed: false,
            resync: false,
            pos: 0.0,
            skip: 0,
            remain: None,
            range_start: 0.0,
            range_len: None,
            trim_to: None,
            fmt: PcmFormat { rate: 0, channels: 0, bits: 0, chmap: vec![], spdif: None },
            codec: "dts".to_string(),
        };
        if !w.pull()? {
            return Err(anyhow!("DTS stream in {path} could not be decoded"));
        }
        unsafe {
            let f = w.frame.as_ptr();
            let ch = (*f).ch_layout.nb_channels as u32;
            let chmap = (0..ch)
                .map(|i| ff::ffi::av_channel_layout_channel_from_index(&(*f).ch_layout, i) as i32)
                .collect();
            let bits = if matches!(w.frame.format(), Sample::I16(_)) { 16 } else { 32 };
            w.fmt = PcmFormat { rate: (*f).sample_rate as u32, channels: ch as u16, bits, chmap, spdif: None };
        }
        let first = w.produce();
        w.pending.push_back(first);
        Ok(w)
    }

    fn open_plain(path: &str, subtrack: u32, max_rate: Option<u32>, input: Option<(ff::format::context::Input, usize)>) -> Result<Self> {
        if input.is_none() && crate::flacsrc::is_flac(path) {
            if let Some(f) = Flac::open(path)? {
                return Self::open_native(path, subtrack, max_rate, Source::Flac(f));
            }
        }
        let mut packed_dsd = None;
        if path.to_ascii_lowercase().ends_with(".wv") {
            match crate::wavpack::Decoder::open(path)? {
                Some(w) if w.is_dsd => packed_dsd = Some(Box::new(w)),
                Some(w) => return Self::open_native(path, subtrack, max_rate, Source::WavPack(Box::new(w))),
                None => {}
            }
        }
        // (channel order, valid bits) for sources whose layout FFmpeg cannot know.
        let mut layout: Option<(Vec<i32>, Option<u8>)> = None;
        // Blu-ray: the chapter's place on the playlist's timeline.
        let mut range: Option<(f64, f64)> = None;
        // Where the audio should end, when the source says (for spotting data that runs out).
        let mut expected: Option<f64> = None;
        let raw_decoder = |id: ff::codec::Id, rate: u32, channels: u16| -> Result<ff::decoder::Audio> {
            let codec = ff::decoder::find(id).ok_or_else(|| anyhow!("FFmpeg lacks a {id:?} decoder"))?;
            let mut ctx = ff::codec::context::Context::new_with_codec(codec);
            if rate > 0 {
                unsafe {
                    let p = ctx.as_mut_ptr();
                    (*p).sample_rate = rate as i32;
                    ff::ffi::av_channel_layout_default(&mut (*p).ch_layout, channels as i32);
                }
            }
            Ok(ctx.decoder().audio()?)
        };
        let limited = |rate: u32| max_rate.map_or(rate, |m| under(rate, m));
        // DSD's conversion, at a rate in bytes a second.
        let from_dsd = |layout: Layout, rate: u32, channels: usize| -> Result<Option<Box<DsdPcm>>> {
            let out = limited(if rate >= 352800 { dsd_pcm_rate(rate) } else { rate });
            Ok(Some(Box::new(DsdPcm::new(layout, channels, rate, out, 10f64.powf(crate::config::DSD_GAIN_DB / 20.0))?)))
        };
        let mut dsd = None;
        let sacd = if is_iso(path) { sacd::Image::open(path).ok() } else { None };
        let (src, dec, codec) = if let Some(w) = packed_dsd {
            dsd = from_dsd(Layout::PLAIN, w.fmt.rate, w.fmt.channels as usize)?;
            layout = Some((w.fmt.chmap.clone(), None));
            expected = w.duration();
            (Source::WavPackDsd(w), None, "wavpack".to_string())
        } else if let Some(mut image) = sacd {
            let disc = image.disc()?;
            let (area, track) = disc.locate(subtrack)?;
            let own_dst = (area.dst && std::env::var("BARFOO_FFMPEG_DST").is_err()).then(|| OwnDst::new(area.channels as usize, area.dsd_rate / 8));
            let dec = if area.dst && own_dst.is_none() {
                Some(raw_decoder(ff::codec::Id::DST, area.dsd_rate / 8, area.channels)?)
            } else {
                dsd = from_dsd(Layout::PLAIN, area.dsd_rate / 8, area.channels as usize)?;
                None
            };
            let reader = FrameReader::new(path, area, track.start_lsn)?;
            expected = Some(track.frames as f64 / sacd::FRAMES_PER_SEC as f64);
            let src = Source::Sacd { reader, held: None, track: track.clone(), first_lsn: area.first_lsn, own_dst };
            let order: &[i32] = match area.channels {
                3 => &[0, 1, 2],
                4 => &[0, 1, 4, 5],
                5 => &[0, 1, 2, 4, 5],
                6 => &[0, 1, 2, 3, 4, 5],
                _ => &[],
            };
            if !order.is_empty() || dsd.is_some() {
                layout = Some((if order.is_empty() { (0..area.channels as i32).collect() } else { order.to_vec() }, None));
            }
            (src, dec, if area.dst { "dst" } else { "dsd" }.to_string())
        } else if crate::bluray::is_bluray(path) {
            let (playlist, si, chapter) = crate::bluray::locate(subtrack);
            let mut seeker = crate::bluray::Seeker::new(path, playlist)?;
            let audio = seeker.title.audio.get(si).ok_or_else(|| anyhow!("audio stream {si} missing"))?.clone();
            let (from, len) = *seeker.title.songs().get(chapter.wrapping_sub(1)).ok_or_else(|| anyhow!("chapter {chapter} missing"))?;
            range = Some((from, from + len));
            let start = seeker.title.offset_at(0.0);
            let (mut ictx, mut stream) = crate::bluray::open_input(path, playlist, audio.pid)?;
            if crate::dtssrc::is_lossless(&ictx, stream) {
                if let Some(dts) = crate::dtssrc::Dts::bluray(ictx, stream, Box::new(seeker))? {
                    let mut d = Self::open_native(path, subtrack, max_rate, Source::Dts(Box::new(dts)))?;
                    d.set_range(from, from + len)?;
                    return Ok(d);
                }
                // Of a kind that is left to FFmpeg, from the beginning.
                seeker = crate::bluray::Seeker::new(path, playlist)?;
                (ictx, stream) = crate::bluray::open_input(path, playlist, audio.pid)?;
            }
            let st = ictx.stream(stream).unwrap();
            let tb = f64::from(st.time_base());
            let ctx = ff::codec::context::Context::from_parameters(st.parameters())?;
            if ctx.id() == ff::codec::Id::TRUEHD {
                let mlp = crate::mlpsrc::Mlp::bluray(ictx, stream, Box::new(seeker))?;
                let mut d = Self::open_native(path, subtrack, max_rate, Source::Mlp(Box::new(mlp)))?;
                d.set_range(from, from + len)?;
                return Ok(d);
            }
            let codec = ctx.id().name().to_string();
            let dec = ctx.decoder().audio()?;
            (Source::File { ictx, stream, tb, start, bd: Some(Box::new(seeker)) }, Some(dec), codec)
        } else if is_iso(path) {
            let titles = dvda::open_disc(path)?;
            let (ts, tn, track) = (subtrack / 10000, subtrack / 100 % 100, (subtrack % 100) as usize);
            let title = titles
                .iter()
                .find(|t| t.titleset == ts && t.title == tn)
                .ok_or_else(|| anyhow!("title missing"))?;
            let info = title.tracks.get(track.wrapping_sub(1)).ok_or_else(|| anyhow!("track missing"))?;
            if title.mlp {
                return Self::open_native(path, subtrack, max_rate, Source::Mlp(Box::new(crate::mlpsrc::Mlp::disc(path, title, track - 1)?)));
            }
            layout = Some((dvda::channel_order(title.assignment).to_vec(), Some(title.bits.max(16).div_ceil(8) * 8)));
            let id = if title.bits == 16 { ff::codec::Id::PCM_S16BE } else { ff::codec::Id::PCM_S24BE };
            let dec = raw_decoder(id, title.rate, title.channels())?;
            let src = Source::Dvda {
                reader: dvda::Reader::new(path, title, track - 1)?,
                first_pts: info.first_pts,
                duration: info.pts_len as f64 / 90000.0,
            };
            expected = Some(info.pts_len as f64 / 90000.0);
            (src, Some(dec), "pcm".to_string())
        } else {
            let (mut ictx, mut stream) = match input {
                Some(i) => i,
                None => open_input(path)?,
            };
            // FLAC in another container (Ogg, Matroska, MP4): FFmpeg only takes it apart.
            if ictx.stream(stream).unwrap().parameters().id() == ff::codec::Id::FLAC {
                let bare = ictx.format().name() == "flac";
                return Self::open_native(path, subtrack, max_rate, Source::Flac(if bare { Flac::open_bare(path)? } else { Flac::contained(ictx, stream)? }));
            }
            expected = length_of(&ictx);
            if matches!(ictx.stream(stream).unwrap().parameters().id(), ff::codec::Id::MLP | ff::codec::Id::TRUEHD) {
                return Self::open_native(path, subtrack, max_rate, Source::Mlp(Box::new(crate::mlpsrc::Mlp::contained(ictx, stream, expected)?)));
            }
            if crate::dtssrc::is_lossless(&ictx, stream) {
                if let Some(dts) = crate::dtssrc::Dts::contained(ictx, stream, expected)? {
                    return Self::open_native(path, subtrack, max_rate, Source::Dts(Box::new(dts)));
                }
                (ictx, stream) = open_input(path)?;
            }
            let st = ictx.stream(stream).unwrap();
            let tb = f64::from(st.time_base());
            let start = start_of(&st);
            let ctx = ff::codec::context::Context::from_parameters(st.parameters())?;
            let codec = ctx.id().name().to_string();
            // SAFETY: the context is open, and only read.
            let (rate, channels) = unsafe { ((*ctx.as_ptr()).sample_rate as u32, (*ctx.as_ptr()).ch_layout.nb_channels as usize) };
            // DFF's; FFmpeg's decoder only knows frames in one segment.
            let dst = ctx.id() == ff::codec::Id::DST && rate > 0 && (1..=6).contains(&channels) && std::env::var("BARFOO_FFMPEG_DST").is_err();
            let plain = if dst { Some(Layout::PLAIN) } else { Layout::of(ctx.id()) };
            if let Some(how) = plain {
                dsd = from_dsd(how, rate, channels)?;
                // SAFETY: as above.
                let order = (0..channels as u32).map(|i| unsafe { ff::ffi::av_channel_layout_channel_from_index(&(*ctx.as_ptr()).ch_layout, i) } as i32);
                layout = Some((order.collect(), None));
            }
            let dec = if dsd.is_some() { None } else { Some(ctx.decoder().audio()?) };
            if dst {
                let dst = OwnDst::new(channels, rate);
                (Source::DstFile { ictx, stream, tb, start, dst, times: Default::default() }, dec, codec)
            } else {
                (Source::File { ictx, stream, tb, start, bd: None }, dec, codec)
            }
        };
        let mut d = Decoder {
            src,
            diag: Diag { expected, ..Diag::new(path, subtrack) },
            dec,
            dsd,
            failed: None,
            frame: ff::frame::Audio::empty(),
            resampler: None,
            pending: VecDeque::new(),
            eof_sent: false,
            flushed: false,
            resync: true,
            pos: 0.0,
            skip: 0,
            remain: None,
            range_start: 0.0,
            range_len: None,
            trim_to: None,
            fmt: PcmFormat { rate: 0, channels: 0, bits: 0, chmap: vec![], spdif: None },
            codec,
        };
        if let Some(dsd) = &d.dsd {
            let bits = if dsd.out_rate == dsd.rate { 32 } else { 24 };
            let chmap = layout.take().map(|l| l.0).unwrap_or_default();
            d.fmt = PcmFormat { rate: dsd.out_rate, channels: dsd.channels() as u16, bits, chmap, spdif: None };
        }
        // SACD output is always decimated, so its rate is known before decoding.
        if let Source::Sacd { .. } = &d.src {
            if let Some(dec) = &d.dec {
                d.fmt.rate = limited(dsd_pcm_rate(unsafe { (*dec.as_ptr()).sample_rate } as u32));
            }
            d.sacd_seek(0)?;
        }
        // The real output format is only reliable after the first decoded frame.
        if !d.pull()? {
            return Err(anyhow!("no decodable audio in {path}"));
        }
        if d.dsd.is_none() {
            // SAFETY: `pull` left a frame.
            unsafe { d.format_of_frame(layout, limited)? };
        }
        let first = d.produce();
        d.pending.push_back(first);
        if let Some((from, to)) = range {
            d.set_range(from, to)?;
        }
        Ok(d)
    }

    /// Takes the output's format from the first frame decoded by FFmpeg.
    unsafe fn format_of_frame(&mut self, layout: Option<(Vec<i32>, Option<u8>)>, limited: impl Fn(u32) -> u32) -> Result<()> {
        let d = self;
        let f = d.frame.as_ptr();
        let raw_bits = d.dec.as_ref().map_or(0, |c| (*c.as_ptr()).bits_per_raw_sample);
        let float = matches!(d.frame.format(), Sample::F32(_) | Sample::F64(_));
        let mut rate = (*f).sample_rate as u32;
        let mut bits = match d.frame.format() {
            Sample::I16(_) | Sample::U8(_) => 16,
            Sample::I32(_) if raw_bits > 0 => round_bits(raw_bits),
            _ => 32,
        };
        if float && rate >= 352800 {
            rate = limited(dsd_pcm_rate(rate));
            bits = 24;
            d.resampler = Some(Resampler::new(f, rate, 10f64.powf(crate::config::DSD_GAIN_DB / 20.0), false)?);
        } else if limited(rate) != rate {
            rate = limited(rate);
            bits = 24;
            d.resampler = Some(Resampler::new(f, rate, 1.0, true)?);
        }
        let ch = (*f).ch_layout.nb_channels as u32;
        let chmap = match layout {
            Some((order, forced)) if order.len() == ch as usize => {
                // Resampled audio is 24-bit, whatever the source was.
                bits = forced.filter(|_| d.resampler.is_none()).unwrap_or(bits);
                order
            }
            _ => (0..ch)
                .map(|i| ff::ffi::av_channel_layout_channel_from_index(&(*f).ch_layout, i) as i32)
                .collect(),
        };
        d.fmt = PcmFormat { rate, channels: ch as u16, bits, chmap, spdif: None };
        Ok(())
    }

    /// Use this many threads for what is heavy: DSD, and unpacking it. What comes out stays the same.
    pub fn spread(&mut self, threads: usize) {
        if let Some(dsd) = self.dsd.as_mut() {
            dsd.spread(threads);
        }
        match &mut self.src {
            Source::Sacd { own_dst: Some(dst), .. } | Source::DstFile { dst, .. } => dst.frames.spread(threads),
            Source::WavPackDsd(w) => w.spread(threads),
            _ => {}
        }
    }

    /// The native decoders deliver interleaved, left-justified PCM.
    fn open_native(path: &str, subtrack: u32, max_rate: Option<u32>, src: Source) -> Result<Self> {
        let (codec, fmt) = match &src {
            Source::Flac(f) => ("flac", f.fmt.clone()),
            Source::WavPack(w) => ("wavpack", w.fmt.clone()),
            // Known after the first unit.
            Source::Mlp(m) => ("", m.fmt.clone()),
            Source::Dts(s) => ("dts", s.fmt.clone()),
            _ => unreachable!(),
        };
        let mut d = Decoder {
            diag: Diag::new(path, subtrack),
            fmt,
            src,
            dec: None,
            dsd: None,
            failed: None,
            frame: ff::frame::Audio::empty(),
            resampler: None,
            pending: VecDeque::new(),
            eof_sent: false,
            flushed: false,
            resync: true,
            pos: 0.0,
            skip: 0,
            remain: None,
            range_start: 0.0,
            range_len: None,
            trim_to: None,
            codec: codec.to_string(),
        };
        if !d.pull()? {
            return Err(anyhow!("no decodable audio in {path}"));
        }
        // The real format is only certain after the first block.
        let (source, duration) = match &d.src {
            Source::Flac(f) => (f.fmt.clone(), f.duration()),
            Source::WavPack(w) => (w.fmt.clone(), w.duration()),
            Source::Mlp(m) => (m.fmt.clone(), m.duration()),
            Source::Dts(s) => (s.fmt.clone(), s.duration()),
            _ => unreachable!(),
        };
        d.diag.expected = duration;
        if let Source::Mlp(m) = &d.src {
            d.codec = m.codec().to_string();
        }
        d.fmt = max_rate.map_or(source.clone(), |m| source.limited(m));
        if d.fmt.rate != source.rate {
            // The resampler takes FFmpeg's frames: an empty one tells it the source's format.
            let like = crate::flacsrc::frame(&[], source.channels, source.rate);
            d.resampler = Some(unsafe { Resampler::new(like.as_ptr(), d.fmt.rate, 1.0, true)? });
        }
        let first = d.produce();
        d.pending.push_back(first);
        Ok(d)
    }

    /// Position the SACD reader `offset` frames (1/75 s) into the track, with pre-roll.
    fn sacd_seek(&mut self, offset: u32) -> Result<()> {
        let Source::Sacd { reader, held, track, first_lsn, own_dst } = &mut self.src else { return Ok(()) };
        if let Some(dst) = own_dst {
            dst.ahead.clear();
        }
        let offset = offset.min(track.frames);
        let target = track.start + offset;
        let want = target.saturating_sub(SACD_PREROLL);
        let guess = track.start_lsn as u64 + offset as u64 * track.length_lsn as u64 / track.frames.max(1) as u64;
        let mut est = (guess as u32).saturating_sub(SACD_BACKOFF_LSN).max(*first_lsn);
        *held = None;
        loop {
            reader.jump(est);
            let Some(mut f) = reader.next()? else { break };
            if f.time > want && est > *first_lsn {
                est = est.saturating_sub((f.time - want) * 16 + SACD_BACKOFF_LSN).max(*first_lsn);
                continue;
            }
            while f.time < want {
                match reader.next()? {
                    Some(n) => f = n,
                    None => break,
                }
            }
            *held = Some(f);
            break;
        }
        let per_frame = (self.fmt.rate / sacd::FRAMES_PER_SEC) as u64;
        let pre = held.as_ref().map(|f| target.saturating_sub(f.time)).unwrap_or(0);
        self.skip = pre as u64 * per_frame;
        self.remain = Some((track.frames - offset) as u64 * per_frame);
        self.pos = offset as f64 / sacd::FRAMES_PER_SEC as f64;
        self.resync = false;
        Ok(())
    }

    /// Decode until `self.frame` holds a frame. Returns false at end of stream.
    fn pull(&mut self) -> Result<bool> {
        // barfoo's own decoders: read the next block, noting any damage passed over on the way.
        macro_rules! native {
            ($($kind:ident),*) => {
                match &mut self.src {
                    $(Source::$kind(s) => {
                        let got = s.read();
                        for at in s.damage() {
                            self.diag.damaged(at);
                        }
                        self.diag.settling = false;
                        return got;
                    })*
                    _ => {}
                }
            };
        }
        native!(Flac, WavPack, Mlp, Dts);
        if let Some(mut dsd) = self.dsd.take() {
            let got = self.pull_dsd(&mut dsd);
            self.dsd = Some(dsd);
            return got;
        }
        let Some(dec) = self.dec.as_mut() else { return Ok(false) };
        let mut pkt = ff::Packet::empty();
        // Times the decoder failed to give a frame since the last good one (a good frame
        // returns from here).
        let mut failures = 0u32;
        loop {
            match dec.receive_frame(&mut self.frame) {
                Ok(()) => {
                    self.diag.settling = false;
                    return Ok(true);
                }
                Err(ff::Error::Eof) => return Ok(false),
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => {}
                Err(e) => {
                    failures += 1;
                    if failures >= FAILURES_IN_A_ROW {
                        // The decoder can't go on: the track ends here and the log gives this
                        // as the reason, so the failures counted as damage before it come off.
                        if !self.diag.settling {
                            self.diag.bad = self.diag.bad.saturating_sub(u64::from(failures - 1));
                        }
                        bail!("the decoder failed {failures} times in a row: {e}");
                    }
                    // A damaged frame: passed over, and counted for the log.
                    self.diag.damaged(self.pos);
                    continue;
                }
            }
            if self.eof_sent {
                return Ok(false);
            }
            match &mut self.src {
                Source::File { ictx, stream, .. } => match pkt.read(ictx) {
                    Ok(()) => {
                        if pkt.stream() == *stream && refused(dec.send_packet(&pkt)) {
                            self.diag.damaged(self.pos);
                        }
                    }
                    Err(ff::Error::Eof) => {
                        let _ = dec.send_eof();
                        self.eof_sent = true;
                    }
                    Err(e) => return Err(e.into()),
                },
                // Handled above.
                Source::Flac(_) | Source::WavPack(_) | Source::Mlp(_) | Source::Dts(_) | Source::WavPackDsd(_) | Source::DstFile { .. } => return Ok(false),
                Source::DtsPcm { inner, buf, spacing } => {
                    // Top up to one whole frame, aligned on a sync word.
                    let mut ended = false;
                    loop {
                        match dts_sync(buf) {
                            Some(0) if buf.len() >= *spacing || ended => break,
                            Some(n) if n > 0 => {
                                buf.drain(..n);
                                continue;
                            }
                            None if buf.len() > 5 => {
                                let keep = buf.len() - 5;
                                buf.drain(..keep);
                            }
                            _ => {}
                        }
                        if ended {
                            buf.clear();
                            break;
                        }
                        match inner.next()? {
                            Some(c) => pcm16_bytes(&c.data, buf),
                            None => ended = true,
                        }
                    }
                    if buf.len() < 16 {
                        let _ = dec.send_eof();
                        self.eof_sent = true;
                    } else {
                        let n = (*spacing).min(buf.len());
                        let frame: Vec<u8> = buf.drain(..n).collect();
                        if refused(dec.send_packet(&ff::Packet::copy(&frame))) {
                            self.diag.damaged(self.pos);
                        }
                    }
                }
                Source::Dvda { reader, .. } => match reader.next()? {
                    Some(p) => {
                        let _ = dec.send_packet(&ff::Packet::copy(&p));
                    }
                    None => {
                        let _ = dec.send_eof();
                        self.eof_sent = true;
                    }
                },
                // DST, for FFmpeg's decoder.
                Source::Sacd { reader, held, .. } => match held.take().map_or_else(|| reader.next(), |f| Ok(Some(f)))? {
                    Some(f) => {
                        let _ = dec.send_packet(&ff::Packet::copy(&f.data));
                    }
                    None => {
                        let _ = dec.send_eof();
                        self.eof_sent = true;
                    }
                },
            }
        }
    }

    /// Reads as much DSD as it is best to convert at once. Returns false at the end.
    fn pull_dsd(&mut self, dsd: &mut DsdPcm) -> Result<bool> {
        // It may have been read while what came before was converted.
        if dsd.packets.is_empty() {
            if let Some(e) = self.failed.take() {
                return Err(e);
            }
            dsd.packets = self.read_dsd(dsd.at_once(), dsd.bytes_per_second(), self.pos)?;
        }
        Ok(!dsd.packets.is_empty())
    }

    /// Converts what `pull_dsd` read. Where that is shared out over threads, the next stretch is unpacked
    /// meanwhile: neither can use all of them all the time.
    fn convert_dsd(&mut self, dsd: &mut DsdPcm) -> Vec<i32> {
        let unpacks = matches!(self.src, Source::WavPackDsd(_) | Source::DstFile { .. } | Source::Sacd { own_dst: Some(_), .. });
        if !unpacks || !dsd.is_spread() {
            return dsd.convert();
        }
        let (at_once, rate) = (dsd.at_once(), dsd.bytes_per_second());
        let next = self.pos + dsd.packets.iter().map(Vec::len).sum::<usize>() as f64 / rate;
        let (done, read) = std::thread::scope(|s| {
            let converting = std::thread::Builder::new().name("converting".into()).spawn_scoped(s, || dsd.convert());
            let read = converting.is_ok().then(|| self.read_dsd(at_once, rate, next));
            (converting.ok().map(|c| c.join().unwrap_or_else(|e| std::panic::resume_unwind(e))), read)
        });
        match read {
            Some(Ok(packets)) => dsd.packets = packets,
            Some(Err(e)) => self.failed = Some(e),
            None => {}
        }
        // There may have been no thread for it.
        done.unwrap_or_else(|| dsd.convert())
    }

    /// Packets of DSD with `at_once` bytes or more, or what is left. `rate`: in bytes a second. `pos`: where
    /// the first one falls, for the log.
    fn read_dsd(&mut self, at_once: usize, rate: f64, pos: f64) -> Result<Vec<Vec<u8>>> {
        let (mut packets, mut bytes) = (Vec::new(), 0);
        while !self.eof_sent && (bytes == 0 || bytes < at_once) {
            let at = pos + bytes as f64 / rate;
            match self.dsd_packet(at) {
                Ok(Some((packet, time))) => {
                    self.diag.settling = false;
                    if bytes == 0 && self.resync {
                        if let (Source::File { tb, start, .. } | Source::DstFile { tb, start, .. }, Some(pts)) = (&self.src, time) {
                            self.pos = (pts as f64 * tb - start).max(0.0);
                        }
                        self.resync = false;
                    }
                    bytes += packet.len();
                    packets.push(packet);
                }
                Ok(None) => self.eof_sent = true,
                Err(e) if bytes == 0 => return Err(e),
                Err(e) => {
                    self.failed = Some(e);
                    break;
                }
            }
        }
        Ok(packets)
    }

    /// The next packet of plain DSD and its time, where the source gives one. `at`: where it falls, for
    /// the log.
    fn dsd_packet(&mut self, at: f64) -> Result<Option<(Vec<u8>, Option<i64>)>> {
        /// DSD that won't unpack is silence, and counted.
        fn or_silence(unpacked: Result<Vec<u8>>, dst: &OwnDst, diag: &mut Diag, at: f64) -> Vec<u8> {
            unpacked.unwrap_or_else(|_| {
                diag.damaged(at);
                vec![crate::wavpack::DSD_SILENCE; dst.frames.frame_bytes()]
            })
        }
        let mut pkt = ff::Packet::empty();
        // The file's next packet.
        let mut packet = |ictx: &mut ff::format::context::Input, stream: usize| loop {
            match pkt.read(ictx) {
                Ok(()) if pkt.stream() == stream => return Ok(Some((pkt.data().unwrap_or(&[]).to_vec(), pkt.pts()))),
                Ok(()) => {}
                Err(ff::Error::Eof) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        };
        match &mut self.src {
            Source::File { ictx, stream, .. } => packet(ictx, *stream),
            Source::DstFile { ictx, stream, dst, times, .. } => {
                let read = || {
                    Ok(packet(ictx, *stream)?.map(|(data, time)| {
                        times.push_back(time);
                        data
                    }))
                };
                let unpacked = dst.next(read)?;
                Ok(unpacked.map(|u| (or_silence(u, dst, &mut self.diag, at), times.pop_front().flatten())))
            }
            Source::Sacd { reader, held, own_dst, .. } => {
                let mut read = || Ok(held.take().map_or_else(|| reader.next(), |f| Ok(Some(f)))?.map(|f| f.data));
                let Some(dst) = own_dst else { return Ok(read()?.map(|d| (d, None))) };
                let unpacked = dst.next(read)?;
                Ok(unpacked.map(|u| (or_silence(u, dst, &mut self.diag, at), None)))
            }
            Source::WavPackDsd(w) => {
                let got = w.read();
                for at in w.damage() {
                    self.diag.damaged(at);
                }
                Ok(got?.then(|| (w.dsd.clone(), None)))
            }
            _ => Ok(None),
        }
    }

    /// Turn the frame in `self.frame` into interleaved output samples.
    fn produce(&mut self) -> Vec<i32> {
        let native = match &mut self.src {
            Source::Flac(f) => Some((f.at(), &f.fmt, &mut f.data)),
            Source::WavPack(w) => Some((w.at(), &w.fmt, &mut w.data)),
            Source::Mlp(m) => Some((m.at(), &m.fmt, &mut m.data)),
            Source::Dts(s) => Some((s.at(), &s.fmt, &mut s.data)),
            _ => None,
        };
        if let Some((at, fmt, samples)) = native {
            if std::mem::take(&mut self.resync) {
                self.pos = at;
            }
            let data = std::mem::take(samples);
            return match self.resampler.as_mut() {
                Some(r) => unsafe { r.run(crate::flacsrc::frame(&data, fmt.channels, fmt.rate).as_ptr()) },
                None => data,
            };
        }
        if let Some(mut dsd) = self.dsd.take() {
            let samples = self.convert_dsd(&mut dsd);
            self.dsd = Some(dsd);
            return samples;
        }
        // Position from the frame's own timestamp after a seek, and on every frame until the
        // seek target is reached: a decoder finding its feet after a jump can drop or hold
        // frames, so counted samples alone drift. Not so with a resampler, whose output comes
        // later than its input.
        if self.resync || self.trim_to.is_some() && self.resampler.is_none() {
            if let (Source::File { tb, start, .. }, Some(pts)) = (&self.src, self.frame.pts()) {
                self.pos = (pts as f64 * tb - start).max(0.0);
            }
            self.resync = false;
        }
        if let Some(r) = self.resampler.as_mut() {
            return unsafe { r.run(self.frame.as_ptr()) };
        }
        let n = self.frame.samples();
        let ch = self.fmt.channels.max(1) as usize;
        let mut out = vec![0i32; n * ch];
        unsafe {
            let f = self.frame.as_ptr();
            let fch = ((*f).ch_layout.nb_channels as usize).min(ch);
            let planes = (*f).extended_data;
            macro_rules! fill {
                ($t:ty, $planar:expr, $conv:expr) => {{
                    if $planar {
                        for c in 0..fch {
                            let p = *planes.add(c) as *const $t;
                            for i in 0..n {
                                out[i * ch + c] = $conv(p.add(i).read_unaligned());
                            }
                        }
                    } else {
                        let p = *planes as *const $t;
                        let stride = (*f).ch_layout.nb_channels as usize;
                        for i in 0..n {
                            for c in 0..fch {
                                out[i * ch + c] = $conv(p.add(i * stride + c).read_unaligned());
                            }
                        }
                    }
                }};
            }
            let pl = |t: Type| t == Type::Planar;
            match self.frame.format() {
                Sample::I16(t) => fill!(i16, pl(t), |v: i16| (v as i32) << 16),
                Sample::I32(t) => fill!(i32, pl(t), |v: i32| v),
                Sample::U8(t) => fill!(u8, pl(t), |v: u8| ((v as i32) - 128) << 24),
                Sample::F32(t) => fill!(f32, pl(t), |v: f32| (v as f64 * 2147483648.0) as i32),
                Sample::F64(t) => fill!(f64, pl(t), |v: f64| (v * 2147483648.0) as i32),
                Sample::I64(t) => fill!(i64, pl(t), |v: i64| (v >> 32) as i32),
                _ => {}
            }
        }
        out
    }

    pub fn next(&mut self) -> Result<Option<Chunk>> {
        match self.next_inner() {
            Ok(None) => {
                self.check_end();
                Ok(None)
            }
            Err(e) => {
                let at = fmt_time((self.pos - self.range_start).max(0.0));
                self.diag.report(&format!("decoding stopped at {at}: {e:#}"));
                Err(e)
            }
            ok => ok,
        }
    }

    /// At the end of the audio: if it ended more than a second before the source said it
    /// would (a damaged or incomplete file or disc image), report it.
    fn check_end(&mut self) {
        if std::mem::replace(&mut self.diag.ended, true) || self.remain == Some(0) {
            return;
        }
        let expected = self.range_len.map(|l| self.range_start + l).or(self.diag.expected);
        if let Some(exp) = expected.filter(|e| self.pos + 1.0 < *e) {
            self.diag.report(&crate::errlog::early_end(self.pos, exp, self.range_start));
        }
    }

    fn next_inner(&mut self) -> Result<Option<Chunk>> {
        let ch = self.fmt.channels.max(1) as usize;
        loop {
            if self.remain == Some(0) {
                return Ok(None);
            }
            let mut data = if let Some(d) = self.pending.pop_front() {
                d
            } else if self.pull()? {
                self.produce()
            } else if let (false, Some(dsd)) = (self.flushed, self.dsd.as_mut()) {
                self.flushed = true;
                dsd.rest()
            } else if let (false, Some(r)) = (self.flushed, self.resampler.as_mut()) {
                self.flushed = true;
                unsafe { r.run(std::ptr::null()) }
            } else {
                return Ok(None);
            };
            if let Some(t) = self.trim_to {
                let frames = data.len() / ch;
                let rate = self.fmt.rate.max(1) as f64;
                let cut = (((t - self.pos) * rate).round().max(0.0) as usize).min(frames);
                data.drain(..cut * ch);
                self.pos += cut as f64 / rate;
                if cut < frames {
                    self.trim_to = None;
                }
            }
            let drop = self.skip.min((data.len() / ch) as u64);
            self.skip -= drop;
            data.drain(..drop as usize * ch);
            if let Some(r) = self.remain.as_mut() {
                let keep = (*r).min((data.len() / ch) as u64);
                data.truncate(keep as usize * ch);
                *r -= keep;
            }
            if data.is_empty() {
                continue;
            }
            let pos = (self.pos - self.range_start).max(0.0);
            self.pos += (data.len() / ch) as f64 / self.fmt.rate.max(1) as f64;
            return Ok(Some(Chunk { data, pos }));
        }
    }

    /// Output frames from `from` to `to`, each rounded to a whole frame of the file, so tracks
    /// that meet share the frame between them exactly.
    fn frames_between(&self, from: f64, to: f64) -> u64 {
        let rate = self.fmt.rate as f64;
        ((to * rate).round() - (from * rate).round()).max(0.0) as u64
    }

    /// Confine playback to [start, end) seconds of the file (cue-sheet tracks, Blu-ray chapters).
    pub fn set_range(&mut self, start: f64, end: f64) -> Result<()> {
        if end <= start {
            return Ok(());
        }
        self.range_start = start;
        self.range_len = Some(end - start);
        if start > 0.0 {
            return self.seek(0.0);
        }
        self.remain = Some(self.frames_between(start, end));
        Ok(())
    }

    /// Seek to `rel` seconds from the start of the track.
    pub fn seek(&mut self, rel: f64) -> Result<()> {
        self.seek_inner(rel).inspect_err(|e| self.diag.report(&format!("can't go to {}: {e:#}", fmt_time(rel.max(0.0)))))
    }

    fn seek_inner(&mut self, rel: f64) -> Result<()> {
        let secs = rel + self.range_start;
        if let Some(len) = self.range_len {
            self.remain = Some(self.frames_between(secs, self.range_start + len));
            self.trim_to = Some(secs);
        }
        match &mut self.src {
            Source::File { ictx, start, bd: Some(bd), .. } => {
                *start = bd.seek(ictx, secs)?;
                self.pos = secs;
                self.resync = true;
            }
            Source::File { ictx, start, .. } | Source::DstFile { ictx, start, .. } => {
                let ts = ((secs + *start) * ff::ffi::AV_TIME_BASE as f64) as i64;
                ictx.seek(ts, ..ts + 1)?;
                if let Source::DstFile { dst, times, .. } = &mut self.src {
                    dst.ahead.clear();
                    times.clear();
                }
                self.pos = secs;
                self.resync = true;
            }
            Source::WavPack(w) => {
                w.seek(secs)?;
                self.pos = secs;
                self.resync = true;
            }
            Source::WavPackDsd(w) => {
                // From a little before, for the conversion's filters, and on a whole 1/75 s, so
                // that the PCM's samples fall where they do without a jump.
                let unit = sacd::FRAMES_PER_SEC as f64;
                let from = ((secs * unit).floor() - SACD_PREROLL as f64).max(0.0) / unit;
                w.seek(from)?;
                self.pos = from;
                self.trim_to = Some(secs);
                self.resync = false;
            }
            Source::Flac(flac) => {
                flac.seek(secs)?;
                self.pos = secs;
                // In another container the block that holds the target comes whole.
                self.trim_to = Some(secs);
                self.resync = true;
            }
            Source::Sacd { .. } => self.sacd_seek((secs * sacd::FRAMES_PER_SEC as f64) as u32)?,
            Source::DtsPcm { inner, buf, .. } => {
                inner.seek(secs)?;
                buf.clear();
                self.pos = secs;
                self.resync = false;
            }
            Source::Dvda { reader, first_pts, duration } => {
                self.pos = reader.seek(secs, *first_pts, *duration)?;
                self.resync = false;
            }
            Source::Mlp(m) => {
                m.seek(secs)?;
                self.pos = secs;
                // It begins at a sync point, usually before the target.
                self.trim_to = Some(secs);
                self.resync = true;
            }
            Source::Dts(s) => {
                s.seek(secs)?;
                self.pos = secs;
                // It begins earlier, so that nothing of the start is heard.
                self.trim_to = Some(secs);
                self.resync = true;
            }
        }
        if let Some(dec) = self.dec.as_mut() {
            dec.flush();
        }
        if let Some(dsd) = self.dsd.as_mut() {
            dsd.reset()?;
        }
        self.failed = None;
        self.diag.settling = true;
        self.pending.clear();
        self.eof_sent = false;
        self.flushed = false;
        if let Some(r) = self.resampler.as_mut() {
            // Fresh filter state; SACD pre-roll (or a few ms for files) settles it.
            unsafe { r.reset()? };
        }
        Ok(())
    }
}

impl Drop for Decoder {
    /// Damaged frames are summed up once per track rather than reported one by one.
    fn drop(&mut self) {
        if self.diag.bad > 0 {
            let first = fmt_time((self.diag.first_bad.unwrap_or(0.0) - self.range_start).max(0.0));
            let n = self.diag.bad;
            self.diag.report(
                &format!("{n} damaged frame{} passed over (heard as a gap or a click), the first at {first}", if n == 1 { "" } else { "s" }),
            );
        }
    }
}

/// Did the decoder refuse a packet as damaged (as opposed to asking for it again later)?
fn refused(r: Result<(), ff::Error>) -> bool {
    match r {
        Ok(()) | Err(ff::Error::Eof) => false,
        Err(ff::Error::Other { errno }) => errno != libc::EAGAIN,
        Err(_) => true,
    }
}

/// What the engine plays: decoded PCM, or an untouched bitstream when the sink accepts it.
pub enum Stream {
    Pcm(Decoder),
    Spdif(crate::spdif::Spdif),
}

impl Stream {
    /// `sink` lists the compressed formats the output accepts (empty = always decode).
    pub fn open(track: &Track, sink: &[String]) -> Result<Self> {
        let (path, subtrack) = (track.path.as_str(), track.subtrack);
        let passthrough = if crate::flacsrc::is_flac(path) || path.to_ascii_lowercase().ends_with(".wv") {
            // Never a bitstream a receiver takes: no need to open it to see.
            Ok(crate::spdif::Tried::No(None))
        } else if subtrack == 0 && !is_iso(path) {
            crate::spdif::Spdif::try_open(path, sink)
        } else if crate::bluray::is_bluray(path) {
            crate::spdif::Spdif::try_open_bluray(path, subtrack, sink)
        } else {
            Ok(crate::spdif::Tried::No(None))
        };
        let input = match passthrough {
            Ok(crate::spdif::Tried::Yes(s)) => return Ok(Stream::Spdif(s)),
            Ok(crate::spdif::Tried::No(input)) => input,
            Err(e) => {
                crate::errlog::report(&crate::errlog::source(path, subtrack), &format!("can't be played: {e:#}"));
                return Err(e);
            }
        };
        // A sink that decodes DTS gets DTS-CD rips as untouched PCM and unwraps them itself.
        let sink_does_dts = sink.iter().any(|c| c == "dts");
        let mut d = Decoder::open_from(path, subtrack, None, !sink_does_dts, input)?;
        d.set_range(track.start, track.end)?;
        Ok(Stream::Pcm(d))
    }
    pub fn fmt(&self) -> &PcmFormat {
        match self {
            Stream::Pcm(d) => &d.fmt,
            Stream::Spdif(s) => &s.fmt,
        }
    }
    pub fn codec(&self) -> &str {
        match self {
            Stream::Pcm(d) => &d.codec,
            Stream::Spdif(s) => &s.codec,
        }
    }
    /// See `Decoder::spread`.
    pub fn spread(&mut self, threads: usize) {
        if let Stream::Pcm(d) = self {
            d.spread(threads);
        }
    }
    pub fn next(&mut self) -> Result<Option<Chunk>> {
        match self {
            Stream::Pcm(d) => d.next(),
            Stream::Spdif(s) => s.next(),
        }
    }
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        match self {
            Stream::Pcm(d) => d.seek(secs),
            Stream::Spdif(s) => s.seek(secs).inspect_err(|e| crate::errlog::report(&s.label, &format!("can't go to {}: {e:#}", fmt_time(secs.max(0.0))))),
        }
    }
}

/// Read a file again for entries already in a playlist: a disc image lists every version of
/// its music, not only those ISO Track Loading would add, so each entry finds its own.
#[cfg(feature = "gui")]
pub fn probe_every(path: &str) -> Result<Vec<Track>> {
    crate::isoformat::every(|| probe(path))
}

/// Read metadata and stream parameters without decoding. A disc image lists the versions
/// ISO Track Loading picks: this is for adding to a playlist (see `probe_every`).
pub fn probe(path: &str) -> Result<Vec<Track>> {
    if path.to_ascii_lowercase().ends_with(".cue") {
        return crate::cue::tracks(path);
    }
    if is_iso(path) {
        // With every version listed, what the disc says is the same each time: kept a while.
        let mut tracks = if crate::isoformat::listing_every() { crate::metabase::disc_tracks(path)? } else { probe_disc(path)? };
        // Titles and tags edited in barfoo or foobar2000 live in the XML beside the image.
        crate::metabase::overlay(path, &mut tracks);
        for t in tracks.iter_mut().filter(|t| t.bitrate == 0) {
            // Uncompressed rate, and this track's share of the image.
            t.bitrate = (t.rate as u64 * t.bits.max(1) as u64 * t.channels as u64 / 1000) as u32;
            t.size = (t.bitrate as f64 * 125.0 * t.duration) as u64;
        }
        return Ok(tracks);
    }
    let mut tracks = probe_file(path)?;
    // Tags edited in barfoo for a file it can't tag inside live in the folder's barfoo.xml.
    if crate::metabase::sidecar(path) {
        crate::metabase::overlay(path, &mut tracks);
    }
    Ok(tracks)
}

/// An audio file's details and its own tags (no barfoo.xml).
pub fn probe_file(path: &str) -> Result<Vec<Track>> {
    let size = crate::vfs::size(path);
    let mut tags: HashMap<String, String> = HashMap::new();
    let flac = if crate::flacsrc::is_flac(path) { crate::flacsrc::info(path)? } else { None };
    // FFmpeg refuses WavPack whose channels have no speakers, which barfoo plays.
    let input = if flac.is_none() { Some(open_input(path)) } else { None };
    let own = match &input {
        Some(Err(_)) if path.to_ascii_lowercase().ends_with(".wv") => crate::wavpack::Decoder::open(path)?,
        _ => None,
    };
    let (codec, rate, channels, bits, duration, bitrate) = if let Some(w) = own {
        tags = crate::tags::wavpack_items(path)?;
        let duration = w.duration().unwrap_or(0.0);
        let kbps = if duration > 0.0 { size as f64 * 8.0 / duration / 1000.0 } else { 0.0 };
        ("wavpack".to_string(), w.fmt.rate, w.fmt.channels, w.fmt.bits, duration, kbps as u32)
    } else if let Some(f) = flac {
        tags.extend(f.tags);
        let kbps = if f.duration > 0.0 { size as f64 * 8.0 / f.duration / 1000.0 } else { 0.0 };
        ("flac".to_string(), f.rate, f.channels, f.bits, f.duration, kbps as u32)
    } else {
        let (ictx, idx) = input.context("open")??;
        let st = ictx.stream(idx).unwrap();
        for (k, v) in st.metadata().iter().chain(ictx.metadata().iter()) {
            tags.insert(k.to_lowercase(), v.to_string());
        }
        let par = st.parameters();
        let (rate, channels, bits) = unsafe {
            let p = par.as_ptr();
            let raw = if (*p).bits_per_raw_sample > 0 { (*p).bits_per_raw_sample } else { (*p).bits_per_coded_sample };
            ((*p).sample_rate as u32, (*p).ch_layout.nb_channels as u16, raw.clamp(0, 64) as u8)
        };
        let duration = if ictx.duration() > 0 { ictx.duration() as f64 / ff::ffi::AV_TIME_BASE as f64 } else { 0.0 };
        (par.id().name().to_string(), rate, channels, bits, duration, (ictx.bit_rate().max(0) / 1000) as u32)
    };
    let tag = |keys: &[&str]| keys.iter().find_map(|k| tags.get(*k).cloned()).unwrap_or_default();
    Ok(vec![Track {
        id: 0,
        start: 0.0,
        end: 0.0,
        subtrack: 0,
        path: path.to_string(),
        title: tag(&["title"]),
        artist: tag(&["artist", "album_artist"]),
        album: tag(&["album"]),
        track_no: tag(&["track"]),
        year: tag(&["date", "year"]),
        disc: tag(&["disc", "discnumber"]).split('/').next().unwrap_or("").trim().to_string(),
        album_artist: tag(&["album_artist", "albumartist", "album artist"]),
        duration,
        codec,
        rate,
        bits,
        channels,
        genre: tag(&["genre"]),
        composer: tag(&["composer"]),
        comment: match tag(&["comment", "description"]) {
            c if !c.is_empty() => c,
            // An ID3v2 comment comes with its language: "comment-eng".
            _ => tags.iter().find(|(k, _)| crate::tags::field_name(k) == "comment").map(|(_, v)| v.clone()).unwrap_or_default(),
        },
        bitrate,
        size,
        track_gain: tag(&["replaygain_track_gain"]),
        track_peak: tag(&["replaygain_track_peak"]),
        album_gain: tag(&["replaygain_album_gain"]),
        album_peak: tag(&["replaygain_album_peak"]),
    }])
}

/// A disc image's tracks as the disc itself describes them (its own text, no metabase XML).
pub fn probe_disc(path: &str) -> Result<Vec<Track>> {
    if crate::bluray::is_folder_disc(path) {
        probe_bluray(path)
    } else if sacd::Image::open(path).is_ok() {
        probe_sacd(path)
    } else if crate::bluray::is_bluray(path) {
        probe_bluray(path)
    } else {
        probe_dvda(path)
    }
}

/// A Blu-ray stream's rate, channels, bits and whether it has an LFE channel, from its first
/// decoded frame at the song `subtrack` names. None when that fails.
fn stream_details(path: &str, subtrack: u32) -> Option<(u32, u16, u8, Option<bool>)> {
    // What the disc has, not what is made of it.
    let mut d = crate::config::with_atmos("", || Decoder::open_plain(path, subtrack, None, None)).ok()?;
    let f = &d.fmt;
    let out = (f.rate > 0).then(|| (f.rate, f.channels, f.bits, Some(f.chmap.contains(&3))));
    // What it met getting there isn't a problem with playback.
    d.diag = Diag::default();
    out
}

/// A Blu-ray disc's songs: each chapter of each playlist worth listing, in the audio streams
/// ISO Track Loading picks (from the lossless ones, when there are any: a TrueHD or DTS-HD
/// stream's lossy twin, or a Dolby Digital copy, is left out).
fn probe_bluray(path: &str) -> Result<Vec<Track>> {
    let disc = crate::bluray::open_disc(path)?;
    let name = if !disc.name.is_empty() {
        disc.name.clone()
    } else if crate::bluray::is_folder_disc(path) {
        // The folder's name, or the image's.
        let root = crate::bluray::root(path);
        std::path::Path::new(&root).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        std::path::Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    };
    struct Version {
        si: usize,
        codec: String,
        rate: u32,
        bits: u8,
        channels: u16,
        kbps: u32,
        format: crate::isoformat::Format,
    }
    // Each playlist worth listing, with its songs and the versions of them in its streams.
    let mut programmes: Vec<(&crate::bluray::Title, Vec<(f64, f64)>, Vec<Version>)> = Vec::new();
    for title in &disc.titles {
        let Ok(ictx) = crate::bluray::ffmpeg_input(path, title.playlist) else { continue };
        let lossless = title.audio.iter().any(|a| a.lossless());
        // The playlist's audio streams (the lossless ones, when there are any) as versions,
        // with what FFmpeg says about each.
        let mut versions = Vec::new();
        for (si, a) in title.audio.iter().enumerate() {
            if si > 39 || (lossless && !a.lossless()) {
                continue;
            }
            // FFmpeg's stream for this PID (not a TrueHD stream's AC-3 core).
            let Some(st) = ictx
                .streams()
                .filter(|s| s.id() == a.pid as i32 && s.parameters().medium() == ff::media::Type::Audio)
                .max_by_key(|s| s.parameters().id() != ff::codec::Id::AC3)
            else {
                continue;
            };
            let par = st.parameters();
            let (rate, channels, bits, bit_rate, lfe) = unsafe {
                let p = par.as_ptr();
                let raw = if (*p).bits_per_raw_sample > 0 { (*p).bits_per_raw_sample } else { (*p).bits_per_coded_sample };
                let layout = &(*p).ch_layout;
                // An LFE channel, where the layout says which channel is which.
                let lfe = if layout.order == ff::ffi::AVChannelOrder::AV_CHANNEL_ORDER_UNSPEC {
                    None
                } else {
                    Some(ff::ffi::av_channel_layout_index_from_channel(layout, ff::ffi::AVChannel::AV_CHAN_LOW_FREQUENCY) >= 0)
                };
                ((*p).sample_rate as u32, (*p).ch_layout.nb_channels as u16, raw.clamp(0, 32) as u8, (*p).bit_rate, lfe)
            };
            // FFmpeg's quick look at the start of the playlist told nothing (some discs give
            // it no readable data there): decode a frame at the first song, as playback does.
            let (rate, channels, bits, lfe) = if rate == 0 {
                stream_details(path, crate::bluray::subtrack(title.playlist, si, 1)).unwrap_or((rate, channels, bits, lfe))
            } else {
                (rate, channels, bits, lfe)
            };
            let (codec, name) = match a.coding {
                0x80 => ("pcm".to_string(), "PCM"),
                0x81 => (par.id().name().to_string(), "AC-3"),
                0x82 => (par.id().name().to_string(), "DTS"),
                0x83 => ("truehd".to_string(), "TrueHD"),
                0x84 => (par.id().name().to_string(), "E-AC-3"),
                0x85 => ("dts-hd hra".to_string(), "DTS-HD HRA"),
                0x86 => ("dts-hd ma".to_string(), "DTS-HD MA"),
                _ => (par.id().name().to_string(), ""),
            };
            let name = if name.is_empty() { codec.to_uppercase() } else { name.to_string() };
            let (main, lfe) = match lfe {
                Some(l) => (channels.saturating_sub(l as u16).min(255) as u8, l as u8),
                None => crate::isoformat::Format::layout_of(channels),
            };
            let lossy = !a.lossless();
            // Lossless streams report no rate: their uncompressed rate stands in.
            let kbps = if bit_rate > 0 { (bit_rate / 1000) as u32 } else { rate * bits.max(16) as u32 * channels as u32 / 1000 };
            let format = crate::isoformat::Format { codec: name, bits: if lossy { 0 } else { bits }, rate, main, lfe };
            versions.push(Version { si, codec, rate, bits, channels, kbps, format });
        }
        programmes.push((title, title.songs(), versions));
    }
    // Playlists listed but none could be opened: copy protection, most likely (a ripped disc
    // that was never decrypted keeps its AACS folder and key file).
    if programmes.is_empty() && !disc.titles.is_empty() && crate::bluray::read_files(path, &["AACS/Unit_Key_RO.inf".to_string()]).is_ok() {
        bail!("{}", crate::bluray::encryption(path));
    }
    let total = |songs: &[(f64, f64)]| songs.iter().map(|s| s.1).sum::<f64>();
    let mut all: Vec<(usize, usize)> = programmes.iter().enumerate().flat_map(|(p, (_, _, vs))| (0..vs.len()).map(move |v| (p, v))).collect();
    // Longest playlists first, so a tie goes to the longest.
    all.sort_by(|a, b| total(&programmes[b.0].1).total_cmp(&total(&programmes[a.0].1)).then(a.cmp(b)));
    let formats: Vec<crate::isoformat::Format> = all.iter().map(|&(p, v)| programmes[p].2[v].format.clone()).collect();
    crate::isoformat::note(&formats);
    // One choice for the whole disc: the best-ranked multichannel version and, when wanted
    // (or when there is no multichannel one), the best-ranked stereo version, each from one
    // playlist. A disc may keep each mix in a playlist of its own (a 5.1 and a 7.1 one, a
    // separate stereo mix), and the same format in more than one; of those, the longest.
    // Only main playlists count, at least half as long as the disc's longest with that
    // kind of version: a short bonus (a two-song Atmos extra, a video's soundtrack) can't
    // displace the album, and bonus playlists aren't added.
    let chosen: Vec<(usize, usize)> = if crate::isoformat::listing_every() {
        all.clone()
    } else {
        let pick = |multi: bool| {
            let longest = all.iter().filter(|&&(p, v)| programmes[p].2[v].format.multichannel() == multi).map(|&(p, _)| total(&programmes[p].1)).fold(0.0, f64::max);
            let main: Vec<usize> = (0..all.len()).filter(|&k| total(&programmes[all[k].0].1) >= longest * 0.5).collect();
            let fs: Vec<crate::isoformat::Format> = main.iter().map(|&k| formats[k].clone()).collect();
            crate::isoformat::best(&fs, multi).map(|i| all[main[i]])
        };
        let multi = pick(true);
        let stereo = if crate::isoformat::wants_stereo(multi.is_some()) { pick(false) } else { None };
        multi.into_iter().chain(stereo).collect()
    };
    let mut out = Vec::new();
    for (p, vi) in chosen {
        let (title, songs, versions) = &programmes[p];
        let v = &versions[vi];
        for (ci, (_, len)) in songs.iter().enumerate() {
            out.push(Track {
                subtrack: crate::bluray::subtrack(title.playlist, v.si, ci + 1),
                path: path.to_string(),
                title: format!("Track {}", ci + 1),
                album: name.clone(),
                track_no: (ci + 1).to_string(),
                duration: *len,
                codec: v.codec.clone(),
                rate: v.rate,
                bits: v.bits,
                channels: v.channels,
                bitrate: v.kbps,
                size: (v.kbps as f64 * 125.0 * len) as u64,
                ..Default::default()
            });
        }
    }
    if out.is_empty() {
        bail!("no music found on {path}");
    }
    Ok(out)
}

fn probe_sacd(path: &str) -> Result<Vec<Track>> {
    let disc = sacd::open_disc(path)?;
    // The areas as versions of the album, listed by ISO Track Loading's choices.
    let areas: Vec<(&sacd::Area, u32)> = [(disc.multi.as_ref(), 1000), (disc.stereo.as_ref(), 0)].into_iter().filter_map(|(a, b)| a.map(|a| (a, b))).collect();
    let formats: Vec<crate::isoformat::Format> = areas.iter().map(|(a, _)| sacd_format(a)).collect();
    crate::isoformat::note(&formats);
    let mut out = Vec::new();
    for i in crate::isoformat::choose(&formats) {
        let (area, base) = areas[i];
        out.extend(sacd_tracks(path, &disc, area, base));
    }
    Ok(out)
}

/// An SACD area's format: DST (compressed) or DSD, 1 bit, its DSD rate, its layout.
fn sacd_format(area: &sacd::Area) -> crate::isoformat::Format {
    let (main, lfe) = crate::isoformat::Format::layout_of(area.channels);
    crate::isoformat::Format { codec: if area.dst { "DST" } else { "DSD" }.to_string(), bits: 1, rate: area.dsd_rate, main, lfe }
}

fn sacd_tracks(path: &str, disc: &sacd::Disc, area: &sacd::Area, base: u32) -> Vec<Track> {
    area
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| Track {
            id: 0,
            start: 0.0,
            end: 0.0,
            subtrack: base + i as u32 + 1,
            path: path.to_string(),
            title: if t.title.is_empty() { format!("Track {}", i + 1) } else { t.title.clone() },
            artist: if t.performer.is_empty() { disc.artist.clone() } else { t.performer.clone() },
            album: disc.album.clone(),
            track_no: (i + 1).to_string(),
            year: disc.year.clone(),
            disc: String::new(),
            album_artist: disc.artist.clone(),
            duration: t.frames as f64 / sacd::FRAMES_PER_SEC as f64,
            codec: if area.dst { "dst" } else { "dsd" }.to_string(),
            rate: area.dsd_rate,
            bits: 1,
            channels: area.channels,
            ..Default::default()
        })
        .collect()
}

fn probe_dvda(path: &str) -> Result<Vec<Track>> {
    let titles = dvda::open_disc(path)?;
    // One choice for the whole disc: the best-ranked multichannel format and, when wanted (or
    // when there is no multichannel title), the best-ranked stereo one, among the main titles
    // (at least half as long as the longest of that kind, so a one-song bonus can't win and
    // isn't added). Every main title in a chosen format is listed: an album may be split
    // across titles.
    let formats: Vec<crate::isoformat::Format> = titles.iter().map(|t| t.format()).collect();
    crate::isoformat::note(&formats);
    let chosen: Vec<&dvda::Title> = if crate::isoformat::listing_every() {
        titles.iter().collect()
    } else {
        let pick = |multi: bool| -> Vec<usize> {
            let longest = titles.iter().zip(&formats).filter(|(_, f)| f.multichannel() == multi).map(|(t, _)| t.duration()).fold(0.0, f64::max);
            let main: Vec<usize> = (0..titles.len()).filter(|&i| formats[i].multichannel() == multi && titles[i].duration() >= longest * 0.5).collect();
            let fs: Vec<crate::isoformat::Format> = main.iter().map(|&i| formats[i].clone()).collect();
            let Some(b) = crate::isoformat::best(&fs, multi) else { return Vec::new() };
            // The format's main titles, but a title whose songs are as long as one already
            // taken is the same music stored twice.
            let lengths = |t: &dvda::Title| t.tracks.iter().map(|x| x.pts_len as f64 / 90000.0).collect::<Vec<f64>>();
            let mut out: Vec<usize> = Vec::new();
            for i in main.into_iter().filter(|&i| formats[i] == fs[b]) {
                let mine = lengths(&titles[i]);
                let copy = out.iter().any(|&k| {
                    let theirs = lengths(&titles[k]);
                    theirs.len() == mine.len() && theirs.iter().zip(&mine).all(|(a, b)| (a - b).abs() < 1.0)
                });
                if !copy {
                    out.push(i);
                }
            }
            out
        };
        let multi = pick(true);
        let stereo = if crate::isoformat::wants_stereo(!multi.is_empty()) { pick(false) } else { Vec::new() };
        let mut keep: Vec<usize> = multi.into_iter().chain(stereo).collect();
        keep.sort();
        keep.into_iter().map(|i| &titles[i]).collect()
    };
    let album = std::path::Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let many = chosen.len() > 1;
    let mut out = Vec::new();
    for t in chosen {
        for (i, tr) in t.tracks.iter().enumerate() {
            let n = out.len() + 1;
            out.push(Track {
                id: 0,
                start: 0.0,
                end: 0.0,
                subtrack: t.titleset * 10000 + t.title * 100 + i as u32 + 1,
                path: path.to_string(),
                title: if many { format!("Title {}.{} Track {}", t.titleset, t.title, i + 1) } else { format!("Track {}", i + 1) },
                artist: String::new(),
                album: album.clone(),
                track_no: n.to_string(),
                year: String::new(),
                disc: String::new(),
                album_artist: String::new(),
                duration: tr.pts_len as f64 / 90000.0,
                codec: if t.mlp { "mlp" } else { "pcm" }.to_string(),
                rate: t.rate,
                bits: t.bits,
                channels: t.channels(),
                ..Default::default()
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod problem_cases {
    /// Plays cases through `Stream` (as the engine does) and prints the problems reported.
    /// BARFOO_CASES="path|subtrack|seconds into the track|passthrough codecs;..."
    /// cargo test problem_cases -- --ignored --nocapture
    #[test]
    #[ignore]
    fn report_problems() {
        super::init();
        // Cases from BARFOO_CASES, or one per line in BARFOO_CASES_FILE; BARFOO_CASE_SECS plays
        // only that many seconds of each.
        let cases = match std::env::var("BARFOO_CASES_FILE") {
            Ok(f) => std::fs::read_to_string(f).unwrap().lines().map(str::to_string).collect::<Vec<_>>(),
            Err(_) => std::env::var("BARFOO_CASES").unwrap().split(';').map(str::to_string).collect(),
        };
        let secs: Option<f64> = std::env::var("BARFOO_CASE_SECS").ok().and_then(|s| s.parse().ok());
        let mut listings: std::collections::HashMap<String, Vec<super::Track>> = Default::default();
        for case in cases.iter().filter(|c| !c.trim().is_empty()) {
            let f: Vec<&str> = case.split('|').collect();
            // The tracks as barfoo lists them (a cue sheet's point into its audio file).
            let listed = listings.entry(f[0].to_string()).or_insert_with(|| super::probe(f[0]).unwrap_or_default()).clone();
            let tracks: Vec<super::Track> = if f[1] == "all" {
                listed.clone()
            } else {
                let sub: u32 = f[1].parse().unwrap();
                vec![listed.iter().find(|t| t.subtrack == sub).cloned().unwrap_or(super::Track { path: f[0].to_string(), subtrack: sub, ..Default::default() })]
            };
            for track in tracks {
            let mut at: f64 = f[2].parse().unwrap();
            if at < 0.0 {
                // Seconds before the end of the track.
                at = (track.duration + at).max(0.0);
            }
            let sink: Vec<String> = f[3].split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
            let name = std::path::Path::new(&track.path).file_name().unwrap().to_string_lossy().into_owned();
            let mut frames = 0usize;
            let r = (|| -> anyhow::Result<()> {
                let mut s = super::Stream::open(&track, &sink)?;
                if at > 0.0 {
                    s.seek(at)?;
                }
                let ch = s.fmt().channels.max(1) as usize;
                let limit = secs.map(|x| (x * s.fmt().rate as f64) as usize).unwrap_or(usize::MAX);
                while frames < limit {
                    let Some(c) = s.next()? else { break };
                    frames += c.data.len() / ch;
                }
                Ok(())
            })();
            println!("== {name} #{} track {} {} from {at}s {}: {} frames{}", track.subtrack, track.track_no, track.codec, if sink.is_empty() { "decoded" } else { "passthrough" }, frames,
                r.err().map(|e| format!(", error: {e:#}")).unwrap_or_default());
            for p in crate::errlog::take_new() {
                println!("     REPORTED [{}] {}", p.source.rsplit(" · ").next().unwrap_or(""), p.what);
            }
            }
        }
    }
}

#[cfg(test)]
mod bd_titles {
    /// Each playlist barfoo lists on a Blu-ray, with its length, songs and audio streams:
    /// BARFOO_DISC=<iso or index.bdmv> cargo test bd_titles -- --ignored --nocapture
    #[test]
    #[ignore]
    fn show() {
        super::init();
        let path = std::env::var("BARFOO_DISC").unwrap();
        for t in crate::bluray::open_disc(&path).unwrap().titles {
            let codings: Vec<String> = t.audio.iter().map(|a| format!("{:#x}", a.coding)).collect();
            let clips: Vec<&str> = t.clips.iter().map(|c| c.id.as_str()).collect();
            println!("playlist {:05}: {:.1}s, {} songs, clips {:?}, audio {:?}", t.playlist, t.duration, t.songs().len(), clips, codings);
        }
        for tr in crate::isoformat::every(|| super::probe_disc(&path)).unwrap().iter().filter(|t| t.track_no == "1") {
            let (pl, si, _) = crate::bluray::locate(tr.subtrack);
            println!("  version: playlist {pl:05} stream {si}: {} {}bit {}Hz {}ch", tr.codec, tr.bits, tr.rate, tr.channels);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read to the end of a track that is resampled (96 kHz read at 48 kHz at most), then seek
    /// back into it: the resampler starts afresh with nothing left of the last frame.
    #[test]
    fn seek_after_the_end_of_a_resampled_track() {
        let dir = std::env::temp_dir().join(format!("barfoo-decode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("hi.wav");
        let (rate, frames) = (96_000u32, 2 * 96_000u32);
        let mut w = b"RIFF".to_vec();
        w.extend((36 + frames * 4).to_le_bytes());
        w.extend(b"WAVEfmt ");
        for v in [16u32, 1 | 2 << 16, rate, rate * 4, 4 | 16 << 16] {
            w.extend(v.to_le_bytes());
        }
        w.extend(b"data");
        w.extend((frames * 4).to_le_bytes());
        for i in 0..frames {
            let v = ((i % 200) as i16 - 100) * 100;
            w.extend(v.to_le_bytes());
            w.extend(v.to_le_bytes());
        }
        std::fs::write(&p, w).unwrap();
        let mut d = Decoder::open_limited(&p.to_string_lossy(), 0, Some(48_000)).unwrap();
        assert_eq!(d.fmt.rate, 48_000);
        while d.next().unwrap().is_some() {}
        d.seek(1.0).unwrap();
        let c = d.next().unwrap().expect("audio after the seek");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!((c.pos - 1.0).abs() < 0.1, "position after the seek: {}", c.pos);
    }

    /// A decoder that fails every time it is asked ends the track with an error instead of being
    /// asked for ever. The one here was never opened, which FFmpeg answers with EINVAL each time.
    #[test]
    fn a_decoder_that_keeps_failing_ends_the_track() {
        init();
        let dir = std::env::temp_dir().join(format!("barfoo-decode-failing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("mono.wav");
        // Half a second of 16-bit mono at 44.1 kHz.
        let (rate, frames) = (44_100u32, 22_050u32);
        let mut w = b"RIFF".to_vec();
        w.extend((36 + frames * 2).to_le_bytes());
        w.extend(b"WAVEfmt ");
        for v in [16u32, 1 | 1 << 16, rate, rate * 2, 2 | 16 << 16] {
            w.extend(v.to_le_bytes());
        }
        w.extend(b"data");
        w.extend((frames * 2).to_le_bytes());
        for i in 0..frames {
            w.extend((((i % 200) as i16 - 100) * 100).to_le_bytes());
        }
        std::fs::write(&p, w).unwrap();
        let path = p.to_string_lossy().into_owned();
        // Decoded on a thread of its own, so that a decoder asked for ever fails the test
        // instead of hanging it.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut d = Decoder::open(&path, 0).unwrap();
            let codec = ff::decoder::find(ff::codec::Id::PCM_S16LE).unwrap();
            d.dec = Some(ff::decoder::Audio(ff::decoder::Opened(ff::codec::context::Context::new_with_codec(codec).decoder())));
            d.pending.clear();
            let r = d.next().map(|c| c.is_some()).map_err(|e| format!("{e:#}"));
            let _ = tx.send((r, d.diag.bad));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(20));
        std::fs::remove_dir_all(&dir).unwrap();
        let (r, bad) = got.expect("the failing decoder was still being asked after 20 s");
        let e = r.expect_err("the track ends with an error");
        assert!(e.contains("times in a row"), "{e}");
        // Said once, as the reason decoding stopped, and not also as damage passed over.
        assert_eq!(bad, 0);
    }

    /// A 16-bit WAV of `samples` in the temporary folder.
    fn wav(name: &str, rate: u32, channels: u32, samples: &[i16]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("barfoo-{name}-{}.wav", std::process::id()));
        let size = samples.len() as u32 * 2;
        let mut w = b"RIFF".to_vec();
        w.extend((36 + size).to_le_bytes());
        w.extend(b"WAVEfmt ");
        for v in [16u32, 1 | channels << 16, rate, rate * channels * 2, channels * 2 | 16 << 16] {
            w.extend(v.to_le_bytes());
        }
        w.extend(b"data");
        w.extend(size.to_le_bytes());
        samples.iter().for_each(|v| w.extend(v.to_le_bytes()));
        std::fs::write(&p, w).unwrap();
        p
    }

    #[test]
    fn audio_searched_for_dts_is_all_delivered() {
        // CD audio that opens with silence is read on into, to see whether it is really DTS:
        // music soon after, silence past the end of the search, and nothing but silence.
        for (n, silent, total) in [(0, 30_000usize, 80_000usize), (1, 600_000, 700_000), (2, 20_000, 20_000)] {
            let samples: Vec<i16> = (0..total * 2).map(|i| if i < silent * 2 { 0 } else { (i % 251) as i16 * 50 + 1 }).collect();
            let p = wav(&format!("silence{n}"), 44_100, 2, &samples);
            let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
            let (mut got, mut at) = (Vec::new(), 0.0);
            while let Some(c) = d.next().unwrap() {
                assert!((c.pos - at).abs() < 1e-6, "a chunk at {} where {at} was next", c.pos);
                at += c.data.len() as f64 / 2.0 / 44_100.0;
                got.extend(c.data.iter().map(|v| (v >> 16) as i16));
            }
            d.seek(0.1).unwrap();
            let c = d.next().unwrap().unwrap();
            let _ = std::fs::remove_file(&p);
            assert!(got == samples, "case {n}: {} samples of {}", got.len(), samples.len());
            assert!(c.pos >= 0.0 && c.pos <= 0.11, "a seek leaves nothing of what was held: {}", c.pos);
        }
    }

    #[test]
    fn a_limited_format_is_what_the_decoder_gives() {
        for rate in [44_100, 96_000, 192_000] {
            let p = wav(&format!("limited{rate}"), rate, 2, &vec![100; rate as usize]);
            let path = p.to_string_lossy();
            let source = Decoder::open(&path, 0).unwrap().fmt.clone();
            for max in [48_000, 96_000] {
                assert_eq!(source.limited(max), Decoder::open_limited(&path, 0, Some(max)).unwrap().fmt, "{rate} under {max}");
            }
            let _ = std::fs::remove_file(&p);
        }
    }

    /// Noise-like 16-bit audio as a FLAC file, by barfoo's own encoder.
    fn flac(name: &str, rate: u32, channels: usize, frames: usize) -> (std::path::PathBuf, Vec<i32>) {
        let mut x = 0x1234_5678u32;
        let samples: Vec<i32> = (0..frames * channels)
            .map(|i| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((((i / channels) % 300) as i32 - 150) * 80 + (x >> 24) as i32) << 16
            })
            .collect();
        let p = std::env::temp_dir().join(format!("barfoo-{name}-{}.flac", std::process::id()));
        let config = crate::flac::encoder::Config::new(rate, channels as u32, 16);
        let mut e = crate::flac::encoder::Encoder::new_seekable(std::fs::File::create(&p).unwrap(), config).unwrap();
        e.write_interleaved_left_justified(&samples).unwrap();
        e.finish().unwrap();
        (p, samples)
    }

    fn rest(d: &mut Decoder) -> Vec<i32> {
        let mut out = Vec::new();
        while let Some(c) = d.next().unwrap() {
            out.extend(c.data);
        }
        out
    }

    #[test]
    fn flac_is_decoded_by_barfoo_and_sought_exactly() {
        let (p, samples) = flac("own", 44_100, 2, 100_000);
        let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
        assert!(d.dec.is_none(), "FFmpeg has no part in it");
        assert_eq!((d.codec.as_str(), d.fmt.bits, d.fmt.chmap.as_slice()), ("flac", 16, &[0, 1][..]));
        assert!(rest(&mut d) == samples);
        for at in [50_001usize, 3, 99_999] {
            d.seek(at as f64 / 44_100.0).unwrap();
            assert!(rest(&mut d) == samples[at * 2..], "from {at}");
        }
        // Past the end is the end, and there is a way back.
        d.seek(60.0).unwrap();
        assert!(d.next().unwrap().is_none());
        d.seek(0.0).unwrap();
        assert!(rest(&mut d) == samples);
        // Two cue-sheet tracks share the file with nothing lost or repeated between them.
        let mut both = Vec::new();
        for (from, to) in [(0.0, 1.0001), (1.0001, 100_000.0 / 44_100.0)] {
            let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
            d.set_range(from, to).unwrap();
            both.extend(rest(&mut d));
        }
        let _ = std::fs::remove_file(&p);
        assert!(both == samples);
    }

    /// The first stream of a file, in a transport stream as Blu-rays have it or another container.
    fn in_container(from: &std::path::Path, to: &std::path::Path, container: &str) {
        let mut ictx = ff::format::input(from).unwrap();
        let mut octx = ff::format::output_as(to, container).unwrap();
        let mut ost = octx.add_stream(ff::encoder::find(ff::codec::Id::None)).unwrap();
        ost.set_parameters(ictx.stream(0).unwrap().parameters());
        unsafe { (*ost.parameters().as_mut_ptr()).codec_tag = 0 };
        octx.write_header().unwrap();
        let (tb, out) = (ictx.stream(0).unwrap().time_base(), octx.stream(0).unwrap().time_base());
        let mut pkt = ff::Packet::empty();
        while pkt.read(&mut ictx).is_ok() {
            pkt.rescale_ts(tb, out);
            pkt.set_position(-1);
            pkt.write_interleaved(&mut octx).unwrap();
        }
        octx.write_trailer().unwrap();
    }

    /// A `.mlp` or `.thd` file, whole and from anywhere in it, and TrueHD in a transport stream;
    /// with a damaged unit it keeps its length.
    #[test]
    fn mlp_is_decoded_by_barfoo_and_sought_exactly() {
        use crate::mlp::tests::{random_stream, Kind, Plan, Rng, MLP};
        ff::init().unwrap();
        // 7.1 in three substreams, and with objects in a fourth.
        let truehd = |substreams| Kind { truehd: true, six: 0xf, eight: 0x4f, substreams, ..MLP };
        for (rate_code, kind) in [(8, MLP), (1, MLP), (0, truehd(3)), (1, truehd(4))] {
            let (name, channels) = if kind.truehd { ("truehd", 8) } else { ("mlp", 6) };
            let rate = [48_000.0, 96_000.0][rate_code as usize & 1] * if rate_code & 8 != 0 { 0.91875 } else { 1.0 };
            let units = random_stream(&mut Rng(4711), Plan { rate_code, assignment: 12, units: 4000, spare: 0, loud: false, kind });
            let mut samples = Vec::new();
            let mut decoder = crate::mlp::Decoder::new();
            for u in &units {
                decoder.decode(u, &mut samples).unwrap();
            }
            let p = std::env::temp_dir().join(format!("barfoo-{name}-{rate_code}-{}.{}", std::process::id(), if kind.truehd { "thd" } else { "mlp" }));
            std::fs::write(&p, units.concat()).unwrap();
            let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
            assert!(d.dec.is_none(), "FFmpeg has no part in it");
            assert_eq!((d.codec.as_str(), d.fmt.rate, d.fmt.channels, d.fmt.bits), (name, rate as u32, channels, 24));
            assert!(rest(&mut d) == samples);
            let channels = channels as usize;
            let frames = samples.len() / channels;
            for at in [frames / 2 + 1, 3, frames - 5, 0] {
                d.seek(at as f64 / rate).unwrap();
                assert!(rest(&mut d) == samples[at * channels..], "{name} from {at}");
            }
            if kind.truehd {
                let ts = p.with_extension("m2ts");
                in_container(&p, &ts, "mpegts");
                let mut d = Decoder::open(&ts.to_string_lossy(), 0).unwrap();
                assert!(rest(&mut d) == samples);
                for at in (1..12).map(|n| n * frames / 13 + n).chain([0]) {
                    d.seek(at as f64 / rate).unwrap();
                    assert!(rest(&mut d) == samples[at * channels..], "transport stream from {at}");
                }
                let _ = std::fs::remove_file(&ts);
            }
            let mut units = units;
            // One byte near the middle of a unit: silence until the next sync point.
            let hit = units[1000].len() / 2;
            units[1000][hit] ^= 0x55;
            std::fs::write(&p, units.concat()).unwrap();
            let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
            let got = rest(&mut d);
            let _ = std::fs::remove_file(&p);
            assert_eq!(got.len(), samples.len());
            let unit = samples.len() / 4000;
            assert!(got[..1000 * unit] == samples[..1000 * unit] && got[1020 * unit..] == samples[1020 * unit..]);
        }
    }

    /// Atmos through the whole decoder: rendered when it is asked for, as long as the ordinary channels
    /// and sought as exactly; not for a stream without objects.
    #[test]
    fn atmos_is_rendered_when_wanted() {
        use crate::mlp::tests::*;
        ff::init().unwrap();
        for (name, rate_code) in [("7.1.4", 0), ("headphones", 1), ("2.0", 0)] {
            let kind = Kind::atmos(&mut Rng(rate_code as u64 + 7));
            let units = random_stream(&mut Rng(99), Plan { rate_code, assignment: 0, units: 3000, spare: 0, loud: false, kind });
            let p = std::env::temp_dir().join(format!("barfoo-atmos-{name}-{}.thd", std::process::id()));
            std::fs::write(&p, units.concat()).unwrap();
            let path = p.to_string_lossy();
            let plain = crate::config::with_atmos("", || Decoder::open(&path, 0)).unwrap().fmt.clone();
            crate::config::with_atmos(name, || {
                let mut d = Decoder::open(&path, 0).unwrap();
                let channels = if name == "7.1.4" { 12 } else { 2 };
                assert_eq!((d.fmt.channels, d.fmt.bits, d.fmt.chmap.len(), d.fmt.rate), (channels, 24, channels as usize, plain.rate));
                let (channels, frames) = (channels as usize, 3000 * 40 << rate_code);
                let all = rest(&mut d);
                assert_eq!(all.len(), frames * channels);
                assert!(all.iter().any(|v| *v != 0) && all.iter().all(|v| v & 0xff == 0));
                for at in [frames / 2 + 1, 3, frames - 5, 0] {
                    d.seek(at as f64 / d.fmt.rate as f64).unwrap();
                    let got = rest(&mut d);
                    assert_eq!(got.len(), (frames - at) * channels, "{name} from {at}");
                    assert!(at > 0 || got == all);
                }
            });
            std::fs::write(&p, random_stream(&mut Rng(3), Plan { rate_code, assignment: 0, units: 200, spare: 0, loud: false, kind: Kind { objects: 0, substreams: 3, ..kind } }).concat()).unwrap();
            let [a, b] = ["", name].map(|n| crate::config::with_atmos(n, || rest(&mut Decoder::open(&path, 0).unwrap())));
            assert!(a == b && !a.is_empty());
            let _ = std::fs::remove_file(&p);
        }
    }

    /// DTS-HD Master Audio by itself, in Matroska and in a transport stream: whole, from anywhere
    /// in it, and with a damaged packet.
    #[test]
    fn dts_is_decoded_by_barfoo_and_sought_exactly() {
        ff::init().unwrap();
        const PACKETS: usize = 400;
        std::thread::scope(|s| {
            for seed in 1..=4 {
                s.spawn(move || {
                    let mut packets = crate::dts::tests::for_a_file(seed, PACKETS);
                    let mut decoder = crate::dts::Decoder::new();
                    let mut samples = Vec::new();
                    for p in &packets {
                        decoder.decode(p, &mut samples).unwrap();
                    }
                    let format = decoder.format().unwrap().clone();
                    let (rate, channels) = (format.rate as f64, format.channels());
                    let frames = samples.len() / channels;
                    let p = std::env::temp_dir().join(format!("barfoo-dts-{seed}-{}.dts", std::process::id()));
                    std::fs::write(&p, packets.concat()).unwrap();
                    for (extension, container) in [("dts", ""), ("mka", "matroska"), ("m2ts", "mpegts")] {
                        let file = p.with_extension(extension);
                        if !container.is_empty() {
                            in_container(&p, &file, container);
                        }
                        let mut d = Decoder::open(&file.to_string_lossy(), 0).unwrap();
                        assert!(d.dec.is_none(), "FFmpeg has no part in it");
                        assert_eq!((d.codec.as_str(), d.fmt.rate, &d.fmt.chmap), ("dts", format.rate, &format.chmap()));
                        assert!(rest(&mut d) == samples, "{seed}, {extension}");
                        for at in [frames / 2 + 1, 3, frames - 5, 0].into_iter().chain((1..8).map(|n| n * frames / 9 + n)) {
                            d.seek(at as f64 / rate).unwrap();
                            assert!(rest(&mut d) == samples[at * channels..], "{seed}, {extension} from {at}");
                        }
                        if !container.is_empty() {
                            let _ = std::fs::remove_file(&file);
                        }
                    }
                    let hit = packets[200].len() / 2;
                    packets[200][hit] ^= 0x55;
                    std::fs::write(&p, packets.concat()).unwrap();
                    let got = rest(&mut Decoder::open(&p.to_string_lossy(), 0).unwrap());
                    let _ = std::fs::remove_file(&p);
                    assert_eq!(got.len(), samples.len());
                    let unit = samples.len() / PACKETS;
                    assert!(got[..199 * unit] == samples[..199 * unit] && got[210 * unit..] == samples[210 * unit..], "{seed}, damaged");
                });
            }
        });
    }

    /// A lossless stream with something barfoo doesn't decode is FFmpeg's, from its beginning.
    #[test]
    fn dts_of_other_kinds_is_left_to_ffmpeg() {
        ff::init().unwrap();
        let packets = crate::dts::tests::for_a_file(5, 50);
        let p = std::env::temp_dir().join(format!("barfoo-dts-other-{}.dts", std::process::id()));
        std::fs::write(&p, packets.concat()).unwrap();
        let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
        let _ = std::fs::remove_file(&p);
        assert!(d.dec.is_some());
        assert_eq!(rest(&mut d).len(), 50 * 512 * d.fmt.channels as usize);
    }

    /// A stream cut from a longer one keeps that one's frame numbers. It starts at 0 all the
    /// same and seeks to the sample, without a header and behind one that gives no length.
    #[test]
    fn a_cut_flac_starts_at_nought_and_seeks() {
        let (p, samples) = flac("cut", 44_100, 2, 100_000);
        let whole = std::fs::read(&p).unwrap();
        let audio = crate::flac::metadata_edit::Metadata::read(&mut std::io::Cursor::new(&whole)).unwrap().audio_offset() as usize;
        // Frame 5, by its header: the sync code, two bytes of format, the number.
        let start = &whole[audio..audio + 4];
        let at = audio + whole[audio..].windows(5).position(|w| w[..4] == *start && w[4] == 5).unwrap();
        let rest_of = &samples[5 * 4096 * 2..];
        let mut header = whole[..42].to_vec();
        header[4] = 0x80;
        // The low 36 bits of these are the length; then comes the MD5.
        header[21] &= 0xf0;
        header[22..42].fill(0);
        for head in [&[][..], &header] {
            std::fs::write(&p, [head, &whole[at..]].concat()).unwrap();
            let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
            let first = d.next().unwrap().unwrap();
            assert_eq!(first.pos, 0.0);
            assert!(first.data == rest_of[..first.data.len()]);
            let n = rest_of.len() / 2;
            for to in [n - 1, 0, n / 2, 3, n - 5000, 4096] {
                d.seek(to as f64 / 44_100.0).unwrap();
                assert!(rest(&mut d) == rest_of[to * 2..], "from {to} of {n}, header of {}", head.len());
            }
        }
        let _ = std::fs::remove_file(&p);
    }
}
