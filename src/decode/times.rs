//! Whatever a source lacks, what it has is heard at its time: damaged and joined streams, DTS in PCM, and
//! places that are sought.

use super::*;
use crate::sacd::made as disc;

mod damaged;

struct Temp(std::path::PathBuf);

impl Temp {
    fn new(name: &str, bytes: &[u8]) -> Self {
        static MADE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("barfoo-times-{}-{n}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        Temp(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn open(&self, subtrack: u32) -> Decoder {
        init();
        Decoder::open(self.path(), subtrack).unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// All that is left, each chunk where the one before ended.
fn rest(d: &mut Decoder) -> Vec<i32> {
    let (mut all, mut at) = (Vec::new(), None);
    while let Some(c) = d.next().unwrap() {
        if let Some(at) = at {
            assert!((c.pos - at as f64).abs() < 1e-4, "a chunk at {} where {at} was next", c.pos);
        }
        at = Some(c.pos + c.data.len() as f64 / d.fmt.channels as f64 / d.fmt.rate as f64);
        all.extend(c.data);
    }
    all
}

/// As the engine opens it.
fn open_as(file: &Temp, pcm: crate::config::Resampling) -> Decoder {
    open_track(file.path(), 0, pcm)
}

fn open_track(path: &str, subtrack: u32, pcm: crate::config::Resampling) -> Decoder {
    init();
    match Stream::open_local(&Track { path: path.into(), subtrack, ..Default::default() }, &[], Output { pcm, ..Default::default() }).unwrap() {
        Stream::Pcm(d) => d,
        Stream::Spdif(_) => unreachable!(),
    }
}

/// The largest difference, of 32-bit samples.
fn apart(a: &[i32], b: &[i32]) -> u32 {
    a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0)
}

fn ffmpeg(args: &[&str]) {
    let done = crate::config::tool("ffmpeg").args(["-v", "error", "-y"]).args(args).output().unwrap();
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
}

fn wav(rate: u32, channels: u32, samples: &[i16]) -> Vec<u8> {
    let mut w = b"RIFF".to_vec();
    w.extend((36 + samples.len() as u32 * 2).to_le_bytes());
    w.extend(b"WAVEfmt ");
    for v in [16, 1 | channels << 16, rate, rate * channels * 2, channels * 2 | 16 << 16] {
        w.extend(v.to_le_bytes());
    }
    w.extend(b"data");
    w.extend((samples.len() as u32 * 2).to_le_bytes());
    samples.iter().for_each(|v| w.extend(v.to_le_bytes()));
    w
}

fn flac(rate: u32, channels: u32, samples: &[i16]) -> Vec<u8> {
    let config = crate::flac::encoder::Config::new(rate, channels, 16);
    let mut out = std::io::Cursor::new(Vec::new());
    let mut e = crate::flac::encoder::Encoder::new_seekable(&mut out, config).unwrap();
    e.write_interleaved_left_justified(&samples.iter().map(|v| (*v as i32) << 16).collect::<Vec<_>>()).unwrap();
    e.finish().unwrap();
    out.into_inner()
}

/// A stereo tone, of so many frames.
fn tone(rate: u32, hz: f64, frames: usize) -> Vec<i16> {
    (0..frames).flat_map(|i| {
        let v = (i as f64 * hz * std::f64::consts::TAU / rate as f64).sin();
        [(v * 12_000.0).round() as i16, (v * 9_000.0).round() as i16]
    }).collect()
}

/// How often the first channel comes up through nought in a second.
fn pitch(data: &[i32], channels: usize, rate: u32) -> f64 {
    let first: Vec<i32> = data.iter().step_by(channels).copied().collect();
    first.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count() as f64 * rate as f64 / first.len() as f64
}

/// A stereo SACD of this many frames, with some sectors of it gone.
fn sacd(name: &str, frames: u32, tracks: &[(u32, u32)], lost: &[(usize, std::ops::Range<usize>)]) -> Temp {
    let mut img = disc::stereo(tracks, &(tracks[0].0..tracks[0].0 + frames).map(|t| (t, disc::noise(t))).collect::<Vec<_>>());
    lost.iter().for_each(|(i, sectors)| disc::wipe(&mut img, *i, sectors.clone()));
    Temp::new(&format!("{name}.iso"), &img)
}

/// PCM frames for one of an SACD, as `Decoder::open` converts it.
fn per_frame(d: &Decoder) -> usize {
    (d.fmt.rate / 75) as usize
}

#[test]
fn an_sacds_lost_frames_are_silence_of_their_length() {
    let good = rest(&mut sacd("good", 300, &[(0, 300)], &[]).open(1));
    let cases = [("three", vec![100, 101, 102], 0..disc::EACH), ("one", vec![100], 0..disc::EACH), ("part", vec![100], 2..3), ("start", vec![0, 1], 0..disc::EACH)];
    for (name, lost, sectors) in cases {
        let file = sacd(name, 300, &[(0, 300)], &lost.iter().map(|i| (*i, sectors.clone())).collect::<Vec<_>>());
        let mut d = file.open(1);
        let (each, all) = (2 * per_frame(&d), rest(&mut d));
        assert_eq!((all.len(), d.diag.bad as usize), (good.len(), lost.len()), "{name}");
        let (from, to) = (lost[0], lost[lost.len() - 1] + 1);
        // The filters reach a little into it on both sides.
        assert!(from == 0 || all[..(from - 1) * each] == good[..(from - 1) * each], "{name}: before it");
        assert!(apart(&all[(to + 1) * each..], &good[(to + 1) * each..]) <= 512, "{name}: after it");
        // From within the hole, before it and after it.
        for frame in [from, to, from.saturating_sub(5), to + 20] {
            d.seek(frame as f64 / 75.0 + 1e-6).unwrap();
            let part = rest(&mut d);
            assert_eq!(part.len(), good.len() - frame * each, "{name} from {frame}");
            let clear = (to + 1).max(frame + 1);
            assert!(apart(&part[(clear - frame) * each..], &good[clear * each..]) <= 512, "{name} from {frame}");
        }
    }
}

#[test]
fn an_sacds_tracks_join() {
    for gap in [0, 1, 300] {
        let frames = 200 + gap;
        let file = sacd("join", frames, &[(0, 100), (100 + gap, 100)], &[]);
        let whole = rest(&mut sacd("join-whole", frames, &[(0, frames)], &[]).open(1));
        let (mut first, mut second) = (file.open(1), file.open(2));
        let each = 2 * per_frame(&first);
        let (first, second) = (rest(&mut first), rest(&mut second));
        // One frame too few in the table belongs to the track before.
        let len = if gap == 300 { 100 } else { 100 + gap as usize };
        assert_eq!((first.len(), second.len()), (len * each, 100 * each), "{gap}");
        assert!(apart(&first[..(len - 1) * each], &whole) <= 512);
        assert!(apart(&second[..99 * each], &whole[(100 + gap as usize) * each..]) <= 512, "{gap}");
    }
}

/// Files of other formats joined into one.
#[test]
fn a_stream_that_changes_its_format_plays_on() {
    let low = Temp::new("low.wav", &wav(44_100, 2, &tone(44_100, 440.0, 5 * 44_100)));
    let high = Temp::new("high.wav", &wav(48_000, 2, &tone(48_000, 440.0, 5 * 48_000)));
    let six: Vec<i16> = tone(48_000, 440.0, 5 * 48_000).chunks(2).flat_map(|f| [f[0], f[1], f[0] / 2, 0, f[1] / 4, f[1] / 4]).collect();
    let six = Temp::new("six.wav", &wav(48_000, 6, &six));
    for (name, codec, parts) in [("up.mp3", "libmp3lame", [&low, &high]), ("down.mp3", "libmp3lame", [&high, &low]), ("wide.ac3", "ac3", [&high, &six]), ("narrow.ac3", "ac3", [&six, &high])] {
        let mut joined = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let made = Temp::new(&format!("{i}-{name}"), b"");
            ffmpeg(&["-i", part.path(), "-c:a", codec, "-b:a", "320k", "-write_xing", "0", "-id3v2_version", "0", made.path()][..if codec == "ac3" { 6 } else { 10 }].iter().copied().chain([made.path()]).collect::<Vec<_>>());
            joined.extend(std::fs::read(&made.0).unwrap());
        }
        let file = Temp::new(name, &joined);
        for target in [0, 96_000] {
            init();
            let pcm = crate::config::Resampling { rate: target, ..Default::default() };
            let mut d = open_as(&file, pcm);
            let (rate, ch) = (d.fmt.rate, d.fmt.channels as usize);
            let all = rest(&mut d);
            let secs = all.len() as f64 / ch as f64 / rate as f64;
            // Encoders add a frame or two to each part.
            assert!((10.0..10.16).contains(&secs), "{name} at {rate}: {secs} s");
            let part = |from: f64, to: f64| &all[(from * rate as f64) as usize * ch..(to * rate as f64) as usize * ch];
            for (from, to) in [(0.5, 4.5), (5.5, 9.5)] {
                let hz = pitch(part(from, to), ch, rate);
                assert!((hz - 440.0).abs() < 1.0, "{name} at {rate}: {hz} Hz from {from}");
            }
            let peak = |from, to, c: usize| part(from, to).iter().skip(c).step_by(ch).map(|v| v.unsigned_abs()).max().unwrap() as f64 / 65536.0;
            // From two channels to six the others stay silent.
            if name == "narrow.ac3" {
                assert!(peak(6.0, 9.0, 0) > 11_000.0 && peak(6.0, 9.0, 2) == 0.0 && peak(1.0, 4.0, 2) > 5000.0);
            } else {
                assert!((peak(1.0, 4.0, 1) - 9_000.0).abs() < 600.0, "{}", peak(1.0, 4.0, 1));
            }
            // And back to the first of them.
            d.seek(1.0).unwrap();
            let again = rest(&mut d);
            assert!((again.len() as f64 / ch as f64 / rate as f64 - (secs - 1.0)).abs() < 0.06, "{name} at {rate}");
            assert!((pitch(&again[..3 * rate as usize * ch], ch, rate) - 440.0).abs() < 1.0);
        }
    }
}

/// How DTS is put into 16-bit PCM.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Packed {
    /// Every byte used.
    Full,
    /// Shorter frames, the rest noughts.
    Padded,
    /// 14 bits in each sample.
    Fourteen,
}

