//! Minimal HTTP server that feeds tracks to a DLNA renderer. Formats the renderer accepts are
//! served as the original file (bit-identical by definition); SACD and DST tracks go as native
//! DSD in a DSF where it plays that; everything else is decoded and
//! streamed as WAV, at the source's rate, depth and channel count where the renderer takes them.
//! What it accepts comes from its tested profile (profile.rs); a renderer that has not been
//! tested gets the fixed rules in `untested_mime`. The companion app's phone output is served
//! here too: the original file, or a stream encoded as it is sent.

use crate::decode::{Decoder, PcmFormat};
use crate::profile::{Format, WavSpec};
use crate::track::Track;
use anyhow::Result;
use ffmpeg_next as ff;
use std::collections::{HashMap, HashSet};
use crate::vfs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DLNA_FEATURES: &str = "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// How long a client may take over each read of its request head (a second in tests).
const HEAD_TIMEOUT: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(30) };

/// Longest line in a request head, and most header lines; a head beyond them is answered with
/// 431. The companion app's API (remote.rs) has the same limits.
pub const MAX_LINE: usize = 8192;
pub const MAX_HEADERS: usize = 100;

/// One line of a request head, with its line ending; empty once the connection has closed. None
/// when the line runs on past `MAX_LINE` bytes.
pub fn head_line(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut line = Vec::new();
    reader.take(MAX_LINE as u64).read_until(b'\n', &mut line)?;
    if line.len() == MAX_LINE && !line.ends_with(b"\n") {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

/// For a renderer without a profile: MIME type when it can take the file as it is. Both the container and the codec
/// inside it must be ones the renderer plays (an .m4a holding E-AC3 is not).
fn untested_mime(track: &Track) -> Option<&'static str> {
    if track.subtrack != 0 {
        return None;
    }
    let ext = track.path.rsplit('.').next()?.to_ascii_lowercase();
    let codec = track.codec.as_str();
    let (ch, rate, bits) = (track.channels, track.rate, track.bits);
    // Limits below are what a Sony TA-AN1000 plays correctly; anything outside them is decoded
    // and sent as WAV, which it plays up to 7.1 and 192 kHz.
    Some(match (ext.as_str(), codec) {
        // 7.1 and 32-bit FLAC are accepted but silent.
        ("flac", "flac") if ch <= 6 && bits <= 24 && rate <= 192_000 => "audio/flac",
        ("wav", c) if c.starts_with("pcm_") && ch <= 6 && rate <= 192_000 => "audio/wav",
        // Little-endian AIFF-C ("sowt") is decoded instead: renderers read it as big-endian noise.
        ("aif" | "aiff", c) if c.starts_with("pcm_") && c.ends_with("be") && ch <= 2 && rate <= 192_000 => "audio/aiff",
        ("m4a", "aac" | "alac") if ch <= 2 => "audio/x-m4a",
        ("mp3", "mp3") => "audio/mpeg",
        ("ape", "ape") if ch <= 2 => "audio/x-monkeys-audio",
        // Multichannel Vorbis plays with channels in the wrong speakers.
        ("ogg" | "oga", "vorbis") if ch <= 2 => "audio/ogg",
        // Native DSD: stereo at any rate; multichannel only as 5.1 DSD64 in DSF (5.0 and
        // higher-rate multichannel are accepted but silent). FFmpeg reports DSD64 as 352800.
        ("dsf" | "dff", c) if c.starts_with("dsd_") && (ch <= 2 || (ext == "dsf" && ch == 6 && rate == 352_800)) => {
            "audio/dsd"
        }
        _ => return None,
    })
}

pub struct Published {
    /// Path part of the URL, e.g. `/t/7.flac`.
    pub path: String,
    pub mime: &'static str,
    pub features: &'static str,
    /// How the track reaches the renderer, for the status line.
    pub how: String,
    /// The DSF runs on past this track (to the `last` given to `publish_span`).
    pub spans: bool,
}

/// The WAV for a renderer without a profile: as the source, within what a Sony TA-AN1000 plays.
const UNTESTED_WAV: WavSpec = WavSpec { max_rate: crate::config::DLNA_MAX_RATE, bits: 0, channels: 0 };

/// A way of sending a track that the format test asks for.
#[derive(Clone, Copy, Debug)]
pub enum Form {
    /// The file as it is.
    Original,
    /// Native DSD in a DSF made by barfoo.
    Dsf,
    Wav(WavSpec),
}

#[derive(Clone, Copy)]
enum Delivery {
    /// The file as it is, with this MIME type.
    Original(&'static str),
    /// 3.0, 4.0 or 5.0 DSD64 presented as 5.1 DSF, the added channels silent (still native DSD).
    Dsd51,
    /// SACD ISO track, DST-compressed DFF or DSD in WavPack, sent as native DSD in a DSF built on the fly;
    /// for an SACD, running on to track `last` of the same area.
    Dsf { last: u32 },
    /// Decoded and streamed as WAV.
    Wav(WavSpec),
    /// Encoded as it is sent, for the companion app's phone output. The URL may ask for a
    /// start point (`?start=<seconds>`), since a stream made on the fly can't be seeked in.
    Encoded(crate::convert::StreamKind),
}

/// How good the phone output's audio is, as the companion app asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quality {
    /// Everything as LAME VBR V4 MP3.
    Low,
    /// The original file when the phone plays it and it is no more than 16-bit stereo;
    /// otherwise FLAC, 16-bit stereo.
    High,
}

impl Quality {
    pub fn key(self) -> &'static str {
        match self {
            Quality::Low => "low",
            Quality::High => "high",
        }
    }

    pub fn from_key(k: &str) -> Option<Quality> {
        match k {
            "low" => Some(Quality::Low),
            "high" => Some(Quality::High),
            _ => None,
        }
    }
}

