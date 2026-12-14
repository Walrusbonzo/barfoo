//! Minimal HTTP server that feeds tracks to a DLNA renderer. Formats the renderer accepts are
//! served as the original file (bit-identical by definition); everything else is decoded and
//! streamed as WAV at the source's rate, depth and channel count.

use crate::decode::Decoder;
use crate::track::Track;
use anyhow::Result;
use ffmpeg_next as ff;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const DLNA_FEATURES: &str = "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// MIME type when the renderer can take the file as it is. Both the container and the codec
/// inside it must be ones the renderer plays (an .m4a holding E-AC3 is not).
fn native_mime(track: &Track) -> Option<&'static str> {
    if track.subtrack != 0 || std::env::var("BARFOO_DLNA_FORCE_WAV").is_ok_and(|v| v == "1") {
        return None;
    }
    let ext = track.path.rsplit('.').next()?.to_ascii_lowercase();
    let codec = track.codec.as_str();
    let (ch, rate, bits) = (track.channels, track.rate, track.bits);
    // Limits below are what the renderer barfoo was tested with played correctly; anything
    // outside them is decoded and sent as WAV, which it played up to 7.1 and 192 kHz.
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

#[derive(Clone, Copy)]
enum Delivery {
    /// The file as it is, with this MIME type.
    Original(&'static str),
    /// 5.0 DSD64 presented as 5.1 DSF with a silent LFE (still native DSD).
    Dsd51,
    /// SACD ISO track or DST-compressed DFF, sent as native DSD in a DSF built on the fly;
    /// for an SACD, running on to track `last` of the same area.
    Dsf { last: u32 },
    /// Decoded and streamed as WAV.
    Wav,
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
fn disguised_dts(track: &Track) -> bool {
    track.bits == 16
        && track.channels == 2
        && matches!(track.rate, 44100 | 48000)
        && Decoder::open(&track.path, 0).is_ok_and(|d| d.codec == "dts" && track.codec != "dts")
}

/// Published tracks, with whether each is sent as its original file.
type Items = Arc<Mutex<HashMap<u64, (Arc<Track>, Delivery)>>>;

pub struct Server {
    pub port: u16,
    items: Items,
    next_id: AtomicU64,
}

impl Server {
    pub fn start(port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port)).or_else(|_| TcpListener::bind(("0.0.0.0", 0)))?;
        let port = listener.local_addr()?.port();
        let items: Items = Arc::default();
        let shared = items.clone();
        std::thread::Builder::new().name("httpd".into()).spawn(move || {
            for conn in listener.incoming().flatten() {
                let items = shared.clone();
                std::thread::spawn(move || {
                    let _ = serve(conn, &items);
                });
            }
        })?;
        Ok(Server { port, items, next_id: AtomicU64::new(1) })
    }

    /// Make a track fetchable. Only published tracks can be requested; nothing else on disk.
    pub fn publish(&self, track: &Arc<Track>) -> Published {
        self.publish_span(track, track.subtrack)
    }