/// Six seconds of DTS as the PCM of a CD, and what FFmpeg makes of it.
fn dts_cd(how: Packed) -> (Vec<i16>, Vec<i32>) {
    let mut samples = tone(44_100, 700.0, 6 * 44_100);
    samples.iter_mut().zip(disc::noise(5).iter().cycle()).for_each(|(v, n)| *v += *n as i16);
    let source = Temp::new(&format!("dts-{how:?}.wav"), &wav(44_100, 2, &samples));
    let stream = Temp::new(&format!("dts-{how:?}.dts"), b"");
    let bits = if how == Packed::Full { "1411200" } else { "1234800" };
    ffmpeg(&["-i", source.path(), "-c:a", "dca", "-strict", "-2", "-b:a", bits, stream.path()]);
    let bytes = std::fs::read(&stream.0).unwrap();
    let word = |b: &[u8], i: usize| (b[2 * i] as i16) << 8 | b[2 * i + 1] as i16;
    let (mut pcm, mut at) = (Vec::new(), 0);
    while at < bytes.len() {
        let size = ((bytes[at + 5] as usize & 3) << 12 | (bytes[at + 6] as usize) << 4 | bytes[at + 7] as usize >> 4) + 1;
        let frame = &bytes[at..at + size];
        at += size;
        let start = pcm.len();
        if how == Packed::Fourteen {
            let (mut held, mut n) = (0u32, 0);
            for b in frame {
                (held, n) = (held << 8 | *b as u32, n + 8);
                if n >= 14 {
                    n -= 14;
                    pcm.push(((held >> n) as i16) << 2 >> 2);
                }
            }
            if n > 0 {
                pcm.push(((held << (14 - n)) as i16) << 2 >> 2);
            }
        } else {
            pcm.extend((0..size / 2).map(|i| word(frame, i)));
        }
        assert!(pcm.len() - start <= 1024 && (how != Packed::Full || pcm.len() - start == 1024), "{size}");
        pcm.resize(start + 1024, 0);
    }
    let plain = Temp::new(&format!("dts-{how:?}.raw"), b"");
    ffmpeg(&["-i", stream.path(), "-f", "s32le", plain.path()]);
    let plain: Vec<i32> = std::fs::read(&plain.0).unwrap().chunks(4).map(|b| i32::from_le_bytes(b.try_into().unwrap())).collect();
    assert_eq!(plain.len(), pcm.len());
    (pcm, plain)
}