/// A track published for the phone.
pub struct PhoneItem {
    /// Path part of the URL, with `?start=` for an encoded stream starting part-way in.
    pub path: String,
    /// The phone can seek within it itself (the original file, served with byte ranges).
    pub seekable: bool,
    /// How the track reaches the phone, for the status line.
    pub how: String,
}

/// MIME type when Android's own player can take the file as it is and it holds nothing better
/// than 16-bit stereo (the High quality setting sends anything better as 16-bit FLAC).
fn phone_mime(track: &Track) -> Option<&'static str> {
    if track.subtrack != 0 || track.end > track.start || track.channels > 2 || track.path.to_lowercase().ends_with(".cue") {
        return None;
    }
    let ext = track.path.rsplit('.').next()?.to_ascii_lowercase();
    Some(match (ext.as_str(), track.codec.as_str()) {
        ("flac", "flac") if track.bits <= 16 && track.rate <= 48000 => "audio/flac",
        ("wav", "pcm_s16le") if track.rate <= 48000 => "audio/wav",
        ("mp3", "mp3") => "audio/mpeg",
        ("m4a" | "mp4" | "aac", "aac") => "audio/mp4",
        ("ogg" | "oga", "vorbis") => "audio/ogg",
        _ => return None,
    })
}

/// A DTS-CD rip: looks like 16-bit stereo PCM, but sent as it is plays as noise.
pub fn disguised_dts(track: &Track) -> bool {
    track.bits == 16
        && track.channels == 2
        && matches!(track.rate, 44100 | 48000)
        && Decoder::open(&track.path, 0).is_ok_and(|d| d.codec == "dts" && track.codec != "dts")
}

/// Published tracks, with how each is sent.
type Items = Arc<Mutex<HashMap<u64, (Arc<Track>, Delivery)>>>;

/// How many of the latest published tracks stay fetchable. DLNA playback, the phone and the
/// format test all publish on the one server, so one's track mustn't go while the others publish.
const KEEP_PUBLISHED: u64 = 256;

/// Ids of published tracks: those asked for, or those that couldn't be read when they were.
type Ids = Arc<Mutex<HashSet<u64>>>;

pub struct Server {
    pub port: u16,
    items: Items,
    fetched: Ids,
    unreadable: Ids,
    /// Id of the renderer served, whose profile says what to send.
    device: Mutex<String>,
    next_id: AtomicU64,
}

/// The media server: one per process, which DLNA playback, the phone output and the format
/// test all publish on. Started the first time it is needed, on `DLNA_PORT` when that is free.
pub fn shared() -> Result<Arc<Server>> {
    static SERVER: Mutex<Option<Arc<Server>>> = Mutex::new(None);
    let mut s = SERVER.lock().unwrap();
    if let Some(s) = s.as_ref() {
        return Ok(s.clone());
    }
    let new = Arc::new(Server::start(crate::config::DLNA_PORT)?);
    *s = Some(new.clone());
    Ok(new)
}