    /// Like `publish`, but an SACD track sent as native DSD runs on through track `last` of the
    /// same area in one DSF (the renderer pauses between DSD files; one file plays seamlessly).
    pub fn publish_span(&self, track: &Arc<Track>, last: u32) -> Published {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut delivery = native_mime(track).map(Delivery::Original).unwrap_or(Delivery::Wav);
        let ext = track.path.rsplit('.').next().unwrap_or("bin").to_ascii_lowercase();
        // A DTS-CD rip looks like ordinary 16-bit stereo PCM; sent as-is it plays as noise.
        if matches!(delivery, Delivery::Original(_)) && disguised_dts(track) {
            delivery = Delivery::Wav;
        }
        // 3.0, 4.0 and 5.0 DSD64 play on the renderer only when presented as 5.1.
        if track.subtrack == 0
            && (3..=5).contains(&track.channels)
            && matches!(ext.as_str(), "dsf" | "dff")
            && crate::dsdpad::Dsd51::open(&track.path).is_ok_and(|d| d.is_some())
        {
            delivery = Delivery::Dsd51;
        }
        // SACD ISO tracks and DST-compressed DFF files: unpacked to plain DSD, not to PCM.
        let mut dsf_channels = None;
        if (ext == "iso" || (ext == "dff" && track.codec == "dst"))
            && crate::config::DLNA_NATIVE_DSD
            && crate::dsdpad::DsfStream::open(&track.path, track.subtrack).ok().flatten().inspect(|d| dsf_channels = Some(d.channels())).is_some()
        {
            let last = if ext == "iso" && last > track.subtrack { last } else { track.subtrack };
            delivery = Delivery::Dsf { last };
        }
        let mut items = self.items.lock().unwrap();
        items.retain(|k, _| *k + 32 > id);
        items.insert(id, (track.clone(), delivery));
        let (path, mime, how) = match delivery {
            Delivery::Original(mime) => (format!("/t/{id}.{ext}"), mime, "original file"),
            Delivery::Dsd51 => (format!("/t/{id}.dsf"), "audio/dsd", "native DSD, padded to 5.1"),
            Delivery::Dsf { .. } => (format!("/t/{id}.dsf"), "audio/dsd", "native DSD"),
            Delivery::Wav => (format!("/t/{id}.wav"), "audio/wav", "decoded to WAV"),
            Delivery::Encoded(kind) => (format!("/t/{id}.{}", kind.ext()), kind.mime(), "encoded"),
        };
        let how = match delivery {
            Delivery::Wav => match wav_format(track) {
                Ok(f) => format!("{how} | {} Hz | {} bit | {}", f.rate, wav_bits(&f), layout_name(&f)),
                Err(_) => how.to_string(),
            },
            // DSD built into a DSF on the fly (from an SACD image or a DST file).
            Delivery::Dsf { .. } => {
                let what = if track.codec == "dst" { "DST unpacked to plain DSD, sent as DSF" } else { "native DSD, sent as DSF" };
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
        items.retain(|k, _| *k + 32 > id);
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

/// "2.0", "5.1", or "5.1 (from 5.0, silent LFE)" when channels were added for the renderer.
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

/// The decoder a track's WAV is made from.
fn wav_decoder(track: &Track) -> Result<Decoder> {
    let mut dec = Decoder::open_limited(&track.path, track.subtrack, Some(crate::config::DLNA_MAX_RATE))?;
    dec.set_range(track.start, track.end)?;
    Ok(dec)
}

/// The format a track's WAV will have (for the status line, before the renderer asks).
fn wav_format(track: &Track) -> Result<crate::decode::PcmFormat> {
    Ok(Decoder::open_limited(&track.path, track.subtrack, Some(crate::config::DLNA_MAX_RATE))?.fmt.clone())
}

/// Sample size in the WAV: 32-bit only arises from lossy codecs decoded in float; 24 bits
/// carries all of it that matters and is what renderers accept.
fn wav_bits(fmt: &crate::decode::PcmFormat) -> u8 {
    fmt.bits.min(24)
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

fn serve(mut conn: TcpStream, items: &Items) -> Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut range: Option<(u64, Option<u64>)> = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
            if let Some((a, b)) = v.trim().strip_prefix("bytes=").and_then(|r| r.split_once('-')) {
                if let Ok(a) = a.trim().parse() {
                    range = Some((a, b.trim().parse().ok()));
                }
            }
        }
    }
    let id = target.strip_prefix("/t/").and_then(|s| s.split('.').next()).and_then(|s| s.parse::<u64>().ok());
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
    match delivery {
        Delivery::Dsd51 => {
            let mut dsd = crate::dsdpad::Dsd51::open(&track.path)?.ok_or_else(|| anyhow::anyhow!("not 5.0 DSD"))?;
            let len = dsd.len();
            let (start, end) = span(range, len);
            respond(&mut conn, "audio/dsd", range.is_some(), start, end, len)?;
            if !head && end > start {
                let mut out = std::io::BufWriter::with_capacity(1 << 16, &mut conn);
                dsd.write_range(start, end, &mut out)?;
                out.flush()?;
            }
        }
        Delivery::Dsf { last } => {
            let mut dsd = crate::dsdpad::DsfStream::open_span(&track.path, track.subtrack, last)?
                .ok_or_else(|| anyhow::anyhow!("not a native DSD source"))?;
            let len = dsd.len();
            let (start, end) = span(range, len);
            respond(&mut conn, "audio/dsd", range.is_some(), start, end, len)?;
            if !head && end > start {
                let mut out = std::io::BufWriter::with_capacity(1 << 16, &mut conn);
                dsd.write_range(start, end, &mut out)?;
                out.flush()?;
            }
        }
        Delivery::Original(mime) => {
            let mut file = File::open(&track.path)?;
            let len = file.metadata()?.len();
            let (start, end) = span(range, len);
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
        Delivery::Wav => {
            let mut dec = wav_decoder(&track)?;
            let fmt = dec.fmt.clone();
            let ch = fmt.channels as usize;
            let bits = wav_bits(&fmt);
            // Genuine 32-bit sources are reduced with TPDF dither rather than cut off.
            let mut dither = (fmt.bits == 32).then_some(0x9e37_79b9_7f4a_7c15u64);
            let width = (bits / 8) as usize;
            let frame = ch * width;
            // WAV wants channels in speaker-mask order; build the permutation from ours.
            let mut order: Vec<usize> = (0..ch).collect();
            if fmt.chmap.len() == ch {
                order.sort_by_key(|i| fmt.chmap[*i]);
            }
            let mask: u32 = if fmt.chmap.len() == ch { fmt.chmap.iter().map(|c| 1u32 << (*c).clamp(0, 17)).sum() } else { 0 };
            let frames = (track.duration * fmt.rate as f64).round() as u64;
            let header = wav_header(fmt.rate, ch as u16, bits as u16, mask, frames * frame as u64);
            let len = header.len() as u64 + frames * frame as u64;
            let (start, end) = span(range, len);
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
                            drop = (t.saturating_sub(at) as usize).min(chunk.data.len() / ch);
                            if drop < chunk.data.len() / ch {
                                target = None;
                            }
                        }
                        for f in chunk.data.chunks_exact(ch).skip(drop) {
                            for src in &order {
                                let v = match dither.as_mut() {
                                    Some(state) => crate::decode::tpdf24(f[*src], state),
                                    None => f[*src],
                                };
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

/// Byte span [start, end) for an optional Range header over a body of `len` bytes.
fn span(range: Option<(u64, Option<u64>)>, len: u64) -> (u64, u64) {
    match range {
        Some((a, b)) => (a.min(len), b.map(|b| b + 1).unwrap_or(len).min(len)),
        None => (0, len),
    }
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