#[test]
fn dts_in_pcm_keeps_the_time_of_the_pcm() {
    for how in [Packed::Full, Packed::Padded, Packed::Fourteen] {
        let (pcm, plain) = dts_cd(how);
        for (lead, container) in [(0, "wav"), (0, "flac"), (441, "wav"), (88_200, "flac"), (88_201, "wav")] {
            let name = format!("{how:?} in {container} after {lead}");
            let samples: Vec<i16> = vec![0; 2 * lead].into_iter().chain(pcm.iter().copied()).collect();
            let bytes = if container == "wav" { wav(44_100, 2, &samples) } else { flac(44_100, 2, &samples) };
            let file = Temp::new(&format!("lead-{how:?}-{lead}.{container}"), &bytes);
            let mut d = file.open(0);
            assert_eq!((d.codec.as_str(), d.fmt.rate, d.fmt.channels), ("dts", 44_100, 2), "{name}");
            let whole = rest(&mut d);
            assert_eq!(whole.len(), samples.len(), "{name}");
            assert!(whole[..2 * lead].iter().all(|v| *v == 0), "{name}: its start");
            // FFmpeg's own conversion rounds, this one cuts off.
            assert!(apart(&whole[2 * lead..], &plain) <= 256, "{name}: {}", apart(&whole[2 * lead..], &plain));
            let end = samples.len() / 2;
            for at in [end / 2 + 11, 1, lead / 2, lead + 100, lead.saturating_sub(300), end - 700, 3 * 44_100, 0] {
                d.seek(at as f64 / 44_100.0).unwrap();
                let part = rest(&mut d);
                assert_eq!(part.len(), whole.len() - 2 * at, "{name} from {at}");
                assert!(part == whole[2 * at..], "{name} from {at}: {}", apart(&part, &whole[2 * at..]));
            }
            // Two tracks of a cue sheet share the file with nothing lost or repeated between them.
            for border in [1.0, 2.503] {
                let mut both = Vec::new();
                for (from, to) in [(0.0, border), (border, 60.0)] {
                    let mut d = file.open(0);
                    d.set_range(from, to).unwrap();
                    both.extend(rest(&mut d));
                }
                assert!(both == whole, "{name}: cut at {border}");
            }
        }
    }
}

/// The same with a rate that isn't its own.
#[test]
fn dts_in_pcm_is_resampled_with_its_start() {
    let (pcm, _) = dts_cd(Packed::Full);
    let samples: Vec<i16> = vec![0; 88_200].into_iter().chain(pcm).collect();
    let file = Temp::new("dts-up.flac", &flac(44_100, 2, &samples));
    init();
    let pcm = crate::config::Resampling { rate: 88_200, keep_lower: false, ..Default::default() };
    let mut d = open_as(&file, pcm);
    let whole = rest(&mut d);
    assert_eq!(whole.len(), 2 * samples.len());
    assert!(whole[..170_000].iter().all(|v| v.abs() < 1 << 17));
    for at in [30_001, 200_000] {
        d.seek(at as f64 / 88_200.0).unwrap();
        let part = rest(&mut d);
        assert_eq!(part.len(), whole.len() - 2 * at);
        assert!(apart(&part, &whole[2 * at..]) <= 1 << 17, "{}", apart(&part, &whole[2 * at..]));
    }
}

/// Music can hold DTS's sync word, and whole headers that nothing follows.
#[test]
fn music_with_sync_words_is_not_dts() {
    let noise = |loud: i32| -> Vec<i16> { (0..4 * 88_200u32).map(|i| (((i.wrapping_mul(2_654_435_761) >> 16) as i32 - 32_768) * loud / 32_768) as i16).collect() };
    let mut loud = noise(20_000);
    let mut quiet = noise(300);
    for at in [1000, 1050] {
        loud[2 * at..2 * at + 2].copy_from_slice(&[32_766, -32_767]);
        quiet[2 * at..2 * at + 3].copy_from_slice(&[-300, 383, -128]);
    }
    // Headers as far apart as they should be, with nothing in them that decodes.
    let mut heads = noise(9000);
    for frame in 0..200 {
        heads[2 * (1000 + 512 * frame)..][..6].copy_from_slice(&[0x7ffe, 0x8001u16 as i16, 0xfc3cu16 as i16, 0x7ff0, 0x7ff0, 0x7ff0]);
    }
    for (name, samples) in [("loud", loud), ("quiet", quiet), ("heads", heads)] {
        for (container, bytes) in [("wav", wav(44_100, 2, &samples)), ("flac", flac(44_100, 2, &samples))] {
            let mut d = Temp::new(&format!("sync-{name}.{container}"), &bytes).open(0);
            assert_ne!(d.codec, "dts", "{name}");
            assert!(rest(&mut d).iter().map(|v| (v >> 16) as i16).eq(samples.iter().copied()), "{name} in {container}");
        }
    }
}

/// Tracks of a cue sheet that are resampled are what the unbroken sound would be.
#[test]
fn resampled_ranges_join() {
    init();
    let samples = tone(44_100, 997.0, 4 * 44_100);
    let mut files = vec![Temp::new("range.wav", &wav(44_100, 2, &samples)), Temp::new("range.flac", &flac(44_100, 2, &samples))];
    // And in packets.
    let alac = Temp::new("range.m4a", b"");
    ffmpeg(&["-i", files[0].path(), "-c:a", "alac", alac.path()]);
    files.push(alac);
    for file in &files {
        for rate in [48_000, 96_000, 88_200] {
            let pcm = crate::config::Resampling { rate, precision: 32, keep_lower: false };
            let play = |from: f64, to: f64| {
                let mut d = open_as(file, pcm);
                d.set_range(from, to).unwrap();
                rest(&mut d)
            };
            let whole = play(0.0, 60.0);
            assert_eq!(whole.len(), 2 * 4 * rate as usize);
            for cut in [1.0, 2.0 + 1.0 / 44_100.0, 1.234_567] {
                let both = [play(0.0, cut), play(cut, 60.0)].concat();
                assert_eq!(both.len(), whole.len(), "{} at {rate}, cut at {cut}", file.path());
                let most = apart(&both, &whole);
                assert!(most <= 1 << 9, "{} at {rate}, cut at {cut}: {most}", file.path());
            }
        }
    }
}

