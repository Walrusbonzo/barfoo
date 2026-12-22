//! FLAC for the decoder: files read by barfoo's own FLAC decoder (`flac`, a port of libFLAC),
//! here or on a share. FLAC inside another container (Ogg, Matroska, MP4) goes through the same
//! decoder: FFmpeg takes the container apart, and its packets, which are FLAC frames, are put
//! back together as a plain FLAC stream.

use crate::decode::PcmFormat;
use crate::flac::decoder::{BlockInfo, Decoder, FrameError, FrameErrorKind, Justify, Options};
use crate::flac::{Error, MetadataBlock, Picture};
use crate::vfs::File;
use anyhow::{anyhow, Context, Result};
use ffmpeg_next as ff;
use std::io::Read;

/// Is this a FLAC file by its name?
pub fn is_flac(path: &str) -> bool {
    path.len() >= 5 && path.as_bytes()[path.len() - 5..].eq_ignore_ascii_case(b".flac")
}

/// A container's FLAC stream as a plain one: the marker and stream info, then every frame.
struct Packets {
    ictx: ff::format::context::Input,
    stream: usize,
    /// The marker and the stream info block, which a decoder has to see first.
    head: Vec<u8>,
    /// What is being handed out, and how much of it has been.
    buf: Vec<u8>,
    at: usize,
}

impl Packets {
    fn new(ictx: ff::format::context::Input, stream: usize) -> Result<Self> {
        let par = ictx.stream(stream).context("no such stream")?.parameters();
        let extra = unsafe {
            let p = par.as_ptr();
            if (*p).extradata.is_null() { &[][..] } else { std::slice::from_raw_parts((*p).extradata, (*p).extradata_size.max(0) as usize) }
        };
        // The stream info alone, or with the marker and its block header before it.
        let info = if extra.starts_with(b"fLaC") { extra.get(8..42) } else { extra.get(..34) };
        let info = info.context("the container holds no FLAC stream info")?;
        let head = [&b"fLaC\x80\x00\x00\x22"[..], info].concat();
        Ok(Packets { ictx, stream, buf: head.clone(), head, at: 0 })
    }

    /// Go back to handing out the head, for a new decoder.
    fn restart(&mut self) {
        self.buf.clone_from(&self.head);
        self.at = 0;
    }
}

impl Read for Packets {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.buf.len() {
            let mut pkt = ff::Packet::empty();
            match pkt.read(&mut self.ictx) {
                Ok(()) if pkt.stream() == self.stream => {
                    self.buf.clear();
                    self.buf.extend_from_slice(pkt.data().unwrap_or_default());
                    self.at = 0;
                }
                Ok(()) => {}
                Err(ff::Error::Eof) => return Ok(0),
                Err(e) => return Err(std::io::Error::other(e)),
            }
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

enum Stream {
    File(Box<Decoder<File>>),
    /// None only when a seek failed half way.
    Packets(Option<Box<Decoder<Packets>>>),
}

pub struct Flac {
    stream: Stream,
    /// The format everything is delivered in: the first block's, once that is read (the stream
    /// info can be wrong).
    pub fmt: PcmFormat,
    mask: Option<u32>,
    /// Samples per channel by the stream info; 0 when it doesn't say, or in a container, where
    /// it may be the length of a longer stream this one was cut from.
    total: u64,
    /// A container's own length, in seconds.
    length: Option<f64>,
    /// The number the stream's first sample has: not 0 in a stream cut from a longer one.
    first: Option<u64>,
    /// The block last read, interleaved and left-justified, and where it starts.
    pub data: Vec<i32>,
    at: u64,
    /// A seek went to the end or past it: there is nothing more to read.
    ended: bool,
    damage: Vec<FrameError>,
}

/// FFmpeg's channel ids for FLAC's channels, from the channel mask when it fits them, else the
/// order the format lays down for that many.
fn channel_order(channels: u32, mask: Option<u32>) -> Vec<i32> {
    if let Some(m) = mask.filter(|m| m.count_ones() == channels && m >> 18 == 0) {
        return (0..18).filter(|i| m >> i & 1 == 1).collect();
    }
    let order: &[i32] = match channels {
        1 => &[2],
        2 => &[0, 1],
        3 => &[0, 1, 2],
        4 => &[0, 1, 4, 5],
        5 => &[0, 1, 2, 9, 10],
        6 => &[0, 1, 2, 3, 9, 10],
        7 => &[0, 1, 2, 3, 8, 9, 10],
        _ => &[0, 1, 2, 3, 4, 5, 9, 10],
    };
    order.to_vec()
}

fn format(rate: u32, channels: u32, bits: u32, mask: Option<u32>) -> PcmFormat {
    let bits = match bits {
        0..=16 => 16,
        17..=24 => 24,
        _ => 32,
    };
    PcmFormat { rate, channels: channels as u16, bits, chmap: channel_order(channels, mask), spdif: None }
}

impl Flac {
    /// Open a FLAC file. None when it isn't one, whatever its name says.
    pub fn open(path: &str) -> Result<Option<Self>> {
        let file = File::open(path).with_context(|| format!("open {path}"))?;
        match Decoder::new(file) {
            Ok(d) => Ok(Some(Self::file(d))),
            Err(Error::NotFlac) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("open {path}")),
        }
    }

