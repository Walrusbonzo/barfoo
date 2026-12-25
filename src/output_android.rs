//! Android output, with the same interface as the ALSA output (output.rs).
//!
//! The HDMI output, and more than two channels on the System one, go through the app (applink.rs), which plays
//! them as they are when Android and the device can: several channels, 24 bits, bitstreams. All else is played
//! here through AAudio, in stereo: a shared stream, which Android mixes with other apps and resamples as it
//! likes.
//!
//! Where the device has fewer channels, they are folded down here with the converter's matrix
//! (`convert::matrix`: ITU-R BS.775, centre and surrounds at -3 dB, LFE dropped, scaled so it
//! can't clip), rather than left to Android's mixer, whose coefficients vary by version and
//! maker.

use crate::applink::Link;
use crate::decode::PcmFormat;
use anyhow::{bail, Result};
use std::ffi::c_void;
use std::time::{Duration, Instant};

type Builder = c_void;
type Stream = c_void;

const OK: i32 = 0;
const FORMAT_I16: i32 = 1;
const FORMAT_FLOAT: i32 = 2;
/// From Android 12 (API 31).
const FORMAT_I32: i32 = 4;
const SHARING_EXCLUSIVE: i32 = 0;
const SHARING_SHARED: i32 = 1;
const PERFORMANCE_POWER_SAVING: i32 = 11;
const STATE_PAUSED: i32 = 6;
const STATE_FLUSHED: i32 = 8;

#[link(name = "aaudio")]
extern "C" {
    fn AAudio_createStreamBuilder(builder: *mut *mut Builder) -> i32;
    fn AAudio_convertResultToText(result: i32) -> *const std::ffi::c_char;
    fn AAudioStreamBuilder_setSampleRate(b: *mut Builder, rate: i32);
    fn AAudioStreamBuilder_setChannelCount(b: *mut Builder, channels: i32);
    fn AAudioStreamBuilder_setFormat(b: *mut Builder, format: i32);
    fn AAudioStreamBuilder_setSharingMode(b: *mut Builder, mode: i32);
    fn AAudioStreamBuilder_setPerformanceMode(b: *mut Builder, mode: i32);
    fn AAudioStreamBuilder_setBufferCapacityInFrames(b: *mut Builder, frames: i32);
    fn AAudioStreamBuilder_openStream(b: *mut Builder, stream: *mut *mut Stream) -> i32;
    fn AAudioStreamBuilder_delete(b: *mut Builder) -> i32;
    fn AAudioStream_close(s: *mut Stream) -> i32;
    fn AAudioStream_requestStart(s: *mut Stream) -> i32;
    fn AAudioStream_requestPause(s: *mut Stream) -> i32;
    fn AAudioStream_requestFlush(s: *mut Stream) -> i32;
    fn AAudioStream_requestStop(s: *mut Stream) -> i32;
    fn AAudioStream_waitForStateChange(s: *mut Stream, input: i32, next: *mut i32, timeout_ns: i64) -> i32;
    fn AAudioStream_getState(s: *mut Stream) -> i32;
    fn AAudioStream_write(s: *mut Stream, buf: *const c_void, frames: i32, timeout_ns: i64) -> i32;
    fn AAudioStream_getSampleRate(s: *mut Stream) -> i32;
    fn AAudioStream_getChannelCount(s: *mut Stream) -> i32;
    fn AAudioStream_getFormat(s: *mut Stream) -> i32;
    fn AAudioStream_getSharingMode(s: *mut Stream) -> i32;
    fn AAudioStream_getBufferCapacityInFrames(s: *mut Stream) -> i32;
    fn AAudioStream_getFramesWritten(s: *mut Stream) -> i64;
    fn AAudioStream_getFramesRead(s: *mut Stream) -> i64;
}

fn text(r: i32) -> String {
    let p = unsafe { AAudio_convertResultToText(r) };
    if p.is_null() {
        return format!("AAudio error {r}");
    }
    unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// How the samples are played, for the description of the output.
pub enum Played {
    Here(SampleFormat),
    /// By the app: its description.
    There(String),
}

impl std::fmt::Debug for Played {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Played::Here(s) => s.fmt(f),
            Played::There(s) => f.write_str(s),
        }
    }
}

enum To {
    Here(Native),
    There(Link),
}

pub struct DeviceOut {
    to: To,
    pub fmt: PcmFormat,
    pub sample_format: Played,
}