/// So are the songs of a Blu-ray, and what the converter's resampler gets of a DVD-Video's chapter has the next one's beginning.
#[test]
fn resampled_songs_join() {
    use crate::bluray::{lpcm, stream::tests as clips, units};
    init();
    let samples = tone(48_000, 997.0, 4 * 48_000);
    let clip = |from: usize| {
        let units = (0..400).map(|p| (600.0 + from as f64 + p as f64 * 0.005, lpcm::tests::packet(3, 1, 1, 2, 240, |f, c| i32::from(samples[2 * (from * 48_000 + p * 240 + f) + c]) << 16))).collect();
        clips::clip(600.0 + from as f64, 2.0, units::PCM, units)
    };
    let made = [clip(0), clip(2)];
    for (rate, max_rate) in [(44_100, None), (96_000, None), (0, Some(24_000))] {
        let play = |song: (f64, f64)| {
            let pcm = crate::config::Resampling { rate, precision: 32, keep_lower: false };
            let disc = crate::bdsrc::Disc::new(clips::disc(&made, |_| 0.0), song.0).unwrap();
            let mut d = Decoder::open_song("disc", 0, max_rate, disc, song, pcm).unwrap();
            d.resample_pcm(pcm).unwrap();
            assert_eq!(d.fmt.rate, max_rate.unwrap_or(rate));
            rest(&mut d)
        };
        let (whole, both) = (play((0.0, 4.0)), [play((0.0, 2.0)), play((2.0, 2.0))].concat());
        assert_eq!((whole.len(), both.len()), (whole.len(), 2 * 4 * max_rate.unwrap_or(rate) as usize));
        let most = apart(&both, &whole);
        assert!(most <= 1 << 9, "at {rate}, {max_rate:?}: {most}");
    }
    // Nothing of the next chapter where this one's 25000 samples end long before it.
    for (secs, length, frames) in [(0, 0.52, 24_960 + 2400), (2, 2.0, 25_000)] {
        let disc = crate::dvdv::tests::disc("join", &[(secs, &[(0, 49), (50, 99), (100, 149)])], 150);
        let mut d = Decoder::open(&disc.path(), crate::dvdv::subtrack(1, 0, 1)).unwrap();
        assert_eq!(d.widen(0.0, 44_100).unwrap(), (0, (length * 44_100.0) as u64));
        let got = rest(&mut d);
        assert_eq!(got.len(), 2 * frames);
        assert!(got.iter().step_by(2).enumerate().all(|(i, v)| *v >> 16 == i as i32 % 25_000));
    }
}

/// An SACD's track is widened by whole frames of the disc.
#[test]
fn a_widened_sacd_begins_at_its_time() {
    let file = sacd("widen", 400, &[(0, 300), (300, 100)], &[]);
    let whole = rest(&mut file.open(1));
    for secs in [0.0, 55.0 / 75.0, 1.0, 1.234_567, 2.5] {
        let mut d = file.open(1);
        let (lead, _) = d.widen(secs, 48_000).unwrap();
        let from = (((secs * 48_000.0).round() as u64 - lead) * u64::from(d.fmt.rate) / 48_000) as usize;
        let part = rest(&mut d);
        assert_eq!(part.len(), whole.len() - 2 * from, "from {secs}");
        assert!(apart(&part, &whole[2 * from..]) <= 512, "from {secs}");
    }
}

/// What a resampler outside gets begins at the time it is told, without a range too: a packet begins earlier.
#[test]
fn widened_files_begin_at_their_time() {
    init();
    let samples = tone(44_100, 997.0, 4 * 44_100);
    let source = Temp::new("widen.wav", &wav(44_100, 2, &samples));
    let alac = Temp::new("widen.m4a", b"");
    ffmpeg(&["-i", source.path(), "-c:a", "alac", alac.path()]);
    for file in [&source, &alac] {
        for secs in [0.01, 1.234_567, 3.0] {
            let mut d = file.open(0);
            let (lead, _) = d.widen(secs, 48_000).unwrap();
            let from = (secs * 48_000.0).round() as u64 - lead;
            assert_eq!(from % 160, 0);
            let part = rest(&mut d);
            assert!(part.iter().map(|v| (v >> 16) as i16).eq(samples[2 * (from as usize * 147 / 160)..].iter().copied()), "{} from {secs}", file.path());
        }
    }
}

const PACKS: usize = 300;
const EACH: usize = 502;

/// A DVD-Audio disc with a track in stereo at 48 kHz.
fn dvd_audio(name: &str, samples: &[i16]) -> crate::testing::Temp {
    use crate::dvda::tests as dvd;
    let ticks = |packs: usize| (packs * EACH) as u64 * 90_000 / 48_000;
    let mut aob = Vec::new();
    for (i, part) in samples.chunks(2 * EACH).enumerate() {
        let mut pack = dvd::lpcm_pack(ticks(i));
        pack[40..].iter_mut().zip(part.iter().flat_map(|v| v.to_be_bytes())).for_each(|(to, b)| *to = b);
        aob.extend(pack);
    }
    let mut ifo = dvd::ats_ifo(1, &[(256, &[(0, PACKS as u32 - 1)])]);
    ifo[2048 + 256 + 16 + 10..][..4].copy_from_slice(&(ticks(PACKS) as u32).to_be_bytes());
    dvd::iso(name, &dvd::image(&[("ATS_01_0.IFO", ifo.len() as u32, ifo), ("ATS_01_1.AOB", aob.len() as u32, aob)]))
}

/// DVD-Audio's packets don't bring their time to the decoder: those before the target are counted.
#[test]
fn dvd_audio_is_sought_with_a_resampler() {
    let disc = dvd_audio("sought", &tone(48_000, 440.0, PACKS * EACH));
    let mut d = open_track(&disc.path(), 10101, crate::config::Resampling { rate: 96_000, keep_lower: false, ..Default::default() });
    let whole = rest(&mut d);
    assert_eq!((d.fmt.rate, whole.len()), (96_000, 4 * PACKS * EACH));
    for at in [96_000, 200_001, 11] {
        d.seek(at as f64 / 96_000.0).unwrap();
        let part = rest(&mut d);
        // The disc's times are to 1/90000 s.
        assert!(part.len().abs_diff(whole.len() - 2 * at) <= 8, "{} from {at}", part.len());
        assert!((pitch(&part, 2, 96_000) - 440.0).abs() < 2.0, "from {at}");
    }
}

