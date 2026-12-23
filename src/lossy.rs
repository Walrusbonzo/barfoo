//! MP3 and AAC encoding through the FFmpeg libraries barfoo links against: LAME as FFmpeg's
//! `libmp3lame` encoder, and FFmpeg's own AAC encoder. A file gets FFmpeg's muxer (ID3v2 and
//! the Xing/LAME header for MP3, an M4A container for AAC); a stream gets the encoder's frames
//! as they come.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use anyhow::{bail, Context, Result};
use ffmpeg_next::ffi;
use std::ffi::CString;
use std::io::Write;
use std::path::Path;
use std::ptr::{null, null_mut};

/// What to encode as.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Spec {
    /// LAME at a constant bitrate, in kbps.
    Mp3Cbr(u32),
    /// LAME's VBR, `-V` 0 (best) to 9.
    Mp3Vbr(u32),
    /// FFmpeg's AAC encoder at a bitrate for the whole stream, in kbps.
    Aac(u32),
}

impl Spec {
    fn encoder(self) -> &'static std::ffi::CStr {
        match self {
            Spec::Mp3Cbr(_) | Spec::Mp3Vbr(_) => c"libmp3lame",
            Spec::Aac(_) => c"aac",
        }
    }

    fn muxer(self) -> &'static std::ffi::CStr {
        match self {
            Spec::Mp3Cbr(_) | Spec::Mp3Vbr(_) => c"mp3",
            Spec::Aac(_) => c"ipod",
        }
    }

    /// The sample rates the format has.
    pub fn rates(self) -> &'static [u32] {
        match self {
            Spec::Mp3Cbr(_) | Spec::Mp3Vbr(_) => &[8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000],
            Spec::Aac(_) => &[7350, 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000],
        }
    }
}

fn check(code: i32, what: &str) -> Result<i32> {
    if code < 0 {
        bail!("{what}: {}", ffmpeg_next::Error::from(code));
    }
    Ok(code)
}

/// A channel layout that frees itself.
struct Layout(ffi::AVChannelLayout);

impl Layout {
    /// The channels of a WAV channel mask, or FFmpeg's usual layout for the count when the
    /// mask is 0 or doesn't have that many.
    fn new(channels: usize, mask: u32) -> Self {
        unsafe {
            let mut l: ffi::AVChannelLayout = std::mem::zeroed();
            if mask.count_ones() as usize != channels || ffi::av_channel_layout_from_mask(&mut l, mask as u64) < 0 {
                ffi::av_channel_layout_default(&mut l, channels as i32);
            }
            Layout(l)
        }
    }
}

impl Drop for Layout {
    fn drop(&mut self) {
        unsafe { ffi::av_channel_layout_uninit(&mut self.0) }
    }
}

/// An encoder taking interleaved samples left-justified in i32, as the converter's pump gives them.
pub struct Encoder<'a> {
    ctx: *mut ffi::AVCodecContext,
    swr: *mut ffi::SwrContext,
    frame: *mut ffi::AVFrame,
    pkt: *mut ffi::AVPacket,
    /// The file being written, when there is one.
    oc: *mut ffi::AVFormatContext,
    /// Where the frames go otherwise.
    out: Option<&'a mut dyn Write>,
    channels: usize,
    /// Frames per encoder frame.
    size: usize,
    /// Samples waiting for a whole frame.
    pending: Vec<i32>,
    /// Frames given to the encoder so far.
    sent: i64,
}

impl Encoder<'static> {
    /// Encode into the file `path` with FFmpeg's muxer for the format, with `tags` (FFmpeg's
    /// names, as `tags::ffmpeg_pairs` gives them).
    pub fn to_file(spec: Spec, channels: usize, mask: u32, rate: u32, tags: &[(String, String)], path: &Path) -> Result<Self> {
        let name = CString::new(path.to_string_lossy().as_bytes()).context("the file's name")?;
        unsafe {
            let mut oc = null_mut();
            check(ffi::avformat_alloc_output_context2(&mut oc, null(), spec.muxer().as_ptr(), name.as_ptr()), "FFmpeg can't write this format")?;
            // From here `e` owns everything: an early return frees it.
            let mut e = Encoder::empty(oc, None, channels);
            let global = (*(*oc).oformat).flags & ffi::AVFMT_GLOBALHEADER != 0;
            e.open(spec, mask, rate, global)?;
            let st = ffi::avformat_new_stream(oc, null());
            if st.is_null() {
                bail!("FFmpeg: out of memory");
            }
            check(ffi::avcodec_parameters_from_context((*st).codecpar, e.ctx), "set up the file")?;
            (*st).time_base = (*e.ctx).time_base;
            for (k, v) in tags.iter().filter(|(_, v)| !v.is_empty()) {
                if let (Ok(k), Ok(v)) = (CString::new(k.as_str()), CString::new(v.as_str())) {
                    ffi::av_dict_set(&mut (*oc).metadata, k.as_ptr(), v.as_ptr(), 0);
                }
            }
            check(ffi::avio_open(&mut (*oc).pb, name.as_ptr(), ffi::AVIO_FLAG_WRITE), &format!("create {}", path.display()))?;
            let mut options = null_mut();
            if spec.muxer() == c"mp3" {
                let version = CString::new(crate::tags::MP3_ID3V2).unwrap();
                ffi::av_dict_set(&mut options, c"id3v2_version".as_ptr(), version.as_ptr(), 0);
            }
            let wrote = ffi::avformat_write_header(oc, &mut options);
            ffi::av_dict_free(&mut options);
            check(wrote, "write the file's header")?;
            Ok(e)
        }
    }
}

