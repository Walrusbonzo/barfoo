//! A track's DSD as it is, not turned into PCM: from SACD images, DSF, DFF and WavPack files, with
//! DST unpacked. The converter reads it to keep DSD as DSD.
use crate::decode::open_input;
use crate::dst::DstFrames;
use crate::sacd::{self, TrackFrames};
use crate::track::Track;
use anyhow::{Context, Result};
use ffmpeg_next as ff;
use std::collections::VecDeque;

enum Source {
    Sacd { frames: TrackFrames, next: u32, end: u32 },
    File { ictx: ff::format::context::Input, stream: usize, how: How },
    WavPack(Box<crate::wavpack::Decoder>),
}

/// How a file's packets hold their bytes.
#[derive(Clone, Copy, PartialEq)]
enum How {
    /// `lsb`: the first sample is in the lowest bit. `planar`: one channel after the other.
    Plain { lsb: bool, planar: bool },
    Dst,
}

/// A piece of the source.
enum Piece {
    Dsd(Vec<u8>),
    Dst(Vec<u8>),
    /// It should be there, and can't be read.
    Missing,
}

pub struct Dsd {
    src: Source,
    dst: Option<DstFrames>,
    /// Unpacked and not given out yet; None for a frame that won't unpack.
    ahead: VecDeque<Option<Vec<u8>>>,
    /// Bytes a second for each channel: an eighth of the DSD rate.
    pub rate: u32,
    pub channels: usize,
    /// FFmpeg's channel ids.
    pub chmap: Vec<i32>,
    /// Bytes of each channel still to pass over, and to give.
    skip: u64,
    left: Option<u64>,
    /// For the decode-problem log.
    label: String,
    bad: u64,
    /// Bytes of each channel read so far.
    read: u64,
    /// Where the track begins, counted the same way.
    from: u64,
    /// How many a file says it has.
    length: Option<u64>,
}

impl Dsd {
    /// None when the track isn't DSD.
    pub fn open(t: &Track) -> Result<Option<Self>> {
        let path = t.path.as_str();
        let lower = path.to_ascii_lowercase();
        let (src, dst, rate, chmap) = if lower.ends_with(".iso") {
            let Ok(disc) = sacd::open_disc(path) else { return Ok(None) };
            let (area, track) = disc.locate(t.subtrack)?;
            let ch = area.channels as usize;
            let chmap: &[i32] = match ch {
                1 => &[2],
                2 => &[0, 1],
                3 => &[0, 1, 2],
                4 => &[0, 1, 4, 5],
                5 => &[0, 1, 2, 4, 5],
                6 => &[0, 1, 2, 3, 4, 5],
                _ => return Ok(None),
            };
            let rate = area.dsd_rate / 8;
            let dst = area.dst.then(|| DstFrames::new(ch, (rate / sacd::FRAMES_PER_SEC) as usize));
            let src = Source::Sacd { frames: TrackFrames::new(path, area, track)?, next: track.start, end: track.start + track.frames };
            (src, dst, rate, chmap.to_vec())
        } else if lower.ends_with(".wv") {
            match crate::wavpack::Decoder::open(path)? {
                Some(w) if w.is_dsd => {
                    let (rate, chmap) = (w.fmt.rate, w.fmt.chmap.clone());
                    (Source::WavPack(Box::new(w)), None, rate, chmap)
                }
                _ => return Ok(None),
            }
        } else if lower.ends_with(".dsf") || lower.ends_with(".dff") {
            let (ictx, stream) = open_input(path)?;
            let par = ictx.stream(stream).context("no audio")?.parameters();
            let how = match par.id() {
                ff::codec::Id::DSD_LSBF => How::Plain { lsb: true, planar: false },
                ff::codec::Id::DSD_LSBF_PLANAR => How::Plain { lsb: true, planar: true },
                ff::codec::Id::DSD_MSBF => How::Plain { lsb: false, planar: false },
                ff::codec::Id::DSD_MSBF_PLANAR => How::Plain { lsb: false, planar: true },
                ff::codec::Id::DST => How::Dst,
                _ => return Ok(None),
            };
            // SAFETY: the parameters are the open file's.
            let (rate, mut chmap) = unsafe {
                let p = par.as_ptr();
                let layout = &(*p).ch_layout;
                let ids = (0..layout.nb_channels as u32).map(|i| ff::ffi::av_channel_layout_channel_from_index(layout, i) as i32);
                ((*p).sample_rate as u32, ids.collect::<Vec<_>>())
            };
            // DSD's surround speakers are the back ones, as an SACD's are here; FFmpeg takes
            // some for side ones.
            if !chmap.contains(&4) && !chmap.contains(&5) {
                for id in &mut chmap {
                    *id = match *id {
                        9 => 4,
                        10 => 5,
                        id => id,
                    };
                }
            }
            if chmap.is_empty() || how == How::Dst && chmap.len() > 6 {
                return Ok(None);
            }
            let dst = (how == How::Dst).then(|| DstFrames::new(chmap.len(), (rate / sacd::FRAMES_PER_SEC) as usize));
            (Source::File { ictx, stream, how }, dst, rate, chmap)
        } else {
            return Ok(None);
        };
        // Rounded to whole bytes, so that tracks that meet share none.
        let at = |seconds: f64| (seconds * rate as f64).round() as u64;
        let left = (t.end > t.start).then(|| at(t.end) - at(t.start));
        let label = crate::errlog::source(path, t.subtrack);
        let length = match &src {
            Source::File { ictx, .. } => crate::decode::length_of(ictx).map(at),
            _ => None,
        };
        Ok(Some(Self { src, dst, ahead: VecDeque::new(), rate, channels: chmap.len(), chmap, skip: at(t.start), left, label, bad: 0, read: 0, from: at(t.start), length }))
    }