/// A seek that fails leaves everything as it was, the end of the track too.
#[test]
fn a_failed_seek_plays_on() {
    let samples: Vec<i16> = tone(44_100, 440.0, 20 * 44_100).iter().zip(disc::noise(3).iter().cycle()).map(|(v, n)| v / 2 + *n as i16 * 8).collect();
    let bytes = flac(44_100, 2, &samples);
    let file = Temp::new("failed.flac", &bytes);
    let mut d = file.open(0);
    d.set_range(2.0, 16.0).unwrap();
    let mut all = Vec::new();
    while all.len() < 2 * 10 * 44_100 {
        all.extend(d.next().unwrap().unwrap().data);
    }
    std::fs::OpenOptions::new().write(true).open(&file.0).unwrap().set_len(100).unwrap();
    assert!(d.seek(2.0).is_err());
    std::fs::OpenOptions::new().write(true).open(&file.0).unwrap().set_len(0).unwrap();
    std::fs::write(&file.0, &bytes).unwrap();
    let after = d.next().unwrap().unwrap();
    assert!((after.pos - all.len() as f64 / 88_200.0).abs() < 1e-6, "{}", after.pos);
    all.extend(after.data);
    all.extend(rest(&mut d));
    assert!(all.iter().map(|v| (v >> 16) as i16).eq(samples[2 * 2 * 44_100..2 * 16 * 44_100].iter().copied()));
}

/// A disc's reader has moved when a seek fails: it goes back, and nothing is heard twice.
#[test]
fn a_failed_seek_on_a_dvd_plays_on() {
    init();
    let noise = disc::noise(4);
    let samples: Vec<i16> = (0..2 * PACKS * EACH).map(|i| i as i16 ^ i16::from(noise[i % noise.len()])).collect();
    let image = dvd_audio("failed-seek", &samples);
    let bytes = std::fs::read(image.path()).unwrap();
    for wanted in [1, 40_001, 90_000] {
        let mut d = Decoder::open(image.path(), 10101).unwrap();
        let mut all = Vec::new();
        while all.len() < wanted {
            all.extend(d.next().unwrap().unwrap().data);
        }
        std::fs::OpenOptions::new().write(true).open(image.path()).unwrap().set_len(bytes.len() as u64 * 6 / 10).unwrap();
        assert!(d.seek(2.9).is_err());
        std::fs::write(image.path(), &bytes).unwrap();
        all.extend(rest(&mut d));
        assert_eq!(all.len(), samples.len(), "after {wanted}");
        assert!(all.iter().map(|v| (v >> 16) as i16).eq(samples.iter().copied()), "after {wanted}");
    }
}

/// Packets read are freed.
#[test]
#[cfg_attr(target_os = "macos", ignore = "has no way to ask for the memory in use")]
fn packets_do_not_pile_up() {
    // SAFETY: the counters of this process.
    #[cfg(windows)]
    fn memory() -> usize {
        #[repr(C)]
        struct Counters([u32; 2], [usize; 9]);
        #[link(name = "kernel32")]
        extern "system" {
            fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, size: u32) -> i32;
        }
        let size = std::mem::size_of::<Counters>() as u32;
        let mut c = Counters([size, 0], [0; 9]);
        assert!(unsafe { K32GetProcessMemoryInfo(-1, &mut c, size) } != 0);
        c.1[7]
    }
    #[cfg(not(windows))]
    fn memory() -> usize {
        let text = std::fs::read_to_string("/proc/self/statm").unwrap();
        text.split(' ').nth(5).unwrap().parse::<usize>().unwrap() * 4096
    }
    init();
    let source = Temp::new("pile.wav", &wav(48_000, 2, &disc::noise(1).chunks(2).cycle().take(2 * 48_000 * 30).map(|b| i16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>()));
    // Two streams, so that the packets of one are passed over.
    let file = Temp::new("pile.mka", b"");
    ffmpeg(&["-i", source.path(), "-i", source.path(), "-map", "0", "-map", "1", "-c:a", "pcm_s16le", file.path()]);
    let read = |times: usize| {
        for _ in 0..times {
            let mut input = demux::open(file.path(), Want::Audio).unwrap();
            let mut packet = demux::Packet::default();
            while input.read(&mut packet).unwrap() {}
        }
    };
    read(3);
    // 11 MB each time, of either stream. The tests beside this one take memory, too, but not each time.
    let mut more = || {
        let before = memory();
        read(20);
        memory().saturating_sub(before) >> 20
    };
    assert!((0..8).any(|_| more() < 40), "220 MB are read each time, and 40 or more were kept");
}

/// Samples of 24 bits, not alike in any channel.
fn made(channels: usize, frames: usize, bits: u32) -> Vec<i32> {
    let noise = disc::noise(9);
    (0..frames).flat_map(|i| (0..channels).map(move |c| (i, c))).map(|(i, c)| {
        let v = (i as f64 * (300.0 + 77.0 * c as f64) * std::f64::consts::TAU / 48_000.0).sin() * 0.4;
        (((v * f64::from(1 << (bits - 1))) as i32) + i32::from(noise[(i * 3 + c) % noise.len()])) << (32 - bits)
    }).collect()
}

/// The samples as a WAV of 32 bits, for FFmpeg to encode.
fn wide_wav(rate: u32, channels: u32, samples: &[i32]) -> Vec<u8> {
    let mut w = b"RIFF".to_vec();
    w.extend((36 + samples.len() as u32 * 4).to_le_bytes());
    w.extend(b"WAVEfmt ");
    for v in [16, 1 | channels << 16, rate, rate * channels * 4, channels * 4 | 32 << 16] {
        w.extend(v.to_le_bytes());
    }
    w.extend(b"data");
    w.extend((samples.len() as u32 * 4).to_le_bytes());
    samples.iter().for_each(|v| w.extend(v.to_le_bytes()));
    w
}