impl Server {
    fn start(port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port)).or_else(|_| TcpListener::bind(("0.0.0.0", 0)))?;
        let port = listener.local_addr()?.port();
        let items: Items = Arc::default();
        let (fetched, unreadable): (Ids, Ids) = Default::default();
        let (shared, asked, failed) = (items.clone(), fetched.clone(), unreadable.clone());
        std::thread::Builder::new().name("httpd".into()).spawn(move || {
            for conn in listener.incoming().flatten() {
                let (items, asked, failed) = (shared.clone(), asked.clone(), failed.clone());
                std::thread::spawn(move || {
                    let _ = serve(conn, &items, &asked, &failed);
                });
            }
        })?;
        Ok(Server { port, items, fetched, unreadable, device: Mutex::default(), next_id: AtomicU64::new(1) })
    }

    /// Send what this renderer's profile says it plays.
    pub fn set_device(&self, id: &str) {
        *self.device.lock().unwrap() = id.to_string();
    }

    /// Has the track published at `path` been asked for?
    pub fn fetched(&self, path: &str) -> bool {
        item_id(path).is_some_and(|id| self.fetched.lock().unwrap().contains(&id))
    }

    /// Did barfoo fail to open the track published at `path` when it was asked for? What the
    /// renderer did with it then says nothing about the format.
    pub fn unreadable(&self, path: &str) -> bool {
        item_id(path).is_some_and(|id| self.unreadable.lock().unwrap().contains(&id))
    }

    /// Make a track fetchable. Only published tracks can be requested; nothing else on disk.
    pub fn publish(&self, track: &Arc<Track>) -> Published {
        self.publish_span(track, track.subtrack)
    }

    /// Like `publish`, but an SACD track sent as native DSD runs on through track `last` of the
    /// same area in one DSF (the renderer pauses between DSD files; one file plays seamlessly).
    pub fn publish_span(&self, track: &Arc<Track>, last: u32) -> Published {
        let ((delivery, dsf_channels), source) = self.choose(track, last);
        self.put(track, delivery, dsf_channels, source)
    }

    /// Publish a track in one particular form, for the format test. None when it can't be made.
    pub fn publish_as(&self, track: &Arc<Track>, form: Form) -> Option<Published> {
        let (delivery, channels) = match form {
            Form::Original => (Delivery::Original(Format::of(track)?.mime()?), None),
            Form::Dsf => as_dsf(track, track.subtrack)?,
            Form::Wav(spec) => (Delivery::Wav(spec), None),
        };
        Some(self.put(track, delivery, channels, None))
    }

    /// How a track goes to the renderer: the original file, else native DSD, else WAV. Also
    /// the source's format, when the track was opened to find it.
    fn choose(&self, track: &Track, last: u32) -> (Choice, Option<PcmFormat>) {
        let profile = crate::profile::load(&self.device.lock().unwrap());
        // A DTS-CD rip looks like ordinary 16-bit stereo PCM; sent as-is it plays as noise.
        let whole = !std::env::var("BARFOO_DLNA_FORCE_WAV").is_ok_and(|v| v == "1");
        // Nor would a renderer ever get a hybrid WavPack's correction file.
        let alone = || crate::wavpack::existing_correction(&track.path).is_none();
        let original = |mime: Option<&'static str>| mime.filter(|_| whole && !disguised_dts(track) && alone()).map(|m| (Delivery::Original(m), None));
        let Some(p) = profile else {
            return (as_dsf(track, last).or_else(|| original(untested_mime(track))).unwrap_or((Delivery::Wav(UNTESTED_WAV), None)), None);
        };
        let mime = Format::of(track).filter(|f| p.plays(f)).and_then(|f| f.mime());
        let whole = original(mime).or_else(|| as_dsf(track, last).filter(|(_, ch)| ch.is_some_and(|(_, out)| p.plays(&Format::dsf(out as u16)))));
        if let Some(choice) = whole {
            return (choice, None);
        }
        let source = source_format(track).ok();
        let spec = source.as_ref().map_or(UNTESTED_WAV, |f| p.wav(f.rate, wav_bits(f, UNTESTED_WAV), f.channels));
        ((Delivery::Wav(spec), None), source)
    }

    /// `source`: the source's format, when it is already known.
    fn put(&self, track: &Arc<Track>, delivery: Delivery, dsf_channels: Option<(usize, usize)>, source: Option<PcmFormat>) -> Published {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ext = track.path.rsplit('.').next().unwrap_or("bin").to_ascii_lowercase();
        let (path, mime, how) = match delivery {
            Delivery::Original(mime) => (format!("/t/{id}.{ext}"), mime, "original file"),
            Delivery::Dsd51 => (format!("/t/{id}.dsf"), "audio/dsd", "native DSD, padded to 5.1"),
            Delivery::Dsf { .. } => (format!("/t/{id}.dsf"), "audio/dsd", "native DSD"),
            Delivery::Wav(_) => (format!("/t/{id}.wav"), "audio/wav", "decoded to WAV"),
            Delivery::Encoded(kind) => (format!("/t/{id}.{}", kind.ext()), kind.mime(), "encoded"),
        };
        let how = match delivery {
            Delivery::Wav(spec) => match source.map_or_else(|| source_format(track), Ok).map(|f| f.limited(spec.max_rate)) {
                Ok(f) => {
                    let mix = WavMix::new(&f, spec);
                    let layout = if mix.ids == f.chmap || mix.perm.as_ref().is_some_and(|p| p.len() == f.channels as usize) {
                        layout_name(&f)
                    } else {
                        let sent = layout_name(&PcmFormat { channels: mix.ids.len() as u16, chmap: mix.ids.clone(), ..f.clone() });
                        format!("{sent} (from {})", layout_name(&f))
                    };
                    format!("{how} | {} Hz | {} bit | {layout}", f.rate, wav_bits(&f, spec))
                }
                Err(_) => how.to_string(),
            },
            // DSD built into a DSF on the fly (from an SACD image, a DST file or WavPack).
            Delivery::Dsf { .. } => {
                let what = match track.codec.as_str() {
                    "dst" => "DST unpacked to plain DSD, sent as DSF",
                    "wavpack" => "WavPack unpacked to plain DSD, sent as DSF",
                    _ => "native DSD, sent as DSF",
                };
                let (i, o) = dsf_channels.unwrap_or((track.channels as usize, track.channels as usize));
                format!("{what} | DSD64 (2.8224 MHz) | 1 bit | {}", dsd_layout(i, o))
            }
            Delivery::Dsd51 => format!("native DSD, sent as DSF | DSD64 (2.8224 MHz) | 1 bit | {}", dsd_layout(track.channels as usize, 6)),
            // A DSF or DFF as it is.
            Delivery::Original(_) if track.codec.starts_with("dsd_") => {
                let multiple = track.rate as u64 * 8 / 44100;
                format!("{how} | DSD{multiple} ({:.4} MHz) | 1 bit | {}", track.rate as f64 * 8.0 / 1e6, dsd_layout(track.channels as usize, track.channels as usize))
            }
            _ => how.to_string(),
        };
        let spans = matches!(delivery, Delivery::Dsf { last } if last > track.subtrack);
        // Only now: opening the track above takes a while on a share, and the renderer's
        // requests for the track playing wait for this lock.
        let mut items = self.items.lock().unwrap();
        items.retain(|k, _| *k + KEEP_PUBLISHED > id);
        items.insert(id, (track.clone(), delivery));
        Published { path, mime, features: DLNA_FEATURES, how, spans }
    }
}