    /// Open a file FFmpeg found to be plain FLAC, though it may lack the marker and stream info
    /// at its start (cut from a longer one, or with other data before it).
    pub fn open_bare(path: &str) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {path}"))?;
        let options = Options { allow_missing_header: true, ..Options::default() };
        Ok(Self::file(Decoder::with_options(file, options).with_context(|| format!("open {path}"))?))
    }

    fn file(d: Decoder<File>) -> Self {
        let (info, mask) = (d.stream_info().clone(), d.channel_mask());
        Self::new(Stream::File(Box::new(d)), info.sample_rate, info.channels, info.bits_per_sample, info.total_samples, mask)
    }

    /// The FLAC stream `stream` of a container FFmpeg has opened.
    pub fn contained(ictx: ff::format::context::Input, stream: usize) -> Result<Self> {
        let par = ictx.stream(stream).context("no such stream")?.parameters();
        // The container's own layout, or the channel mask among its tags, as FFmpeg read them.
        let mask = unsafe {
            let layout = &(*par.as_ptr()).ch_layout;
            (layout.order == ff::ffi::AVChannelOrder::AV_CHANNEL_ORDER_NATIVE).then(|| u32::try_from(layout.u.mask).ok()).flatten()
        };
        let length = Some(ictx.duration()).filter(|d| *d > 0).map(|d| d as f64 / ff::ffi::AV_TIME_BASE as f64);
        let d = Decoder::new(Packets::new(ictx, stream)?)?;
        let info = d.stream_info().clone();
        let new = Self::new(Stream::Packets(Some(Box::new(d))), info.sample_rate, info.channels, info.bits_per_sample, 0, mask);
        Ok(Flac { length, ..new })
    }

    fn new(stream: Stream, rate: u32, channels: u32, bits: u32, total: u64, mask: Option<u32>) -> Self {
        Flac { stream, fmt: format(rate, channels, bits, mask), mask, total, length: None, first: None, data: Vec::new(), at: 0, ended: false, damage: Vec::new() }
    }

    /// Length in seconds, when the file says.
    pub fn duration(&self) -> Option<f64> {
        self.length.or((self.total > 0 && self.fmt.rate > 0).then(|| self.total as f64 / self.fmt.rate as f64))
    }

    fn seconds(&self, sample: u64) -> f64 {
        sample.saturating_sub(self.first.unwrap_or(0)) as f64 / self.fmt.rate.max(1) as f64
    }

    /// Where the block in `data` starts, in seconds.
    pub fn at(&self) -> f64 {
        self.seconds(self.at)
    }