impl<'a> Encoder<'a> {
    /// Encode into `out` as the bare stream of frames, each written when it is made.
    pub fn to_stream(spec: Spec, channels: usize, mask: u32, rate: u32, out: &'a mut dyn Write) -> Result<Self> {
        let mut e = Encoder::empty(null_mut(), Some(out), channels);
        unsafe { e.open(spec, mask, rate, false)? };
        Ok(e)
    }

    fn empty(oc: *mut ffi::AVFormatContext, out: Option<&'a mut dyn Write>, channels: usize) -> Self {
        Encoder { ctx: null_mut(), swr: null_mut(), frame: null_mut(), pkt: null_mut(), oc, out, channels, size: 0, pending: Vec::new(), sent: 0 }
    }

    /// Open the encoder and what turns the pump's samples into its frames.
    unsafe fn open(&mut self, spec: Spec, mask: u32, rate: u32, global_header: bool) -> Result<()> {
        let codec = ffi::avcodec_find_encoder_by_name(spec.encoder().as_ptr());
        if codec.is_null() {
            bail!("the FFmpeg installed here has no {} encoder", spec.encoder().to_string_lossy());
        }
        let given = Layout::new(self.channels, mask);
        let usual = Layout::new(self.channels, 0);
        // The channels as they are; an encoder that hasn't that layout gets FFmpeg's usual one
        // for the count, and the audio is remixed to it.
        let mut failure = 0;
        for layout in [&given, &usual] {
            let ctx = ffi::avcodec_alloc_context3(codec);
            if ctx.is_null() {
                bail!("FFmpeg: out of memory");
            }
            (*ctx).sample_rate = rate as i32;
            (*ctx).time_base = ffi::AVRational { num: 1, den: rate as i32 };
            ffi::av_channel_layout_copy(&mut (*ctx).ch_layout, &layout.0);
            match spec {
                Spec::Mp3Cbr(kbps) => {
                    (*ctx).sample_fmt = ffi::AVSampleFormat::AV_SAMPLE_FMT_S32P;
                    (*ctx).bit_rate = kbps as i64 * 1000;
                }
                Spec::Mp3Vbr(v) => {
                    (*ctx).sample_fmt = ffi::AVSampleFormat::AV_SAMPLE_FMT_S32P;
                    (*ctx).flags |= ffi::AV_CODEC_FLAG_QSCALE as i32;
                    (*ctx).global_quality = v as i32 * ffi::FF_QP2LAMBDA as i32;
                }
                Spec::Aac(kbps) => {
                    (*ctx).sample_fmt = ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
                    (*ctx).bit_rate = kbps as i64 * 1000;
                }
            }
            if global_header {
                (*ctx).flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            }
            failure = ffi::avcodec_open2(ctx, codec, null_mut());
            if failure >= 0 {
                self.ctx = ctx;
                break;
            }
            let mut ctx = ctx;
            ffi::avcodec_free_context(&mut ctx);
        }
        if self.ctx.is_null() {
            check(failure, &format!("start the {} encoder", spec.encoder().to_string_lossy()))?;
        }
        let ctx = self.ctx;
        check(
            ffi::swr_alloc_set_opts2(&mut self.swr, &(*ctx).ch_layout, (*ctx).sample_fmt, rate as i32, &given.0, ffi::AVSampleFormat::AV_SAMPLE_FMT_S32, rate as i32, 0, null_mut()),
            "set up the encoder's input",
        )?;
        check(ffi::swr_init(self.swr), "set up the encoder's input")?;
        self.size = if (*ctx).frame_size > 0 { (*ctx).frame_size as usize } else { 1152 };
        self.frame = ffi::av_frame_alloc();
        self.pkt = ffi::av_packet_alloc();
        if self.frame.is_null() || self.pkt.is_null() {
            bail!("FFmpeg: out of memory");
        }
        (*self.frame).format = (*ctx).sample_fmt as i32;
        (*self.frame).sample_rate = rate as i32;
        (*self.frame).nb_samples = self.size as i32;
        ffi::av_channel_layout_copy(&mut (*self.frame).ch_layout, &(*ctx).ch_layout);
        check(ffi::av_frame_get_buffer(self.frame, 0), "FFmpeg: out of memory")?;
        Ok(())
    }