impl Server {
    /// Make a track fetchable by the companion app, starting `start` seconds in.
    pub fn publish_phone(&self, track: &Arc<Track>, quality: Quality, start: f64) -> PhoneItem {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let original = match quality {
            Quality::High => phone_mime(track).filter(|_| !disguised_dts(track)),
            Quality::Low => None,
        };
        let delivery = match (original, quality) {
            (Some(mime), _) => Delivery::Original(mime),
            (None, Quality::High) => Delivery::Encoded(crate::convert::StreamKind::Flac16),
            (None, Quality::Low) => Delivery::Encoded(crate::convert::StreamKind::Mp3V4),
        };
        let mut items = self.items.lock().unwrap();
        items.retain(|k, _| *k + KEEP_PUBLISHED > id);
        items.insert(id, (track.clone(), delivery));
        match delivery {
            Delivery::Encoded(kind) => {
                let at = if start > 0.0 { format!("?start={start:.3}") } else { String::new() };
                PhoneItem { path: format!("/t/{id}.{}{at}", kind.ext()), seekable: false, how: kind.describe(track) }
            }
            _ => {
                let ext = track.path.rsplit('.').next().unwrap_or("bin").to_ascii_lowercase();
                PhoneItem { path: format!("/t/{id}.{ext}"), seekable: true, how: "original file".into() }
            }
        }
    }
}

/// "2.0", "5.1", or "5.1 (from 5.0, the rest silent)" when channels were added for the renderer.
fn dsd_layout(source: usize, sent: usize) -> String {
    let name = |n: usize| match n {
        1 => "1.0".to_string(),
        2 => "2.0".to_string(),
        3 => "3.0".to_string(),
        4 => "4.0".to_string(),
        5 => "5.0".to_string(),
        6 => "5.1".to_string(),
        n => format!("{n} ch"),
    };
    if source == sent { name(sent) } else { format!("{} (from {}, the rest silent)", name(sent), name(source)) }
}

/// How a track is sent, and for a DSF made by barfoo, the channels in the source and in it.
type Choice = (Delivery, Option<(usize, usize)>);

/// A track as native DSD in a DSF made on the fly, when it is one that can be.
fn as_dsf(track: &Track, last: u32) -> Option<Choice> {
    let ext = track.path.rsplit('.').next()?.to_ascii_lowercase();
    // 3.0, 4.0 and 5.0 DSD64, presented as the 5.1 that renderers expect.
    if track.subtrack == 0
        && (3..=5).contains(&track.channels)
        && matches!(ext.as_str(), "dsf" | "dff")
        && crate::dsdpad::Dsd51::open(&track.path).is_ok_and(|d| d.is_some())
    {
        return Some((Delivery::Dsd51, Some((track.channels as usize, 6))));
    }
    // SACD ISO tracks, DST-compressed DFF files and DSD in WavPack: unpacked to plain DSD, not to PCM.
    if crate::config::DLNA_NATIVE_DSD && (ext == "iso" || (ext == "dff" && track.codec == "dst") || (track.is_dsd_wavpack() && track.start == 0.0 && track.end == 0.0)) {
        let dsf = crate::dsdpad::DsfStream::open(&track.path, track.subtrack).ok().flatten()?;
        let last = if ext == "iso" && last > track.subtrack { last } else { track.subtrack };
        return Some((Delivery::Dsf { last }, Some(dsf.channels())));
    }
    None
}

/// The id in a published path, `/t/<id>.<ext>`.
fn item_id(path: &str) -> Option<u64> {
    path.strip_prefix("/t/")?.split('.').next()?.parse().ok()
}

/// The decoder a track's WAV is made from.
fn wav_decoder(track: &Track, spec: WavSpec) -> Result<Decoder> {
    let mut dec = Decoder::open_limited(&track.path, track.subtrack, Some(spec.max_rate))?;
    dec.set_range(track.start, track.end)?;
    Ok(dec)
}

/// Sample size in the WAV. Without one asked for, the source's, up to the 24 bits renderers
/// accept: 32 come from lossy codecs decoded in float, or a rare 32-bit file, and are dithered.
fn wav_bits(fmt: &PcmFormat, spec: WavSpec) -> u8 {
    if spec.bits == 0 { fmt.bits.min(24) } else { spec.bits }
}

/// (rate, bits, channels) that the WAV of a track is made from.
pub fn wav_source(track: &Track) -> Result<(u32, u8, u16)> {
    let f = source_format(track)?;
    Ok((f.rate, wav_bits(&f, UNTESTED_WAV), f.channels))
}

/// What a track decodes to.
fn source_format(track: &Track) -> Result<PcmFormat> {
    Ok(Decoder::open(&track.path, track.subtrack)?.fmt.clone())
}

/// Which source channels go into each channel of the WAV.
struct WavMix {
    /// FFmpeg channel ids in the WAV, in its speaker-mask order (empty: not known).
    ids: Vec<i32>,
    mask: u32,
    /// When each output is one source channel untouched, or silence; otherwise `mix` applies.
    perm: Option<Vec<Option<usize>>>,
    mix: Vec<Vec<f64>>,
}