    fn piece(&mut self) -> Result<Option<Piece>> {
        Ok(Some(match &mut self.src {
            Source::Sacd { next, end, .. } if *next >= *end => return Ok(None),
            Source::Sacd { frames, next, .. } => {
                *next += 1;
                match frames.frame_at(*next - 1)? {
                    Some(f) if self.dst.is_some() => Piece::Dst(f.data),
                    Some(mut f) => {
                        // One that was cut short keeps its time.
                        let whole = (self.rate / sacd::FRAMES_PER_SEC) as usize * self.channels;
                        f.data.resize(whole, crate::wavpack::DSD_SILENCE);
                        Piece::Dsd(f.data)
                    }
                    None => Piece::Missing,
                }
            }
            Source::WavPack(w) => {
                let more = w.read()?;
                self.bad += w.damage().len() as u64;
                if !more {
                    return Ok(None);
                }
                Piece::Dsd(std::mem::take(&mut w.dsd))
            }
            Source::File { ictx, stream, how } => {
                let mut packet = ff::Packet::empty();
                loop {
                    match packet.read(ictx) {
                        Ok(()) if packet.stream() == *stream => break,
                        Ok(()) => {}
                        Err(ff::Error::Eof) => return Ok(None),
                        Err(e) => return Err(e.into()),
                    }
                }
                let data = packet.data().unwrap_or(&[]);
                let ch = self.channels;
                let frames = data.len() / ch;
                match *how {
                    How::Dst => Piece::Dst(data.to_vec()),
                    How::Plain { lsb, planar } => {
                        let mut out = vec![0; frames * ch];
                        for (c, plane) in data.chunks_exact(frames.max(1)).take(ch).enumerate().filter(|_| planar) {
                            for (out, &b) in out.iter_mut().skip(c).step_by(ch).zip(plane) {
                                *out = b;
                            }
                        }
                        if !planar {
                            out.copy_from_slice(&data[..frames * ch]);
                        }
                        if lsb {
                            out.iter_mut().for_each(|b| *b = b.reverse_bits());
                        }
                        Piece::Dsd(out)
                    }
                }
            }
        }))
    }

    /// The file has no more: tell the log when it should have had.
    fn check_end(&mut self) {
        if let Some(length) = self.length.take().map(|l| self.left.map_or(l, |left| l.min(self.read + left))) {
            let secs = |n: u64| n as f64 / self.rate as f64;
            if self.read + (self.rate as u64) < length {
                crate::errlog::report(&self.label, &crate::errlog::early_end(secs(self.read), secs(length), secs(self.from)));
            }
        }
    }