impl DeviceOut {
    pub fn open(device: &str, fmt: &PcmFormat, buffer_ms: u32) -> Result<Self> {
        let exact = device != crate::config::PIPEWIRE_DEVICE;
        if exact || fmt.channels > 2 {
            match Link::open(fmt, exact, buffer_ms) {
                Ok(Some(l)) => {
                    let mut how = format!("{:?}", l.samples).replace("Float", "float");
                    let (n, folded) = l.plays();
                    if fmt.spdif.is_none() {
                        how += &format!(" {n} ch");
                    }
                    if folded {
                        how += &format!(", downmixed from {} ch", fmt.channels);
                    }
                    if !l.name.is_empty() {
                        how += &format!(" to {}", l.name);
                    }
                    // It may have used its mixer all the same, and doesn't say so.
                    how += if fmt.spdif.is_some() { " (direct)" } else if l.direct { " (direct, if the device agrees)" } else { " (mixed by Android)" };
                    return Ok(DeviceOut { to: To::There(l), fmt: fmt.clone(), sample_format: Played::There(how) });
                }
                // The System output can do without, in stereo.
                Err(e) if exact => return Err(e.context(format!("{device} output"))),
                _ => {}
            }
        }
        let n = Native::open(device, fmt, buffer_ms)?;
        Ok(DeviceOut { fmt: fmt.clone(), sample_format: Played::Here(n.sample_format), to: To::Here(n) })
    }

    pub fn write(&mut self, samples: &[i32]) -> Result<()> {
        match &mut self.to {
            To::Here(n) => n.write(samples),
            To::There(l) => l.write(samples),
        }
    }

    /// Seconds of audio queued in the device and not yet heard.
    pub fn delay_secs(&self) -> f64 {
        match &self.to {
            To::Here(n) => n.delay_secs(),
            To::There(l) => l.delay_secs(),
        }
    }

    pub fn pause(&mut self, on: bool) {
        match &mut self.to {
            To::Here(n) => n.pause(on),
            To::There(l) => l.pause(on),
        }
    }

    /// Discard queued audio (seek, stop, manual track change).
    pub fn flush(&mut self) {
        match &mut self.to {
            To::Here(n) => n.flush(),
            To::There(l) => l.flush(),
        }
    }

    /// Play out queued audio (end of playlist, format change).
    pub fn drain(&mut self) {
        match &mut self.to {
            To::Here(n) => n.drain(),
            To::There(l) => l.drain(),
        }
    }
}

/// Samples as handed to the stream.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SampleFormat {
    format: i32,
    exclusive: bool,
    /// The source's channels, when barfoo downmixes them to stereo.
    downmixed: Option<u16>,
}

impl std::fmt::Debug for SampleFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self.format {
            FORMAT_I16 => "S16",
            FORMAT_I32 => "S32",
            _ => "float",
        })?;
        if let Some(n) = self.downmixed {
            write!(f, " stereo, downmixed from {n} ch")?;
        }
        f.write_str(if self.exclusive { " (exclusive)" } else { " (shared: mixed by Android)" })
    }
}

struct Native {
    stream: *mut Stream,
    fmt: PcmFormat,
    sample_format: SampleFormat,
    /// For each stream channel, the source channel feeding it.
    map: Vec<usize>,
    /// Downmixing: for each stream channel (left, right), the weight of each source channel.
    mix: Option<Vec<Vec<f64>>>,
    /// Channels in the stream.
    channels: usize,
    running: bool,
    paused: bool,
    buf: Vec<u8>,
}

// The stream is used by one thread at a time; AAudio streams aren't tied to a thread.
unsafe impl Send for Native {}

fn open_stream(rate: u32, channels: u16, format: i32, sharing: i32, buffer_ms: u32) -> Result<*mut Stream, i32> {
    unsafe {
        let mut b = std::ptr::null_mut();
        let r = AAudio_createStreamBuilder(&mut b);
        if r != OK {
            return Err(r);
        }
        AAudioStreamBuilder_setSampleRate(b, rate as i32);
        AAudioStreamBuilder_setChannelCount(b, channels as i32);
        AAudioStreamBuilder_setFormat(b, format);
        AAudioStreamBuilder_setSharingMode(b, sharing);
        AAudioStreamBuilder_setPerformanceMode(b, PERFORMANCE_POWER_SAVING);
        AAudioStreamBuilder_setBufferCapacityInFrames(b, (rate as u64 * buffer_ms as u64 / 1000) as i32);
        let mut s = std::ptr::null_mut();
        let r = AAudioStreamBuilder_openStream(b, &mut s);
        AAudioStreamBuilder_delete(b);
        if r != OK {
            return Err(r);
        }
        // A stream that came out at another rate, channel count or format would play wrong.
        if AAudioStream_getSampleRate(s) != rate as i32 || AAudioStream_getChannelCount(s) != channels as i32 || AAudioStream_getFormat(s) != format {
            AAudioStream_close(s);
            return Err(-1);
        }
        Ok(s)
    }
}