    /// Read the next block into `data`. False at the end of the stream.
    pub fn read(&mut self) -> Result<bool> {
        self.data.clear();
        if self.ended {
            return Ok(false);
        }
        let (got, mut errors) = match &mut self.stream {
            Stream::File(d) => (d.read_interleaved(&mut self.data, Justify::Left), d.take_errors()),
            Stream::Packets(Some(d)) => (d.read_interleaved(&mut self.data, Justify::Left), d.take_errors()),
            Stream::Packets(None) => return Err(anyhow!("the stream was lost in a seek")),
        };
        // Bytes after the last frame, such as an ID3v1 tag, are no damage to the audio.
        let (total, last) = (self.total, matches!(got, Ok(None)));
        errors.retain(|e| e.kind != FrameErrorKind::BadMetadata && !(e.kind == FrameErrorKind::LostSync && if total > 0 { e.sample >= total } else { last }));
        self.damage.append(&mut errors);
        let Some(block) = got? else { return Ok(false) };
        if self.first.is_none() {
            // A stream that doesn't give its length may be cut from a longer one.
            self.first = Some(if self.total > 0 { 0 } else { block.first_sample });
            self.fmt = format(block.sample_rate, block.channels, block.bits_per_sample, self.mask);
        }
        self.at = block.first_sample;
        self.fit(block);
        Ok(true)
    }

    /// A stream may change its number of channels on the way; what is delivered may not.
    fn fit(&mut self, block: BlockInfo) {
        let (from, to) = (block.channels as usize, self.fmt.channels as usize);
        if from != to && from > 0 {
            let mut out = vec![0i32; self.data.len() / from * to];
            for (o, i) in out.chunks_exact_mut(to).zip(self.data.chunks_exact(from)) {
                let n = from.min(to);
                o[..n].copy_from_slice(&i[..n]);
            }
            self.data = out;
        }
    }

    /// Where damage was passed over since the last call, in seconds: one place for each, however
    /// many things were wrong there.
    pub fn damage(&mut self) -> Vec<f64> {
        let mut places: Vec<u64> = std::mem::take(&mut self.damage).iter().map(|e| e.sample).collect();
        places.dedup();
        places.into_iter().map(|s| self.seconds(s)).collect()
    }

    /// Go to `secs`: a file's next block starts exactly there, a container's holds it.
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        let sample = (secs.max(0.0) * self.fmt.rate as f64).round() as u64;
        self.data.clear();
        self.ended = self.total > 0 && sample >= self.total;
        if self.ended {
            return Ok(());
        }
        match &mut self.stream {
            Stream::File(d) => d.seek(sample + self.first.unwrap_or(0))?,
            Stream::Packets(slot) => {
                let mut p = slot.take().context("the stream was lost in a seek")?.into_inner();
                let (tb, start) = p.ictx.stream(p.stream).map_or((0.0, 0), |s| (f64::from(s.time_base()), s.start_time()));
                let start = if start == ff::ffi::AV_NOPTS_VALUE { 0.0 } else { start as f64 * tb };
                let ts = ((secs.max(0.0) + start) * ff::ffi::AV_TIME_BASE as f64) as i64;
                let sought = p.ictx.seek(ts, ..ts + 1);
                // A new decoder either way: this one's state is gone.
                p.restart();
                *slot = Some(Box::new(Decoder::new(p)?));
                sought?;
            }
        }
        Ok(())
    }
}

/// What a FLAC file says about itself ahead of its audio.
pub struct Info {
    pub rate: u32,
    pub channels: u16,
    pub bits: u8,
    /// Seconds; 0 when the file doesn't say.
    pub duration: f64,
    /// Its tags, by the names FFmpeg gives those of other formats (`track`, `album_artist`...).
    pub tags: Vec<(String, String)>,
    pub pictures: Vec<Picture>,
}