    /// The next stretch: bytes of the channels in turn, the first sample in the highest bit.
    pub fn next(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if self.left == Some(0) {
                return Ok(None);
            }
            if self.ahead.is_empty() {
                // Several DST frames at once are faster.
                let mut pieces = Vec::new();
                let most = self.dst.as_ref().map_or(1, |d| d.at_once());
                while pieces.len() < most {
                    let Some(piece) = self.piece()? else { break };
                    // Those to be passed over needn't be unpacked.
                    let frame = self.dst.as_ref().map_or(0, |d| d.frame_bytes() / self.channels) as u64;
                    if frame > 0 && self.skip >= frame {
                        self.skip -= frame;
                        self.read += frame;
                        continue;
                    }
                    pieces.push(piece);
                }
                if pieces.is_empty() {
                    self.check_end();
                    return Ok(None);
                }
                let packed: Vec<&[u8]> = pieces.iter().filter_map(|p| if let Piece::Dst(d) = p { Some(&d[..]) } else { None }).collect();
                let mut unpacked = self.dst.as_mut().map(|d| d.decode(&packed)).unwrap_or_default().into_iter();
                self.ahead.extend(pieces.into_iter().map(|p| match p {
                    Piece::Dsd(data) => Some(data),
                    Piece::Dst(_) => unpacked.next().and_then(|u| u.ok()),
                    Piece::Missing => None,
                }));
            }
            let Some(piece) = self.ahead.pop_front() else { return Ok(None) };
            let mut data = piece.unwrap_or_else(|| {
                self.bad += 1;
                vec![crate::wavpack::DSD_SILENCE; (self.rate / sacd::FRAMES_PER_SEC) as usize * self.channels]
            });
            let frames = (data.len() / self.channels) as u64;
            self.read += frames;
            let skip = self.skip.min(frames);
            self.skip -= skip;
            let keep = self.left.map_or(frames - skip, |l| l.min(frames - skip));
            if let Some(left) = &mut self.left {
                *left -= keep;
            }
            data.truncate((skip + keep) as usize * self.channels);
            data.drain(..skip as usize * self.channels);
            if !data.is_empty() {
                return Ok(Some(data));
            }
        }
    }
}