impl Native {
    fn open(device: &str, fmt: &PcmFormat, buffer_ms: u32) -> Result<Self> {
        if fmt.spdif.is_some() {
            bail!("{device} can't take a bitstream");
        }
        let shared_only = device == crate::config::PIPEWIRE_DEVICE;
        let mix = (fmt.channels > 2).then(|| crate::convert::matrix(&fmt.chmap, &[0, 1]));
        let channels: u16 = if mix.is_some() { 2 } else { fmt.channels };
        // 32-bit integers keep 24-bit samples whole; Android before 12 offers float instead,
        // which also holds 24 bits exactly. A downmix has more than 16 bits even from 16-bit
        // sources, so it never goes out as 16-bit.
        let formats: &[i32] = if fmt.bits == 16 && mix.is_none() { &[FORMAT_I16, FORMAT_I32, FORMAT_FLOAT] } else { &[FORMAT_I32, FORMAT_FLOAT] };
        let sharing: &[i32] = if shared_only { &[SHARING_SHARED] } else { &[SHARING_EXCLUSIVE, SHARING_SHARED] };
        let mut last = 0;
        for &mode in sharing {
            for &format in formats {
                match open_stream(fmt.rate, channels, format, mode, buffer_ms) {
                    Ok(stream) => {
                        let exclusive = unsafe { AAudioStream_getSharingMode(stream) } == SHARING_EXCLUSIVE;
                        // Android's channel order is the WAVE mask order, which is ascending
                        // FFmpeg channel id.
                        let mut map: Vec<usize> = (0..fmt.channels as usize).collect();
                        map.sort_by_key(|&i| fmt.chmap.get(i).copied().unwrap_or(i as i32));
                        return Ok(Native {
                            stream,
                            fmt: fmt.clone(),
                            sample_format: SampleFormat { format, exclusive, downmixed: mix.is_some().then_some(fmt.channels) },
                            map,
                            mix: mix.clone(),
                            channels: channels as usize,
                            running: false,
                            paused: false,
                            buf: Vec::new(),
                        });
                    }
                    Err(r) => last = r,
                }
            }
        }
        if last == -1 {
            bail!("Android does not play {} Hz, {} channels", fmt.rate, fmt.channels);
        }
        bail!("can't open audio output: {}", text(last))
    }

    fn pack(&mut self, samples: &[i32]) {
        self.buf.clear();
        let ch = self.fmt.channels as usize;
        let format = self.sample_format.format;
        let buf = &mut self.buf;
        let mut put = |s: i32| match format {
            FORMAT_I16 => buf.extend_from_slice(&((s >> 16) as i16).to_ne_bytes()),
            FORMAT_I32 => buf.extend_from_slice(&s.to_ne_bytes()),
            _ => buf.extend_from_slice(&((s as f64 / 2147483648.0) as f32).to_ne_bytes()),
        };
        match &self.mix {
            Some(mix) => {
                for frame in samples.chunks_exact(ch) {
                    for row in mix {
                        let v: f64 = row.iter().zip(frame).map(|(w, &s)| w * s as f64).sum();
                        put(v.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32);
                    }
                }
            }
            None => {
                for frame in samples.chunks_exact(ch) {
                    for &i in &self.map {
                        put(frame[i]);
                    }
                }
            }
        }
    }

    fn frame_bytes(&self) -> usize {
        self.channels * if self.sample_format.format == FORMAT_I16 { 2 } else { 4 }
    }