impl WavMix {
    fn new(fmt: &PcmFormat, spec: WavSpec) -> WavMix {
        let ch = fmt.channels as usize;
        // A mask names 18 speakers; a channel without one has the id -1.
        let known = fmt.chmap.len() == ch && fmt.chmap.iter().all(|c| (0..18).contains(c));
        let target = crate::convert::LAYOUTS.iter().find(|(_, ids)| spec.channels != fmt.channels && ids.len() == spec.channels as usize);
        if let Some((_, ids)) = target {
            let source: Vec<i32> = if known { fmt.chmap.clone() } else { (0..ch as i32).collect() };
            let mix = crate::convert::matrix(&source, ids);
            let mask = ids.iter().map(|c| 1u32 << c).sum();
            return WavMix { ids: ids.to_vec(), mask, perm: crate::convert::as_permutation(&mix), mix };
        }
        // WAV wants channels in speaker-mask order; build the permutation from ours.
        let mut order: Vec<usize> = (0..ch).collect();
        if known {
            order.sort_by_key(|i| fmt.chmap[*i]);
        }
        let ids: Vec<i32> = if known { order.iter().map(|i| fmt.chmap[*i]).collect() } else { Vec::new() };
        let mask = ids.iter().map(|c| 1u32 << c).sum();
        WavMix { ids, mask, perm: Some(order.into_iter().map(Some).collect()), mix: Vec::new() }
    }

    fn channels(&self) -> usize {
        self.perm.as_ref().map_or(self.mix.len(), Vec::len)
    }

    /// One output channel of a frame.
    fn get(&self, frame: &[i32], out: usize) -> f64 {
        match &self.perm {
            Some(p) => p[out].map_or(0.0, |s| frame[s] as f64),
            None => self.mix[out].iter().zip(frame).map(|(w, v)| w * *v as f64).sum(),
        }
    }
}

/// A left-justified sample cut to its top `bits` bits with TPDF dither.
fn reduce(v: f64, bits: u8, state: &mut u64) -> i32 {
    let mut next = || {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 11) as f64 / (1u64 << 53) as f64
    };
    let step = (1u64 << (32 - bits)) as f64;
    let half = (1i64 << (bits - 1)) as f64;
    let x = (v / step + next() - next()).round().clamp(-half, half - 1.0);
    ((x as i64) << (32 - bits)) as i32
}

/// "2.0", "5.1", "7.1"...: FFmpeg's name for the channel layout, or a channel count.
fn layout_name(fmt: &crate::decode::PcmFormat) -> String {
    let ch = fmt.channels as usize;
    if fmt.chmap.len() == ch {
        let mask: u64 = fmt.chmap.iter().map(|c| 1u64 << (*c).clamp(0, 63)).sum();
        unsafe {
            let mut layout: ff::ffi::AVChannelLayout = std::mem::zeroed();
            if ff::ffi::av_channel_layout_from_mask(&mut layout, mask) == 0 {
                let mut buf = [0 as std::ffi::c_char; 64];
                let n = ff::ffi::av_channel_layout_describe(&layout, buf.as_mut_ptr(), buf.len());
                ff::ffi::av_channel_layout_uninit(&mut layout);
                if n > 0 {
                    let name = std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned();
                    // FFmpeg's bare channel lists ("FL+FR+...") say less than a count does.
                    if !name.contains('+') && !name.contains("channels") {
                        return match name.as_str() {
                            "mono" => "1.0".into(),
                            "stereo" => "2.0".into(),
                            "quad" => "4.0 (quad)".into(),
                            _ => name,
                        };
                    }
                }
            }
        }
    }
    format!("{ch} ch")
}