/// Lossless sound in packets, whoever made the file: what went in comes out, whole, from any sample on, and cut into tracks.
#[test]
fn lossless_packets_come_back() {
    // Eight and eight, as FFmpeg counts what fills up a W64's last eight bytes as sound.
    const FRAMES: usize = 100_008;
    for (channels, bits) in [(2usize, 16u32), (1, 24), (6, 24)] {
        let samples = made(channels, FRAMES, bits);
        let source = Temp::new(&format!("lossless-{channels}-{bits}.wav"), &wide_wav(48_000, channels as u32, &samples));
        let pcm = if bits == 16 { ["pcm_s16le", "pcm_s16be"] } else { ["pcm_s24le", "pcm_s24be"] };
        let deep = if bits == 16 { ["-sample_fmt", "s16"] } else { ["-sample_fmt", "s32"] };
        let planar = if bits == 16 { ["-sample_fmt", "s16p"] } else { ["-sample_fmt", "s32p"] };
        // Matroska's times are whole milliseconds.
        for (name, codec, args) in [
            ("a.m4a", "alac", &planar[..]), ("b.mka", "alac", &planar), ("c.tta", "tta", &deep), ("d.mka", "tta", &deep), ("e.mov", pcm[0], &[]), ("f.mov", pcm[1], &[]),
            ("g.mka", pcm[0], &[]), ("h.w64", pcm[0], &[]), ("i.mka", "wavpack", &planar), ("j.mka", "flac", &deep),
        ] {
            let name = format!("{channels}-{bits}-{name}");
            let file = Temp::new(&name, b"");
            let mut all = vec!["-i", source.path(), "-c:a", codec];
            // Encoders take 24 bits out of 32 when they are told.
            if bits == 24 && codec != pcm[0] && codec != pcm[1] {
                all.extend(["-bits_per_raw_sample", "24"]);
            }
            all.extend(args);
            all.extend(["-strict", "-2", file.path()]);
            ffmpeg(&all);
            let mut d = file.open(0);
            assert!(d.av.is_none(), "{name}");
            assert_eq!((d.fmt.rate, d.fmt.channels as usize, u32::from(d.fmt.bits)), (48_000, channels, bits), "{name}");
            let whole = rest(&mut d);
            // TTA's last packet in Matroska doesn't say how long it is.
            assert_eq!((whole.len() / channels, d.diag.bad), (FRAMES, 0), "{name}");
            assert!(whole == samples, "{name}");
            for at in [FRAMES / 2 + 1, 3, FRAMES - 5, 4096, 0] {
                d.seek(at as f64 / 48_000.0).unwrap();
                assert!(rest(&mut d) == samples[at * channels..], "{name} from {at}");
            }
            d.seek(60.0).unwrap();
            assert!(d.next().unwrap().is_none(), "{name}");
            let cut = 1.234_567;
            let both: Vec<i32> = [(0.0, cut), (cut, 60.0)].iter().flat_map(|(from, to)| {
                let mut d = file.open(0);
                d.set_range(*from, *to).unwrap();
                rest(&mut d)
            }).collect();
            assert!(both == samples, "{name}: cut");
            let track = probe_file(file.path()).unwrap().remove(0);
            assert_eq!((track.rate, track.channels as usize, u32::from(track.bits)), (48_000, channels, bits), "{name}");
            assert!((track.duration - FRAMES as f64 / 48_000.0).abs() < 2e-3, "{name}: {}", track.duration);
        }
    }
}

/// A packet that can't be decoded is silence as long as it is, and noted.
#[test]
fn damaged_packets_are_silence() {
    const FRAMES: usize = 96_000;
    let samples = made(2, FRAMES, 16);
    let source = Temp::new("damage.wav", &wide_wav(48_000, 2, &samples));
    for (name, codec) in [("damage.m4a", "alac"), ("damage.tta", "tta"), ("damage.mka", "alac")] {
        let file = Temp::new(name, b"");
        ffmpeg(&["-i", source.path(), "-c:a", codec, "-sample_fmt", if codec == "alac" { "s16p" } else { "s16" }, "-strict", "-2", file.path()]);
        let good = rest(&mut file.open(0));
        assert!(good == samples, "{name}");
        let mut bytes = std::fs::read(&file.0).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle..middle + 200].fill(0xff);
        std::fs::write(&file.0, bytes).unwrap();
        let mut d = file.open(0);
        let got = rest(&mut d);
        assert_eq!(got.len(), good.len(), "{name}");
        assert!((1..=2).contains(&d.diag.bad), "{name}: {}", d.diag.bad);
        let wrong: Vec<usize> = (0..got.len()).filter(|i| got[*i] != good[*i]).collect();
        let (from, to) = (wrong[0], wrong[wrong.len() - 1] + 1);
        // Two packets at most, of a second for TTA.
        assert!(to - from <= 2 * 2 * 50_200, "{name}: {}", to - from);
        // From within it, and from after it.
        for at in [(from + to) / 4, to / 2 + 10] {
            d.seek(at as f64 / 48_000.0).unwrap();
            assert!(rest(&mut d) == got[2 * at..], "{name} from {at}");
        }
    }
}

/// Lossy files begin and end with the sound that was encoded, and a seek finds the sample it names.
#[test]
fn lossy_files_are_exact() {
    const FRAMES: usize = 5 * 44_100 + 123;
    // A pitch that rises tells every place from all others.
    let samples: Vec<i16> = (0..FRAMES).flat_map(|i| {
        let t = i as f64 / 44_100.0;
        let v = ((200.0 + 150.0 * t) * t * std::f64::consts::TAU).sin();
        [(v * 12_000.0) as i16, (v * 9_000.0) as i16]
    }).collect();
    let source = Temp::new("lossy.wav", &wav(44_100, 2, &samples));
    let wide: Vec<i32> = samples.iter().map(|v| i32::from(*v) << 16).collect();
    // Without a word on its length an AC-3 file has whole frames.
    for (name, codec, whole) in [("l.mp3", "libmp3lame", false), ("l.m4a", "aac", false), ("l.ac3", "ac3", true), ("l.mka", "libmp3lame", false), ("l.wma", "wmav2", true)] {
        let file = Temp::new(name, b"");
        ffmpeg(&["-i", source.path(), "-c:a", codec, "-b:a", "256k", file.path()]);
        let mut d = file.open(0);
        assert!(d.av.is_some(), "{name}");
        let all = rest(&mut d);
        if whole {
            // FFmpeg's encoder for WMA leaves out what doesn't fill a frame.
            assert!((FRAMES - if codec == "wmav2" { 2048 } else { 0 }..FRAMES + 4096).contains(&(all.len() / 2)), "{name}: {}", all.len() / 2);
        } else {
            assert_eq!(all.len() / 2, FRAMES, "{name}");
        }
        // AC-3 has a start of its own, which nothing in the file tells.
        let lead = if codec == "ac3" { 256 } else { 0 };
        let off = |d: usize| -> f64 { (20_000..60_000).map(|i| (f64::from(all[2 * (i + d)]) - f64::from(wide[2 * i])).powi(2)).sum::<f64>() / 40_000.0 };
        let here = off(lead);
        if codec != "wmav2" {
            assert!(here.sqrt() < f64::from(400 << 16), "{name}: {}", here.sqrt() / 65536.0);
            assert!(here < off(lead + 2), "{name}");
        }
        for at in [100_001, 7, 200_000] {
            d.seek(at as f64 / 44_100.0).unwrap();
            let part = rest(&mut d);
            assert_eq!(part.len(), all.len() - 2 * at, "{name} from {at}");
            // Codecs that hold noise back or fill it in need a moment to be the same.
            let n = 20_000.min(part.len());
            assert!(apart(&part[4096..n], &all[2 * at + 4096..]) < 600 << 16, "{name} from {at}: {}", apart(&part[4096..n], &all[2 * at + 4096..]) >> 16);
        }
        let both: usize = [(0.0, 2.503), (2.503, 60.0)].iter().map(|(from, to)| {
            let mut d = file.open(0);
            d.set_range(*from, *to).unwrap();
            rest(&mut d).len()
        }).sum();
        assert_eq!(both, all.len(), "{name}: cut");
    }
}