/// Read a FLAC file's details, tags and pictures. None when it isn't plain FLAC, whatever its
/// name says.
pub fn info(path: &str) -> Result<Option<Info>> {
    let file = File::open(path).with_context(|| format!("open {path}"))?;
    let d = match Decoder::new(file) {
        Ok(d) => d,
        Err(Error::NotFlac) => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("open {path}")),
    };
    let s = d.stream_info();
    let duration = if s.sample_rate > 0 { s.total_samples as f64 / s.sample_rate as f64 } else { 0.0 };
    let tags = d.tags().map(|t| named(&t.comments)).unwrap_or_default();
    let pictures = d.metadata().iter().filter_map(|b| if let MetadataBlock::Picture(p) = b { Some(p.clone()) } else { None }).collect();
    Ok(Some(Info { rate: s.sample_rate, channels: s.channels as u16, bits: s.bits_per_sample as u8, duration, tags, pictures }))
}

/// Vorbis comments as barfoo reads tags from FFmpeg for other formats, so that a file says the
/// same here as it would there: repeated ones joined with ';', empty ones and chapter marks left
/// out, and FFmpeg's names for the fields that have one.
fn named(comments: &[String]) -> Vec<(String, String)> {
    let mut joined: Vec<(String, String)> = Vec::new();
    for c in comments {
        let Some((k, v)) = c.split_once('=') else { continue };
        let k = k.to_lowercase();
        let chapter = k.strip_prefix("chapter").is_some_and(|r| r.len() >= 3 && r.as_bytes()[..3].iter().all(u8::is_ascii_digit) && matches!(&r[3..], "" | "name"));
        if k.is_empty() || v.is_empty() || chapter {
            continue;
        }
        match joined.iter_mut().find(|(j, _)| *j == k) {
            Some((_, all)) => {
                all.push(';');
                all.push_str(v);
            }
            None => joined.push((k, v.to_string())),
        }
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in joined {
        let k = match k.as_str() {
            "albumartist" => "album_artist".to_string(),
            "tracknumber" => "track".to_string(),
            "discnumber" => "disc".to_string(),
            "description" => "comment".to_string(),
            _ => k,
        };
        // Two spellings of one field: the later one counts.
        match out.iter_mut().find(|(o, _)| *o == k) {
            Some(o) => o.1 = v,
            None => out.push((k, v)),
        }
    }
    out
}

/// Samples as an FFmpeg frame, which is what its resampler takes.
pub fn frame(data: &[i32], channels: u16, rate: u32) -> ff::frame::Audio {
    use ff::format::sample::{Sample, Type};
    let layout = ff::ChannelLayout::default(channels as i32);
    let n = data.len() / channels.max(1) as usize;
    // An empty frame has no buffer, only the format.
    let mut f = ff::frame::Audio::empty();
    f.set_format(Sample::I32(Type::Packed));
    f.set_channel_layout(layout);
    if n > 0 {
        f = ff::frame::Audio::new(Sample::I32(Type::Packed), n, ff::ChannelLayout::default(channels as i32));
        for (to, v) in f.data_mut(0).chunks_exact_mut(4).zip(data) {
            to.copy_from_slice(&v.to_ne_bytes());
        }
    }
    f.set_rate(rate);
    f
}

#[cfg(test)]
mod tests {
    #[test]
    fn comments_read_as_ffmpeg_names_them() {
        let c = |v: &[&str]| super::named(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let own = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        assert_eq!(
            c(&["ARTIST=A", "artist=B", "ALBUMARTIST=C", "TrackNumber=3", "DISCNUMBER=1", "TITLE=", "no sign", "=x", "NOTE=a=b"]),
            own(&[("artist", "A;B"), ("album_artist", "C"), ("track", "3"), ("disc", "1"), ("note", "a=b")])
        );
        // Chapter marks are no tags; of two spellings of one field the later one counts.
        assert_eq!(c(&["CHAPTER001=00:00:00.000", "CHAPTER001NAME=One", "CHAPTERS=2"]), own(&[("chapters", "2")]));
        assert_eq!(c(&["COMMENT=a", "DESCRIPTION=b"]), own(&[("comment", "b")]));
    }
}