fn serve(mut conn: TcpStream, items: &Items, fetched: &Ids, unreadable: &Ids) -> Result<()> {
    // A client that sends nothing, or stops part-way through its request, is let go. Writes
    // have no timeout: a renderer pauses by not reading, for as long as it likes. When one has
    // gone, nothing answers TCP's retransmissions or window probes any more, and the system
    // ends the connection (Linux after net.ipv4.tcp_retries2, 16 to 18 minutes by default),
    // which ends the write and this thread.
    conn.set_read_timeout(Some(HEAD_TIMEOUT))?;
    let mut reader = BufReader::new(conn.try_clone()?);
    let Some(line) = head_line(&mut reader)? else { return too_large(&mut conn) };
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut range: Option<(u64, Option<u64>)> = None;
    for n in 0.. {
        let Some(line) = head_line(&mut reader)? else { return too_large(&mut conn) };
        if line.trim().is_empty() {
            break;
        }
        if n == MAX_HEADERS {
            return too_large(&mut conn);
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
            if let Some((a, b)) = v.trim().strip_prefix("bytes=").and_then(|r| r.split_once('-')) {
                if let Ok(a) = a.trim().parse() {
                    range = Some((a, b.trim().parse().ok()));
                }
            }
        }
    }
    let id = item_id(&target);
    let start = target
        .split_once('?')
        .and_then(|(_, q)| q.split('&').find_map(|kv| kv.strip_prefix("start=")))
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    let track = id.and_then(|id| items.lock().unwrap().get(&id).cloned());
    let (Some((track, delivery)), true) = (track, method == "GET" || method == "HEAD") else {
        conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    };
    let head = method == "HEAD";
    if let (Some(id), false) = (id, head) {
        fetched.lock().unwrap().insert(id);
    }
    // A track that can't be opened is barfoo's failure, not the renderer's: noted, so that the
    // format test doesn't take what the renderer does next for a verdict on the format.
    let failed = |e: anyhow::Error| {
        if let Some(id) = id {
            unreadable.lock().unwrap().insert(id);
        }
        e
    };
    match delivery {
        Delivery::Dsd51 => {
            let mut dsd = crate::dsdpad::Dsd51::open(&track.path).map_err(failed)?.ok_or_else(|| failed(anyhow::anyhow!("not 3.0, 4.0 or 5.0 DSD64")))?;
            let len = dsd.len();
            let Some((start, end)) = span(range, len) else { return unsatisfiable(&mut conn, len) };
            respond(&mut conn, "audio/dsd", range.is_some(), start, end, len)?;
            if !head && end > start {
                let mut out = std::io::BufWriter::with_capacity(1 << 16, &mut conn);
                dsd.write_range(start, end, &mut out)?;
                out.flush()?;
            }
        }
        Delivery::Dsf { last } => {
            let mut dsd = crate::dsdpad::DsfStream::open_span(&track.path, track.subtrack, last)
                .map_err(failed)?
                .ok_or_else(|| failed(anyhow::anyhow!("not a native DSD source")))?;
            dsd.spread(crate::spread::threads());
            let len = dsd.len();
            let Some((start, end)) = span(range, len) else { return unsatisfiable(&mut conn, len) };
            respond(&mut conn, "audio/dsd", range.is_some(), start, end, len)?;
            if !head && end > start {
                let mut out = std::io::BufWriter::with_capacity(1 << 16, &mut conn);
                dsd.write_range(start, end, &mut out)?;
                out.flush()?;
            }
        }
        Delivery::Original(mime) => {
            let mut file = File::open(&track.path).map_err(|e| failed(e.into()))?;
            let len = file.len().map_err(|e| failed(e.into()))?;
            let Some((start, end)) = span(range, len) else { return unsatisfiable(&mut conn, len) };
            respond(&mut conn, mime, range.is_some(), start, end, len)?;
            if !head && end > start {
                file.seek(SeekFrom::Start(start))?;
                std::io::copy(&mut file.take(end - start), &mut conn)?;
            }
        }
        Delivery::Encoded(kind) => {
            // Made as it is sent: no length known, so the body runs until the connection closes.
            let h = format!("HTTP/1.1 200 OK\r\nContent-Type: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n", kind.mime());
            conn.write_all(h.as_bytes())?;
            if !head {
                let mut out = std::io::BufWriter::with_capacity(1 << 16, &mut conn);
                crate::convert::stream(&track, start, kind, &mut out)?;
                out.flush()?;
            }
        }
        Delivery::Wav(spec) => {
            let mut dec = wav_decoder(&track, spec).map_err(failed)?;
            dec.spread(crate::spread::threads());
            let fmt = dec.fmt.clone();
            let in_ch = fmt.channels as usize;
            let mix = WavMix::new(&fmt, spec);
            let ch = mix.channels();
            let bits = wav_bits(&fmt, spec);
            // Mixed audio, and sources deeper than the WAV, are reduced with TPDF dither rather
            // than cut off. Everything else goes through as it is.
            let exact = mix.perm.is_some() && fmt.bits <= bits;
            let mut dither = 0x9e37_79b9_7f4a_7c15u64;
            let width = (bits / 8) as usize;
            let frame = ch * width;
            // The duration comes from the file, and can be far beyond any real one.
            let frames = (track.duration * fmt.rate as f64).round() as u64;
            let data_len = frames.saturating_mul(frame as u64);
            let header = wav_header(fmt.rate, ch as u16, bits as u16, mix.mask, data_len);
            let len = (header.len() as u64).saturating_add(data_len);
            let Some((start, end)) = span(range, len) else { return unsatisfiable(&mut conn, len) };
            respond(&mut conn, "audio/wav", range.is_some(), start, end, len)?;
            if head || end <= start {
                return Ok(());
            }
            let mut left = end - start;
            let hlen = header.len() as u64;
            if start < hlen {
                let part = &header[start as usize..(hlen.min(end)) as usize];
                conn.write_all(part)?;
                left -= part.len() as u64;
            }
            // Resume inside the audio: seek the decoder, then drop the partial frame.
            let data_start = start.saturating_sub(hlen);
            let mut discard = (data_start % frame as u64) as usize;
            if data_start >= frame as u64 {
                dec.seek((data_start / frame as u64) as f64 / fmt.rate as f64)?;
            }
            // Seeks land on or before the target; drop decoded frames up to the exact one.
            let mut target = Some(data_start / frame as u64);
            let mut buf = Vec::new();
            while left > 0 {
                buf.clear();
                match dec.next()? {
                    Some(chunk) => {
                        let mut drop = 0;
                        if let Some(t) = target {
                            let at = (chunk.pos * fmt.rate as f64).round() as u64;
                            drop = t.saturating_sub(at).min((chunk.data.len() / in_ch) as u64) as usize;
                            if drop < chunk.data.len() / in_ch {
                                target = None;
                            }
                        }
                        for f in chunk.data.chunks_exact(in_ch).skip(drop) {
                            for out in 0..ch {
                                let v = mix.get(f, out);
                                let v = if exact { v as i32 } else { reduce(v, bits, &mut dither) };
                                buf.extend_from_slice(&v.to_le_bytes()[4 - width..]);
                            }
                        }
                    }
                    None => buf.resize(left.min(65536) as usize, 0), // pad to the promised length
                }
                let skip = discard.min(buf.len());
                discard -= skip;
                let take = ((buf.len() - skip) as u64).min(left) as usize;
                conn.write_all(&buf[skip..skip + take])?;
                left -= take as u64;
            }
        }
    }
    Ok(())
}

/// Byte span [start, end) for an optional Range header over a body of `len` bytes. None when
/// the range starts at or past the end of the body, or ends before it starts.
fn span(range: Option<(u64, Option<u64>)>, len: u64) -> Option<(u64, u64)> {
    match range {
        Some((a, b)) if a >= len || b.is_some_and(|b| b < a) => None,
        Some((a, b)) => Some((a, b.map_or(len, |b| b.saturating_add(1)).min(len))),
        None => Some((0, len)),
    }
}