/// DTS that goes as PCM in a WAV: with a size that isn't true, with a hole in it, and with silence behind it.
#[test]
fn dts_in_a_wav_keeps_its_time() {
    let (pcm, plain) = dts_cd(Packed::Full);
    let good = wav(44_100, 2, &pcm);
    // The sizes in the header: as if it went on, and as programs that write to a pipe leave them.
    for size in [good.len() as u32 * 3, 0, u32::MAX] {
        let mut bytes = good.clone();
        bytes[40..44].copy_from_slice(&size.to_le_bytes());
        bytes[4..8].copy_from_slice(&size.wrapping_add(36).to_le_bytes());
        let mut d = Temp::new("size.wav", &bytes).open(0);
        let whole = rest(&mut d);
        assert_eq!((d.codec.as_str(), whole.len()), ("dts", plain.len()), "{size}");
        assert!(apart(&whole, &plain) <= 256);
    }
    // PCM of another rate than the DTS in it.
    let mut d = Temp::new("rate.wav", &wav(48_000, 2, &pcm)).open(0);
    let whole = rest(&mut d);
    assert_eq!((d.fmt.rate, whole.len()), (44_100, plain.len()));
    assert!(apart(&whole, &plain) <= 256);
    let whole = rest(&mut Temp::new("good.wav", &good).open(0));
    // Ten frames are gone.
    let mut holed = pcm.clone();
    let hole = 1024 * 200..1024 * 210;
    holed[hole.clone()].fill(0);
    holed.extend(vec![0; 2 * 30_000]);
    let file = Temp::new("holed.wav", &wav(44_100, 2, &holed));
    let mut d = file.open(0);
    let got = rest(&mut d);
    assert_eq!(got.len(), holed.len());
    assert!(got[..hole.start - 1024] == whole[..hole.start - 1024]);
    assert!(got[hole.end + 2048..whole.len()] == whole[hole.end + 2048..]);
    assert!(got[hole.start + 2048..hole.end].iter().all(|v| *v == 0) && got[whole.len()..].iter().all(|v| *v == 0));
    for at in [hole.start / 2 + 1500, hole.end / 2 + 3000, whole.len() / 2 + 7] {
        d.seek(at as f64 / 44_100.0).unwrap();
        assert!(rest(&mut d) == got[2 * at..], "from {at}");
    }
}

/// An ASF file as small as can be: each of WMA Lossless' packets, and the first sample that begins in it, in one of the file's.
fn asf(shape: &crate::wmal::made::Shape, frames: usize, packets: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let guid = |v: u128| {
        let b = v.to_be_bytes();
        [b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]
    };
    let object = |id: u128, body: &[u8]| [&guid(id)[..], &(body.len() as u64 + 24).to_le_bytes(), body].concat();
    const PREROLL: u32 = 3000;
    let size = 23 + shape.block as u32;
    let play = frames as u64 * 10_000_000 / u64::from(shape.rate) + u64::from(PREROLL) * 10_000;
    let mut file = vec![0; 16 + 8 + 8];
    for v in [packets.len() as u64, play, play, PREROLL.into()] {
        file.extend(v.to_le_bytes());
    }
    [2, size, size, 1_000_000].iter().for_each(|v| file.extend(v.to_le_bytes()));
    let extra = shape.extra();
    let align = shape.block as u16;
    let format = [&0x163u16.to_le_bytes()[..], &(shape.channels as u16).to_le_bytes(), &shape.rate.to_le_bytes(), &100_000u32.to_le_bytes(),
        &align.to_le_bytes(), &(shape.bits as u16).to_le_bytes(), &(extra.len() as u16).to_le_bytes(), &extra].concat();
    let stream = [&guid(0xf8699e40_5b4d_11cf_a8fd_00805f5c442b)[..], &[0; 24], &(format.len() as u32).to_le_bytes(), &[0; 4], &1u16.to_le_bytes(), &[0; 4], &format].concat();
    let objects = [object(0x8cabdca1_a947_11cf_8ee4_00c00c205365, &file), object(0xb7dc0791_a9b7_11cf_8ee6_00c00c205365, &stream)].concat();
    let mut out = object(0x75b22630_668e_11cf_a6d9_00aa0062ce6c, &[&2u32.to_le_bytes()[..], &[1, 2], &objects].concat());
    let mut data = vec![0; 16];
    data.extend((packets.len() as u64).to_le_bytes());
    data.extend([1, 1]);
    for (i, (first, packet)) in packets.iter().enumerate() {
        let time = (*first as u64 * 1000 + u64::from(shape.rate) / 2) / u64::from(shape.rate);
        data.extend([&[0, 0x5d][..], &(time as u32).to_le_bytes(), &[0, 0, 1, i as u8], &[0; 4], &[8], &(shape.block as u32).to_le_bytes(), &(time as u32 + PREROLL).to_le_bytes()].concat());
        data.extend(packet);
        data.resize(data.len() + shape.block - packet.len(), 0);
    }
    out.extend(object(0x75b22636_668e_11cf_a6d9_00aa0062ce6c, &data));
    out
}