impl Drop for Dsd {
    fn drop(&mut self) {
        if self.bad > 0 {
            let s = if self.bad == 1 { "" } else { "s" };
            crate::errlog::report(&self.label, &format!("{} damaged part{s} of the DSD couldn't be read or unpacked and became silence", self.bad));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new(name: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!("barfoo-dsdsrc-{}-{name}", std::process::id()));
            std::fs::write(&path, bytes).unwrap();
            Temp(path)
        }
        /// All its DSD between two times (0 and 0: the whole), and the reader.
        fn read(&self, start: f64, end: f64) -> (Dsd, Vec<u8>) {
            crate::decode::init();
            let t = Track { path: self.0.to_string_lossy().into_owned(), start, end, ..Default::default() };
            let mut d = Dsd::open(&t).unwrap().expect("DSD");
            let mut all = Vec::new();
            while let Some(data) = d.next().unwrap() {
                all.extend(data);
            }
            (d, all)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    const RATE: u32 = 352_800;
    const FRAME: usize = 4704;

    fn noise(len: usize) -> Vec<u8> {
        (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect()
    }
    fn dff(channels: &[&[u8; 4]], compression: &[u8; 4], sound: &[u8]) -> Vec<u8> {
        let chunk = |id: &[u8; 4], body: &[u8]| {
            let mut c = [&id[..], &(body.len() as u64).to_be_bytes(), body].concat();
            c.resize(c.len().next_multiple_of(2), 0);
            c
        };
        let ids = [&(channels.len() as u16).to_be_bytes()[..], &channels.iter().map(|c| &c[..]).collect::<Vec<_>>().concat()].concat();
        let prop = [
            &b"SND "[..],
            &chunk(b"FS  ", &(RATE * 8).to_be_bytes()),
            &chunk(b"CHNL", &ids),
            &chunk(b"CMPR", &[&compression[..], b"\x03DSD"].concat()),
        ]
        .concat();
        chunk(b"FRM8", &[&b"DSD "[..], &chunk(b"FVER", &[1, 5, 0, 0]), &chunk(b"PROP", &prop), sound].concat())
    }
    fn plain(data: &[u8]) -> Vec<u8> {
        let mut c = [&b"DSD "[..], &(data.len() as u64).to_be_bytes(), data].concat();
        c.resize(c.len().next_multiple_of(2), 0);
        c
    }

    #[test]
    fn dff_and_parts_of_it() {
        let data = noise(100_001 * 2);
        let file = Temp::new("plain.dff", &dff(&[b"SLFT", b"SRGT"], b"DSD ", &plain(&data)));
        let (d, all) = file.read(0.0, 0.0);
        assert_eq!((d.rate, &d.chmap[..]), (RATE, &[0, 1][..]));
        assert!(all == data);
        // Tracks of a cue sheet: together they are the whole, each byte once.
        let cuts = [0.0, 0.07, 0.123_456, 0.2, 0.0];
        let mut joined = Vec::new();
        for (i, w) in cuts.windows(2).enumerate() {
            let end = if i == 3 { 1.0 } else { w[1] };
            joined.extend(file.read(w[0], end).1);
        }
        assert!(joined == data);
        // Surrounds are the back ones, whatever FFmpeg calls them.
        let data = noise(30_000 * 5);
        let ids = [b"MLFT", b"MRGT", b"C   ", b"LS  ", b"RS  "];
        let (d, all) = Temp::new("five.dff", &dff(&ids, b"DSD ", &plain(&data))).read(0.0, 0.0);
        assert_eq!(d.chmap, [0, 1, 2, 4, 5]);
        assert!(all == data);
    }

    #[test]
    fn dsf_without_its_padding() {
        let (data, len) = (noise(10_001 * 2), 10_001usize);
        let mut sound = Vec::new();
        for group in data.chunks(4096 * 2) {
            for c in 0..2 {
                let mut block: Vec<u8> = group.iter().skip(c).step_by(2).map(|b| b.reverse_bits()).collect();
                block.resize(4096, 0);
                sound.extend(block);
            }
        }
        let mut f = b"DSD ".to_vec();
        for v in [28, 92 + sound.len() as u64, 0] {
            f.extend(v.to_le_bytes());
        }
        f.extend(b"fmt ");
        f.extend(52u64.to_le_bytes());
        for v in [1, 0, 2, 2, RATE * 8, 1] {
            f.extend(v.to_le_bytes());
        }
        f.extend((len as u64 * 8).to_le_bytes());
        f.extend([4096u32.to_le_bytes(), [0; 4]].concat());
        f.extend(b"data");
        f.extend((12 + sound.len() as u64).to_le_bytes());
        f.extend(&sound);
        let (d, all) = Temp::new("plain.dsf", &f).read(0.0, 0.0);
        assert_eq!((d.rate, &d.chmap[..]), (RATE, &[0, 1][..]));
        assert!(all == data, "{} {}", all.len(), data.len());
    }

    #[test]
    fn dst_is_unpacked() {
        // Frames stored as they are, which DST allows, and one that is damaged.
        let data = noise(20 * FRAME * 2);
        let mut sound = [&b"FRTE"[..], &6u64.to_be_bytes(), &20u32.to_be_bytes(), &75u16.to_be_bytes()].concat();
        for (i, frame) in data.chunks(FRAME * 2).enumerate() {
            let body = if i == 11 { vec![0xff; 9] } else { [&[0][..], frame].concat() };
            sound.extend([&b"DSTF"[..], &(body.len() as u64).to_be_bytes(), &body].concat());
            sound.resize(sound.len().next_multiple_of(2), 0);
        }
        let sound = [&b"DST "[..], &(sound.len() as u64).to_be_bytes(), &sound].concat();
        let file = Temp::new("packed.dff", &dff(&[b"SLFT", b"SRGT"], b"DST ", &sound));
        let mut expected = data.clone();
        expected[11 * FRAME * 2..12 * FRAME * 2].fill(crate::wavpack::DSD_SILENCE);
        let (d, all) = file.read(0.0, 0.0);
        assert_eq!(d.bad, 1);
        assert!(all == expected, "{}", all.len());
        let (_, part) = file.read(0.1, 0.21);
        assert!(part == expected[35_280 * 2..74_088 * 2]);
    }

    #[test]
    fn pcm_is_left_alone() {
        let t = Track { path: "/nowhere/x.flac".into(), ..Default::default() };
        assert!(Dsd::open(&t).unwrap().is_none());
    }

    /// A DFF holding these DST frames.
    fn dst_file(ids: &[&[u8; 4]], freq: u32, frames: &[Vec<u8>]) -> Vec<u8> {
        let mut sound = [&b"FRTE"[..], &6u64.to_be_bytes(), &(frames.len() as u32).to_be_bytes(), &75u16.to_be_bytes()].concat();
        for body in frames {
            sound.extend([&b"DSTF"[..], &(body.len() as u64).to_be_bytes(), body, &[0][..body.len() % 2]].concat());
        }
        let sound = [&b"DST "[..], &(sound.len() as u64).to_be_bytes(), &sound].concat();
        let mut f = dff(ids, b"DST ", &sound);
        let at = f.windows(4).position(|w| w == b"FS  ").unwrap() + 12;
        f[at..at + 4].copy_from_slice(&freq.to_be_bytes());
        f
    }

    /// DST in a DFF plays as the same DSD does in a plain one, from the start and after a seek.
    #[test]
    fn dst_files_play_as_plain_ones() {
        crate::decode::init();
        let ids = [b"SLFT", b"SRGT"];
        let frames = crate::dst::tests::frames(2, 40);
        let mut dst = DstFrames::new(2, FRAME);
        let bits: Vec<u8> = dst.decode(&frames).into_iter().flat_map(|f| f.unwrap_or_else(|_| vec![crate::wavpack::DSD_SILENCE; 2 * FRAME])).collect();
        let packed = Temp::new("dst-packed.dff", &dst_file(&ids, RATE * 8, &frames));
        let plain = Temp::new("dst-plain.dff", &dff(&ids, b"DSD ", &plain(&bits)));
        let play = |f: &Temp, from: f64| {
            let mut d = crate::decode::Decoder::open(f.0.to_str().unwrap(), 0).unwrap();
            if from > 0.0 {
                d.seek(from).unwrap();
            }
            let mut all = Vec::new();
            while let Some(c) = d.next().unwrap() {
                all.extend(c.data);
            }
            all
        };
        let whole = play(&packed, 0.0);
        assert!(whole.iter().any(|v| *v != 0) && whole == play(&plain, 0.0));
        // The end is the whole's, but for the conversion's filters: they start anew, and round a
        // little differently.
        for (file, name) in [(&packed, "DST"), (&plain, "plain")] {
            let end = play(file, 0.2);
            let same = &whole[whole.len() - end.len()..];
            assert!(end.len().abs_diff(whole.len() * 5 / 8) <= 2 * FRAME, "{name}: {}", end.len());
            let most = end.iter().zip(same).skip(4000).map(|(a, b)| a.abs_diff(*b) >> 8).max();
            assert!(most <= Some(1), "{name}: {most:?}");
        }
    }

    /// Any number of threads plays the same, from the start and after a seek. One frame is damaged.
    #[test]
    fn threads_change_nothing() {
        crate::decode::init();
        let ids = [b"MLFT", b"MRGT", b"C   ", b"LFE ", b"LS  ", b"RS  "];
        let mut frames = crate::dst::tests::frames(6, 30);
        frames[13] = vec![0xff; 9];
        let packed = Temp::new("dst-threads.dff", &dst_file(&ids, RATE * 8, &frames));
        let plain = Temp::new("dsd-threads.dff", &dff(&ids, b"DSD ", &plain(&noise(30 * FRAME * 6))));
        let five = Temp::new("dsd-threads-5.dff", &dff(&[ids[0], ids[1], ids[2], ids[4], ids[5]], b"DSD ", &self::plain(&noise(30 * FRAME * 5))));
        for file in [&packed, &plain, &five] {
            let play = |threads: usize| {
                let mut d = crate::decode::Decoder::open(file.0.to_str().unwrap(), 0).unwrap();
                d.spread(threads);
                let mut all = Vec::new();
                for from in [None, Some(0.25), Some(0.1)] {
                    if let Some(secs) = from {
                        d.seek(secs).unwrap();
                    }
                    while let Some(c) = d.next().unwrap() {
                        all.extend(c.data);
                    }
                }
                all
            };
            let one = play(1);
            assert!(one.iter().any(|v| *v != 0));
            for threads in 2..=5 {
                assert!(play(threads) == one, "{threads} threads");
            }
        }
        // The unpacking alone: vector code or not, the threads give what one decoder does.
        let mut alone = crate::dst::DstDecoder::new(6, FRAME);
        let mut spread = DstFrames::new(6, FRAME);
        spread.spread(4);
        for (frame, got) in frames.iter().zip(spread.decode(&frames)) {
            let mut out = vec![0; alone.frame_bytes()];
            let ok = alone.decode(frame, &mut out).is_ok();
            assert_eq!(ok, got.is_ok());
            assert!(!ok || got.unwrap() == out);
        }
    }

    /// More channels than DST has, or a rate too low for it, is refused or an error, and no more.
    #[test]
    fn impossible_dst_files() {
        let frames = vec![[&[0x80][..], &[0x55; 9]].concat(); 20];
        let seven = Temp::new("dst-seven.dff", &dst_file(&[b"SLFT", b"SRGT", b"C   ", b"LFE ", b"LS  ", b"RS  ", b"X   "], RATE * 8, &frames));
        let t = Track { path: seven.0.to_str().unwrap().into(), ..Default::default() };
        assert!(Dsd::open(&t).unwrap().is_none());
        let slow = Temp::new("dst-slow.dff", &dst_file(&[b"SLFT", b"SRGT"], 48_000, &frames));
        let (d, _) = slow.read(0.0, 0.0);
        assert!(d.bad > 0);
    }
}