    fn write(&mut self, samples: &[i32]) -> Result<()> {
        self.pack(samples);
        let fb = self.frame_bytes();
        let mut off = 0;
        while off < self.buf.len() {
            let frames = ((self.buf.len() - off) / fb) as i32;
            if !self.running && !self.paused {
                // Fill the buffer before starting, so it doesn't run dry at once.
                let r = unsafe { AAudioStream_write(self.stream, self.buf[off..].as_ptr().cast(), frames, 0) };
                if r < 0 {
                    bail!("audio output: {}", text(r));
                }
                off += r as usize * fb;
                if (r as i32) < frames {
                    let r = unsafe { AAudioStream_requestStart(self.stream) };
                    if r != OK {
                        bail!("audio output: {}", text(r));
                    }
                    self.running = true;
                }
                continue;
            }
            let r = unsafe { AAudioStream_write(self.stream, self.buf[off..].as_ptr().cast(), frames, 3_000_000_000) };
            if r < 0 {
                bail!("audio output: {}", text(r));
            }
            if r == 0 && !self.paused {
                bail!("the audio device stopped taking samples");
            }
            off += r as usize * fb;
        }
        Ok(())
    }

    /// Seconds of audio queued in the device and not yet heard.
    fn delay_secs(&self) -> f64 {
        let q = unsafe { AAudioStream_getFramesWritten(self.stream) - AAudioStream_getFramesRead(self.stream) };
        q.max(0) as f64 / self.fmt.rate as f64
    }

    fn pause(&mut self, on: bool) {
        self.paused = on;
        unsafe {
            if on {
                AAudioStream_requestPause(self.stream);
                self.running = false;
            } else {
                AAudioStream_requestStart(self.stream);
                self.running = true;
            }
        }
    }

    /// Wait until the stream is in state `target`, which it reaches a little after it is asked
    /// to: half a second at most.
    fn wait_for(&self, target: i32) {
        let until = Instant::now() + Duration::from_millis(500);
        let mut state = unsafe { AAudioStream_getState(self.stream) };
        while state != target {
            let left = until.saturating_duration_since(Instant::now()).as_nanos() as i64;
            let from = state;
            if left == 0 || unsafe { AAudioStream_waitForStateChange(self.stream, from, &mut state, left) } != OK {
                break;
            }
        }
    }

    /// Discard queued audio (seek, stop, manual track change). AAudio flushes only a paused
    /// stream (or one stopped or not yet started), so the pause has to have happened first.
    fn flush(&mut self) {
        if unsafe { AAudioStream_requestPause(self.stream) } == OK {
            self.wait_for(STATE_PAUSED);
        }
        if unsafe { AAudioStream_requestFlush(self.stream) } == OK {
            self.wait_for(STATE_FLUSHED);
        }
        self.running = false;
        self.paused = false;
    }

    /// Play out queued audio (end of playlist, format change).
    fn drain(&mut self) {
        if !self.running {
            unsafe { AAudioStream_requestStart(self.stream) };
            self.running = true;
        }
        let cap = unsafe { AAudioStream_getBufferCapacityInFrames(self.stream) }.max(0) as f64;
        let until = Instant::now() + Duration::from_secs_f64(cap / self.fmt.rate as f64 + 0.5);
        while self.delay_secs() > 0.0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { AAudioStream_requestStop(self.stream) };
        self.running = false;
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        unsafe {
            AAudioStream_requestStop(self.stream);
            AAudioStream_close(self.stream);
        }
    }
}

/// Codecs the device takes as IEC 61937 bitstreams, unless BARFOO_PASSTHROUGH=1 (everything) or =0 (nothing) overrides.
pub fn passthrough_codecs(device: &str) -> Vec<String> {
    match std::env::var("BARFOO_PASSTHROUGH").ok().as_deref() {
        Some("1") => ["ac3", "eac3", "dts", "dtshd", "truehd"].map(String::from).to_vec(),
        Some("0") => Vec::new(),
        _ if device == crate::config::PIPEWIRE_DEVICE || !crate::config::PASSTHROUGH => Vec::new(),
        _ => crate::applink::sink().map(|s| s.codecs).unwrap_or_default(),
    }
}

pub struct HdmiPort {
    pub codecs: Vec<String>,
    pub device: String,
    pub monitor: String,
    pub channels: u32,
    pub connected: bool,
}

/// What the app says is connected.
pub fn hdmi_ports() -> Vec<HdmiPort> {
    crate::applink::sink()
        .map(|s| HdmiPort { codecs: s.codecs, device: HDMI.to_string(), monitor: s.name, channels: s.channels, connected: true })
        .into_iter()
        .collect()
}

/// The device of the HDMI output: there is only the one that Android names.
const HDMI: &str = "HDMI";

pub fn auto_device() -> Option<String> {
    Some(HDMI.to_string())
}