/// Monkey's Audio, TAK and WMA Lossless: files that no encoder at hand makes.
#[test]
fn made_lossless_files_come_back() {
    const FRAMES: usize = 200_003;
    for (channels, bits) in [(2usize, 16u32), (1, 16), (2, 24)] {
        let samples = made(channels, FRAMES, bits);
        let right: Vec<i32> = samples.iter().map(|v| v >> (32 - bits)).collect();
        let plan = |version, level| crate::ape::made::Plan { version, level, depth: bits, channels, wide: false };
        let tak = crate::tak::made::encode(&samples, channels, bits, 48_000, crate::tak::made::Way { taps: 32, parts: 2 });
        let shape = crate::wmal::made::Shape { rate: 48_000, channels, bits, mask: [4, 3][channels - 1], flags: 0x1a1, block: 12_288 };
        let wma: Vec<(usize, Vec<u8>)> = crate::wmal::made::as_windows(&samples, shape.clone(), &[(16, 12)], false)
            .into_iter().map(|p| (p.first * shape.frame(), p.data)).collect();
        for (name, bytes) in [
            ("a.ape", crate::ape::made::file(plan(3990, 2000), 48_000, &right, 20_000, &[], &[])),
            ("b.ape", crate::ape::made::file(plan(3950, 3000), 48_000, &right, 0, &[], b"tail")),
            ("c.tak", crate::tak::made::file(&tak, None, true, &[])),
            ("d.tak", crate::tak::made::file(&tak, None, false, &[])),
            ("e.wma", asf(&shape, FRAMES, &wma)),
        ] {
            let name = format!("{channels}-{bits}-{name}");
            let file = Temp::new(&name, &bytes);
            let mut d = file.open(0);
            assert!(matches!(d.src, Source::Packets(_)), "{name}");
            assert_eq!((d.fmt.rate, d.fmt.channels as usize, u32::from(d.fmt.bits)), (48_000, channels, bits), "{name}");
            let whole = rest(&mut d);
            assert_eq!((whole.len() / channels, d.diag.bad), (FRAMES, 0), "{name}");
            assert!(whole == samples, "{name}");
            for at in [FRAMES / 2 + 1, 3, FRAMES - 5, 20_000, 19_999, 151_000, 0] {
                d.seek(at as f64 / 48_000.0).unwrap();
                let (got, want) = (rest(&mut d), &samples[at * channels..]);
                let wrong = got.iter().zip(want).position(|(a, b)| a != b);
                assert!(got.len() == want.len() && wrong.is_none(), "{name} from {at}: {} of {}, wrong from {wrong:?}", got.len(), want.len());
                assert_eq!(d.diag.bad, 0, "{name} from {at}");
            }
            let cut = 1.234_567;
            let both: Vec<i32> = [(0.0, cut), (cut, 60.0)].iter().flat_map(|(from, to)| {
                let mut d = file.open(0);
                d.set_range(*from, *to).unwrap();
                rest(&mut d)
            }).collect();
            assert!(both == samples, "{name}: cut");
            let track = probe_file(file.path()).unwrap().remove(0);
            assert_eq!((track.rate, track.channels as usize, u32::from(track.bits)), (48_000, channels, bits), "{name}");
            assert!((track.duration - FRAMES as f64 / 48_000.0).abs() < 1e-3, "{name}: {}", track.duration);
            // Something wrong in the middle. All of the old file is one frame.
            if name.ends_with("b.ape") {
                continue;
            }
            let mut bytes = bytes.clone();
            let middle = bytes.len() / 2;
            bytes[middle..middle + 40].iter_mut().for_each(|b| *b ^= 0x5a);
            let file = Temp::new(&name, &bytes);
            let mut d = file.open(0);
            let got = rest(&mut d);
            assert_eq!(got.len(), samples.len(), "{name}, damaged");
            // WMA has no checksum, and doesn't always notice.
            assert!((usize::from(!name.ends_with("wma")) as u64..=12).contains(&d.diag.bad), "{name}: {}", d.diag.bad);
            let first = (0..got.len()).find(|i| got[*i] != samples[*i]).unwrap();
            let last = (0..got.len()).rfind(|i| got[*i] != samples[*i]).unwrap();
            // WMA Lossless goes on with the next packet that begins with a frame of its own.
            assert!(last - first < channels * 70_000, "{name}, damaged: {first} to {last}");
        }
    }
}

/// Lossy sound that libavcodec gives in whole numbers goes through a resampler, too, also after a seek.
#[test]
fn whole_numbers_are_sought_with_a_resampler() {
    let samples = tone(44_100, 440.0, 5 * 44_100);
    let source = Temp::new("whole.wav", &wav(44_100, 2, &samples));
    for (name, codec) in [("w.mp2", "mp2"), ("w.wav", "adpcm_ima_wav"), ("w.aiff", "pcm_mulaw")] {
        let file = Temp::new(name, b"");
        ffmpeg(&["-i", source.path(), "-c:a", codec, file.path()]);
        let mut d = open_as(&file, crate::config::Resampling { rate: 96_000, keep_lower: false, ..Default::default() });
        assert_eq!(d.fmt.rate, 96_000, "{name}");
        assert!(matches!(d.av.as_ref().unwrap().format(), Some((_, Sample::I16, _))), "{name}");
        let whole = rest(&mut d);
        assert!((5.0..5.1).contains(&(whole.len() as f64 / 192_000.0)), "{name}: {}", whole.len());
        for at in [200_001, 7, 400_000] {
            d.seek(at as f64 / 96_000.0).unwrap();
            let part = rest(&mut d);
            assert_eq!(part.len(), whole.len() - 2 * at, "{name} from {at}");
            // The dither isn't the same.
            let most = apart(&part[..part.len() - 4000], &whole[2 * at..]);
            assert!(most < 1 << 18, "{name} from {at}: {most}");
        }
    }
}

/// A TAK file with a frame of another one in it: that frame is silence as long as those of the file.
#[test]
fn a_tak_frame_of_another_format_is_silence() {
    const FRAMES: usize = 100_000;
    let way = || crate::tak::made::Way { taps: 32, parts: 2 };
    let samples = made(2, FRAMES, 16);
    let mut tak = crate::tak::made::encode(&samples, 2, 16, 48_000, way());
    tak.frames[3] = crate::tak::made::encode(&made(1, FRAMES, 16), 1, 16, 48_000, way()).frames.remove(0);
    let mut d = Temp::new("other.tak", &crate::tak::made::file(&tak, None, false, &[])).open(0);
    let got = rest(&mut d);
    let each = 2 * tak.info.frame;
    let gone = 3 * each..4 * each;
    // Its number isn't the one that belongs there either, which is noted too.
    assert_eq!(got.len(), samples.len());
    assert!((1..=2).contains(&d.diag.bad), "{}", d.diag.bad);
    assert!(got[gone.clone()].iter().all(|v| *v == 0));
    assert!(got[..gone.start] == samples[..gone.start] && got[gone.end..] == samples[gone.end..]);
}