/// The answer to a Range that `span` can't satisfy.
fn unsatisfiable(conn: &mut TcpStream, len: u64) -> Result<()> {
    let h = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    conn.write_all(h.as_bytes())?;
    Ok(())
}

/// The answer to a request head with a line longer than `MAX_LINE`, or more than `MAX_HEADERS`
/// header lines.
fn too_large(conn: &mut TcpStream) -> Result<()> {
    conn.write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
    Ok(())
}

fn respond(conn: &mut TcpStream, mime: &str, partial: bool, start: u64, end: u64, len: u64) -> Result<()> {
    let status = if partial { "206 Partial Content" } else { "200 OK" };
    let mut h = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\
         transferMode.dlna.org: Streaming\r\ncontentFeatures.dlna.org: {DLNA_FEATURES}\r\nConnection: close\r\n",
        end - start
    );
    if partial {
        h += &format!("Content-Range: bytes {start}-{}/{len}\r\n", end.saturating_sub(1));
    }
    h += "\r\n";
    conn.write_all(h.as_bytes())?;
    Ok(())
}

fn wav_header(rate: u32, channels: u16, bits: u16, mask: u32, data_len: u64) -> Vec<u8> {
    let extensible = channels > 2;
    let block = channels * bits / 8;
    let data = data_len.min(u32::MAX as u64 - 100) as u32;
    let fmt_len: u32 = if extensible { 40 } else { 16 };
    let mut h = Vec::with_capacity(68);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(4 + 8 + fmt_len + 8 + data).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&fmt_len.to_le_bytes());
    h.extend_from_slice(&(if extensible { 0xfffeu16 } else { 1 }).to_le_bytes());
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * block as u32).to_le_bytes());
    h.extend_from_slice(&block.to_le_bytes());
    h.extend_from_slice(&bits.to_le_bytes());
    if extensible {
        h.extend_from_slice(&22u16.to_le_bytes());
        h.extend_from_slice(&bits.to_le_bytes());
        h.extend_from_slice(&mask.to_le_bytes());
        // KSDATAFORMAT_SUBTYPE_PCM
        h.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
    }
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(bits: u8, chmap: &[i32]) -> PcmFormat {
        PcmFormat { rate: 48_000, channels: chmap.len() as u16, bits, chmap: chmap.to_vec(), spdif: None }
    }

    #[test]
    fn wav_channels() {
        let spec = |channels| WavSpec { max_rate: 192_000, bits: 24, channels };
        // Centre first (as AAC has it) goes out in WAV order, untouched.
        let m = WavMix::new(&pcm(24, &[2, 0, 1]), spec(0));
        assert_eq!((m.mask, m.perm.clone()), (7, Some(vec![Some(1), Some(2), Some(0)])));
        assert_eq!(m.get(&[30, 10, 20], 2), 30.0);
        // 5.0 as 5.1: every channel untouched, the LFE silent.
        let m = WavMix::new(&pcm(24, &[0, 1, 2, 4, 5]), spec(6));
        assert_eq!((m.mask, m.perm), (0x3f, Some(vec![Some(0), Some(1), Some(2), None, Some(3), Some(4)])));
        // 5.1 as stereo is a real mix, which can't clip.
        let m = WavMix::new(&pcm(24, &[0, 1, 2, 3, 4, 5]), spec(2));
        assert!(m.perm.is_none() && m.channels() == 2);
        assert!(m.get(&[i32::MAX; 6], 0) <= i32::MAX as f64 + 1.0);
        assert_eq!(WavMix::new(&pcm(16, &[0, 1]), spec(2)).perm, Some(vec![Some(0), Some(1)]));
    }

    #[test]
    fn reducing_stays_close_and_in_range() {
        let mut s = 1;
        for v in [0, 1 << 20, -(1 << 24), i32::MAX, i32::MIN] {
            let r = reduce(v as f64, 16, &mut s);
            assert_eq!(r & 0xffff, 0);
            assert!((r as i64 - v as i64).abs() <= 2 << 16, "{v} became {r}");
        }
    }

    #[test]
    fn spans() {
        assert_eq!(span(None, 1000), Some((0, 1000)));
        assert_eq!(span(Some((0, None)), 1000), Some((0, 1000)));
        assert_eq!(span(Some((10, Some(19))), 1000), Some((10, 20)));
        assert_eq!(span(Some((999, Some(999))), 1000), Some((999, 1000)));
        assert_eq!(span(Some((990, Some(5000))), 1000), Some((990, 1000)));
        assert_eq!(span(Some((0, Some(u64::MAX))), 1000), Some((0, 1000)));
        // Reversed, or starting at or past the end.
        assert_eq!(span(Some((500, Some(100))), 1000), None);
        assert_eq!(span(Some((1000, None)), 1000), None);
        assert_eq!(span(Some((5000, Some(6000))), 1000), None);
        assert_eq!(span(Some((0, None)), 0), None);
    }

    /// `serve` answering `request` over a socket on 127.0.0.1: what came back, and whether
    /// `serve` was done within a few seconds.
    fn exchange(items: &Items, request: &[u8]) -> (String, bool) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let conn = listener.accept().unwrap().0;
        let (items, (done, finished)) = (items.clone(), std::sync::mpsc::channel());
        std::thread::spawn(move || {
            let _ = serve(conn, &items, &Ids::default(), &Ids::default());
            let _ = done.send(());
        });
        let _ = client.write_all(request);
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reply = Vec::new();
        let _ = client.read_to_end(&mut reply);
        (String::from_utf8_lossy(&reply).into_owned(), finished.recv_timeout(Duration::from_secs(5)).is_ok())
    }

    /// A temporary file published as track 1, sent as it is.
    fn published(name: &str, bytes: &[u8]) -> (Items, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("barfoo-httpd-{name}-{}.flac", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let track = Arc::new(Track { path: path.to_string_lossy().into_owned(), ..Default::default() });
        let items = Items::default();
        items.lock().unwrap().insert(1, (track, Delivery::Original("audio/flac")));
        (items, path)
    }

    #[test]
    fn ranges_outside_the_body_get_416() {
        let bytes: Vec<u8> = (0..1000).map(|i| b'a' + (i % 26) as u8).collect();
        let (items, path) = published("range", &bytes);
        let get = |range: &str| exchange(&items, format!("GET /t/1.flac HTTP/1.1\r\nRange: {range}\r\n\r\n").as_bytes());
        let mut replies = Vec::new();
        for range in ["bytes=1000-", "bytes=5000-6000", "bytes=500-100", "bytes=10-19", "bytes=0-18446744073709551615"] {
            replies.push(get(range));
        }
        std::fs::remove_file(&path).unwrap();
        for (reply, finished) in &replies[..3] {
            assert!(reply.starts_with("HTTP/1.1 416 ") && reply.contains("\r\nContent-Range: bytes */1000\r\n"), "{reply}");
            assert!(reply.ends_with("\r\n\r\n") && *finished, "{reply}");
        }
        // Ranges within the body get their bytes.
        let (reply, _) = &replies[3];
        assert!(reply.starts_with("HTTP/1.1 206 ") && reply.contains("\r\nContent-Range: bytes 10-19/1000\r\n"), "{reply}");
        assert!(reply.contains("\r\nContent-Length: 10\r\n") && reply.ends_with("\r\n\r\nklmnopqrst"), "{reply}");
        let (reply, _) = &replies[4];
        assert!(reply.starts_with("HTTP/1.1 206 ") && reply.contains("\r\nContent-Range: bytes 0-999/1000\r\n"), "{reply}");
        assert!(reply.ends_with(&String::from_utf8(bytes).unwrap()), "{reply}");
    }

    #[test]
    fn request_heads_over_the_limits_get_431() {
        let items = Items::default();
        let long = "a".repeat(MAX_LINE);
        for request in [
            format!("GET /t/1.flac HTTP/1.1\r\nX-Long: {long}\r\n\r\n"),
            format!("GET /{long} HTTP/1.1\r\n\r\n"),
            format!("GET /t/1.flac HTTP/1.1\r\n{}\r\n", "X-A: b\r\n".repeat(MAX_HEADERS + 1)),
        ] {
            let (reply, finished) = exchange(&items, request.as_bytes());
            assert!(reply.starts_with("HTTP/1.1 431 ") && finished, "{reply}");
        }
        // A head at the limits is answered as usual: nothing is published here.
        let at = format!("GET /t/1.flac HTTP/1.1\r\nX-Long: {}\r\n{}\r\n", &long[10..], "X-A: b\r\n".repeat(MAX_HEADERS - 1));
        let (reply, finished) = exchange(&items, at.as_bytes());
        assert!(reply.starts_with("HTTP/1.1 404 ") && finished, "{reply}");
    }

    #[test]
    fn a_client_that_stops_sending_is_let_go() {
        for request in [&b""[..], b"GET /t/1.flac HTTP/1.1\r\nHost: x\r\n"] {
            let (reply, finished) = exchange(&Items::default(), request);
            assert!(reply.is_empty() && finished, "{reply}");
        }
    }

    /// A duration as long as FFmpeg can give (i64::MAX microseconds) on 7.1 24-bit 192 kHz
    /// is a WAV of more bytes than a u64 holds.
    #[test]
    fn a_wav_beyond_u64_bytes_is_cut_to_u64_max() {
        let path = std::env::temp_dir().join(format!("barfoo-httpd-long-{}.wav", std::process::id()));
        let (rate, ch, frames) = (192_000u32, 8u32, 100u32);
        let block = ch * 3;
        let mut w = b"RIFF".to_vec();
        w.extend((36 + frames * block).to_le_bytes());
        w.extend(b"WAVEfmt ");
        for v in [16u32, 1 | ch << 16, rate, rate * block, block | 24 << 16] {
            w.extend(v.to_le_bytes());
        }
        w.extend(b"data");
        w.extend((frames * block).to_le_bytes());
        w.resize(w.len() + (frames * block) as usize, 0);
        std::fs::write(&path, w).unwrap();
        let track = Track { path: path.to_string_lossy().into_owned(), duration: i64::MAX as f64 / 1e6, ..Default::default() };
        let items = Items::default();
        items.lock().unwrap().insert(1, (Arc::new(track), Delivery::Wav(WavSpec { max_rate: rate, bits: 0, channels: 0 })));
        let (reply, finished) = exchange(&items, b"HEAD /t/1.wav HTTP/1.1\r\n\r\n");
        std::fs::remove_file(&path).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 ") && reply.contains(&format!("\r\nContent-Length: {}\r\n", u64::MAX)), "{reply}");
        assert!(finished);
    }
}