    /// Take interleaved samples, left-justified in i32.
    pub fn write(&mut self, samples: &[i32]) -> Result<()> {
        let per = self.size * self.channels;
        let mut rest = samples;
        // Fill up what was left over, then whole frames straight from the input.
        if !self.pending.is_empty() {
            let take = (per - self.pending.len()).min(rest.len());
            self.pending.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.pending.len() < per {
                return Ok(());
            }
            let whole = std::mem::take(&mut self.pending);
            self.encode(&whole)?;
            self.pending = whole;
            self.pending.clear();
        }
        let mut frames = rest.chunks_exact(per);
        for f in &mut frames {
            self.encode(f)?;
        }
        self.pending.extend_from_slice(frames.remainder());
        Ok(())
    }

    /// Give the encoder one frame's samples (fewer only at the end) and pass on what it has made.
    fn encode(&mut self, samples: &[i32]) -> Result<()> {
        let n = (samples.len() / self.channels) as i32;
        unsafe {
            // The encoder may still hold the last frame's samples.
            check(ffi::av_frame_make_writable(self.frame), "FFmpeg: out of memory")?;
            (*self.frame).nb_samples = n;
            (*self.frame).pts = self.sent;
            let input = samples.as_ptr() as *const u8;
            let got = check(ffi::swr_convert(self.swr, (*self.frame).extended_data as _, n, &input as *const *const u8 as _, n), "prepare the encoder's input")?;
            if got != n {
                bail!("the encoder's input came out short");
            }
            self.sent += n as i64;
            check(ffi::avcodec_send_frame(self.ctx, self.frame), "encode")?;
            self.drain()
        }
    }

    /// Write the packets the encoder has ready.
    unsafe fn drain(&mut self) -> Result<()> {
        loop {
            let r = ffi::avcodec_receive_packet(self.ctx, self.pkt);
            if r == ffi::AVERROR(libc::EAGAIN) || r == ffi::AVERROR_EOF {
                return Ok(());
            }
            check(r, "encode")?;
            if self.oc.is_null() {
                let data = std::slice::from_raw_parts((*self.pkt).data, (*self.pkt).size as usize);
                let wrote = self.out.as_mut().unwrap().write_all(data);
                ffi::av_packet_unref(self.pkt);
                wrote?;
            } else {
                let st = *(*self.oc).streams;
                ffi::av_packet_rescale_ts(self.pkt, (*self.ctx).time_base, (*st).time_base);
                (*self.pkt).stream_index = 0;
                // Takes the packet's data whether it succeeds or not.
                check(ffi::av_interleaved_write_frame(self.oc, self.pkt), "write the file")?;
            }
        }
    }

    /// Encode what is left and finish the file or stream.
    pub fn finish(mut self) -> Result<()> {
        let last = std::mem::take(&mut self.pending);
        if !last.is_empty() {
            self.encode(&last)?;
        }
        unsafe {
            check(ffi::avcodec_send_frame(self.ctx, null()), "encode")?;
            self.drain()?;
            if self.oc.is_null() {
                self.out.as_mut().unwrap().flush()?;
            } else {
                check(ffi::av_write_trailer(self.oc), "finish the file")?;
                // A full disc shows here, not in the calls above.
                let failed = (*(*self.oc).pb).error;
                check(ffi::avio_closep(&mut (*self.oc).pb), "finish the file")?;
                check(failed, "write the file")?;
            }
        }
        Ok(())
    }
}

impl Drop for Encoder<'_> {
    fn drop(&mut self) {
        unsafe {
            ffi::av_frame_free(&mut self.frame);
            ffi::av_packet_free(&mut self.pkt);
            ffi::swr_free(&mut self.swr);
            ffi::avcodec_free_context(&mut self.ctx);
            if !self.oc.is_null() {
                if !(*self.oc).pb.is_null() {
                    ffi::avio_closep(&mut (*self.oc).pb);
                }
                ffi::avformat_free_context(self.oc);
            }
        }
    }
}
