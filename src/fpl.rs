//! foobar2000's playlist files (.fpl). The format is binary and not documented: what is here was found by looking at such files. All numbers
//! are little-endian.
//!
//! ```text
//! 16 bytes  MAGIC
//! u32       size of the texts that follow: UTF-8, each ended by a 0. Others point at them by their distance from the first one
//! ...       the texts
//! u32       how many tracks
//! For each track:
//!   u32     flags: HAS_INFO, HAS_MORE, and others that change nothing here
//!   u32     its file, a text: "file://" and the path as Windows writes it, with nothing escaped
//!   u32     its number within the file (0 for an ordinary one)
//!   With HAS_INFO:
//!     i64, i64  the file's size and date
//!     f64       its length in seconds
//!     4 f32     ReplayGain
//!     u32       how many u32 follow: names and values of tags, then those of technical details
//!     With HAS_MORE: 64 bytes, not known what for
//! ```
//!
//! As with other playlists, tags are read from the files, not from here. Of the details only those are used that help to find a disc's track.

use crate::isoformat::Version;
use crate::m3u::List;
use crate::track::Track;
use anyhow::{bail, ensure, Context, Result};

const MAGIC: [u8; 16] = [0xe1, 0xa0, 0x9c, 0x91, 0xf8, 0x3c, 0x77, 0x42, 0x85, 0x2c, 0x3b, 0xcc, 0x14, 0x01, 0xd3, 0xf2];
const HAS_INFO: u32 = 1;
const HAS_MORE: u32 = 4;

/// A damaged file, or one made for it, may name the same long text again and again: the most tracks, bytes in a path, and bytes in all paths.
const MOST_TRACKS: u32 = 1_000_000;
const LONGEST: usize = 100_000;
const MOST_TEXT: usize = 256 << 20;

/// How far a track's length may be from what the playlist says, in seconds. On an SACD the pause before the next track may count or not.
const NEAR: f64 = 0.5;
const NEAR_SACD: f64 = 2.0;

/// Which track of a file with several is meant, and what foobar2000 knew of it (0: not known).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pick {
    pub number: u32,
    pub seconds: f64,
    pub rate: u32,
    pub channels: u16,
}

struct Entry {
    file: String,
    pick: Pick,
}

pub fn is_fpl(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".fpl")
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(n).context("the playlist file is damaged: it ends too early")?;
        self.0 = rest;
        Ok(taken)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
}

/// The text at a place, without the 0 at its end.
fn text(texts: &[u8], at: u32) -> Option<&[u8]> {
    let from = texts.get(at as usize..)?;
    let from = &from[..from.len().min(LONGEST)];
    from.iter().position(|b| *b == 0).map(|n| &from[..n])
}

/// The value of a technical detail. `info` begins with the number of tags, the number of details, and how many u32 after these three the
/// details begin: a name and a value for each.
fn detail<'a>(texts: &'a [u8], info: &[u8], name: &str) -> Option<&'a str> {
    let word = |i: usize| info.get(i.checked_mul(4)?..)?.first_chunk().map(|b| u32::from_le_bytes(*b));
    let (count, first) = (word(1)? as usize, (word(2)? as usize).checked_add(3)?);
    // No more than there is room for.
    let count = count.min(info.len() / 8);
    let at = (0..count).map(|i| first.saturating_add(2 * i)).find(|&i| word(i).and_then(|at| text(texts, at)).is_some_and(|t| t == name.as_bytes()))?;
    std::str::from_utf8(text(texts, word(at + 1)?)?).ok()
}

fn parse(raw: &[u8]) -> Result<Vec<Entry>> {
    let mut r = Reader(raw.strip_prefix(&MAGIC).context("not a playlist file of foobar2000")?);
    let size = r.u32()? as usize;
    let texts = r.take(size)?;
    let count = r.u32()?;
    ensure!(count <= MOST_TRACKS, "the playlist file is damaged, or has too many tracks ({count})");
    let (mut out, mut total) = (Vec::new(), 0);
    for n in 1..=count {
        let flags = r.u32()?;
        let Some(file) = text(texts, r.u32()?) else { bail!("the playlist file is damaged: track {n} has no file") };
        total += file.len();
        ensure!(total <= MOST_TEXT, "the playlist file is damaged, or has too much text");
        let mut pick = Pick { number: r.u32()?, ..Default::default() };
        if flags & HAS_INFO != 0 {
            r.take(16)?;
            let seconds = f64::from_le_bytes(r.take(8)?.try_into()?);
            r.take(16)?;
            let words = r.u32()? as usize;
            let info = r.take(words.checked_mul(4).context("the playlist file is damaged")?)?;
            if flags & HAS_MORE != 0 {
                r.take(64)?;
            }
            // A stream's, or one not known, is 0 or less.
            pick.seconds = if seconds.is_finite() { seconds.max(0.0) } else { 0.0 };
            if pick.number != 0 {
                pick.rate = detail(texts, info, "samplerate").and_then(|v| v.parse().ok()).unwrap_or(0);
                pick.channels = detail(texts, info, "channels").and_then(|v| v.parse().ok()).unwrap_or(0);
            }
        }
        out.push(Entry { file: String::from_utf8_lossy(file).into_owned(), pick });
    }
    Ok(out)
}

/// Read a playlist file. Beside each file that is there: which of its tracks is meant, None for an ordinary file.
pub fn read(path: &str) -> Result<(List, Vec<Option<Pick>>)> {
    let entries = parse(&crate::vfs::read_small(path)?)?;
    let mut list = List::default();
    let (mut names, mut picks) = (Vec::new(), Vec::new());
    for Entry { file, pick } in entries {
        let name = match file.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => rest.to_string(),
            Some((scheme, _)) if ["http", "https", "mms", "mmsh", "rtsp", "rtmp"].iter().any(|s| scheme.eq_ignore_ascii_case(s)) => {
                list.streams += 1;
                continue;
            }
            Some(_) => {
                list.others += 1;
                continue;
            }
            None => file,
        };
        let several = crate::metabase::is_iso(&name) || name.to_ascii_lowercase().ends_with(".cue");
        picks.push((several || pick.number != 0).then_some(pick));
        names.push(name);
    }
    let found = list.locate(crate::m3u::folder(path), names);
    let picks = picks.into_iter().zip(found).filter_map(|(pick, there)| there.then_some(pick)).collect();
    Ok((list, picks))
}

/// The tracks that are meant, in the playlist's order, out of all that a file has in all its versions. What can't be told is left out, and
/// reported.
pub fn choose(path: &str, tracks: &[Track], versions: &[Version], picks: &[Pick]) -> Vec<Track> {
    let iso = crate::metabase::is_iso(path);
    if !iso && !path.to_ascii_lowercase().ends_with(".cue") {
        return whole(path, tracks, picks);
    }
    let found: Vec<&Track> = picks.iter().filter_map(|p| if iso { on_disc(tracks, versions, p) } else { tracks.iter().find(|t| t.subtrack == p.number) }).collect();
    if found.len() < picks.len() {
        crate::errlog::report(path, &format!("{} of the {} tracks that a playlist file names here weren't found", picks.len() - found.len(), picks.len()));
    }
    let version = |t: &Track| versions.iter().position(|v| v.has(t.subtrack));
    let one = found.iter().all(|t| version(t) == version(found[0]));
    let mut out: Vec<Track> = found.iter().map(|t| (*t).clone()).collect();
    // DVD-Audio's songs are numbered through all titles that were read, and named after theirs, where nothing else tells their names.
    for t in out.iter_mut().filter(|t| t.title.starts_with("Title ") && t.title.contains(" Track ") && crate::dvdv::locate(t.subtrack).is_none()) {
        if let Some(v) = version(t) {
            let n = t.subtrack - versions[v].first + 1;
            t.track_no = n.to_string();
            if one {
                t.title = format!("Track {n}");
            }
        }
    }
    out
}

/// An ordinary file. Some of foobar2000's decoders give its only track the number 1. Else the number is that of a chapter or of a track in a
/// cue sheet inside the file, which barfoo doesn't read: the file is then added once.
fn whole(path: &str, tracks: &[Track], picks: &[Pick]) -> Vec<Track> {
    let Some(track) = tracks.first() else { return Vec::new() };
    let all = |p: &Pick| if p.seconds > 0.0 && track.duration > 0.0 { (p.seconds - track.duration).abs() <= NEAR_SACD } else { p.number <= 1 };
    let mut out = Vec::new();
    let mut parts = false;
    for p in picks {
        if all(p) {
            out.push(track.clone());
        } else if !parts {
            crate::errlog::report(path, "a playlist file names parts of it, which barfoo can't add one by one: added whole");
            out.push(track.clone());
            parts = true;
        }
    }
    out
}

/// A disc's track. foobar2000 numbers an SACD's from 1, those of the stereo area first and then the multichannel ones, whether both are in the
/// playlist or not. How it numbers other discs isn't known: there the one track counts that is as long and has the same format. So it does
/// where an SACD's number leads to one of another length.
fn on_disc<'a>(tracks: &'a [Track], versions: &[Version], pick: &Pick) -> Option<&'a Track> {
    if tracks.iter().all(|t| matches!(t.codec.as_str(), "dsd" | "dst")) {
        let stereo = tracks.iter().filter(|t| t.subtrack < 1000).count() as u32;
        let number = if pick.number <= stereo { pick.number } else { (pick.number - stereo).saturating_add(1000) };
        let near = |t: &&Track| pick.seconds <= 0.0 || (t.duration - pick.seconds).abs() <= NEAR_SACD;
        if let Some(t) = tracks.iter().find(|t| t.subtrack == number).filter(near) {
            return Some(t);
        }
    }
    if pick.seconds <= 0.0 {
        return None;
    }
    let off = |t: &Track| (t.duration - pick.seconds).abs();
    let mut like: Vec<&Track> = tracks
        .iter()
        .filter(|t| off(t) <= NEAR && (pick.rate == 0 || t.rate == pick.rate) && (pick.channels == 0 || t.channels == pick.channels))
        .collect();
    let nearest = like.iter().map(|t| off(t)).fold(f64::MAX, f64::min);
    like.retain(|t| off(t) <= nearest + 0.02);
    if like.len() > 1 {
        // The same music several times: the one that would be added with the whole disc.
        like.retain(|t| versions.iter().any(|v| v.picked && v.has(t.subtrack)));
    }
    if let [one] = like[..] { Some(one) } else { None }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Makes a playlist file as foobar2000 does.
    #[derive(Default)]
    pub(crate) struct Made {
        texts: Vec<u8>,
        tracks: Vec<u8>,
        count: u32,
    }

    impl Made {
        fn text(&mut self, t: &str) -> u32 {
            let at = self.texts.len() as u32;
            self.texts.extend(t.as_bytes());
            self.texts.push(0);
            at
        }

        fn words(&mut self, words: &[u32]) {
            self.tracks.extend(words.iter().flat_map(|w| w.to_le_bytes()));
        }

        /// A track of which nothing but its place is known.
        pub(crate) fn bare(mut self, file: &str, number: u32) -> Self {
            let file = self.text(file);
            self.words(&[0x10, file, number]);
            self.count += 1;
            self
        }

        pub(crate) fn track(mut self, file: &str, number: u32, seconds: f64, details: &[(&str, &str)], more: bool) -> Self {
            let file = self.text(file);
            self.words(&[0x11 | if more { HAS_MORE } else { 0 }, file, number, 1000, 0, 0, 0]);
            self.tracks.extend(seconds.to_le_bytes());
            self.tracks.extend([-1000f32, -1000.0, -1.0, -1.0].iter().flat_map(|g| g.to_le_bytes()));
            let (title, name) = (self.text("title"), self.text("A title"));
            // One tag: its number and name, where the values end, the value. Then the details.
            let mut info = vec![1, details.len() as u32, 4, 0, title, 1, name];
            for (name, value) in details {
                info.extend([self.text(name), self.text(value)]);
            }
            self.words(&[info.len() as u32]);
            self.words(&info);
            if more {
                self.tracks.extend([0; 64]);
            }
            self.count += 1;
            self
        }

        pub(crate) fn file(&self) -> Vec<u8> {
            [&MAGIC[..], &(self.texts.len() as u32).to_le_bytes(), &self.texts, &self.count.to_le_bytes(), &self.tracks].concat()
        }
    }

    fn sample() -> Made {
        let details = [("bitrate", "1411"), ("channels", "6"), ("samplerate", "96000")];
        Made::default()
            .track(r"file://C:\Müsic\夜\a 100%25.flac", 0, 61.5, &[], false)
            .track(r"file://C:\disc.iso", 12, 200.25, &details, true)
            .bare("http://radio.example/live", 0)
            .track(r"file://\\nas\music\b.cue", 3, f64::NAN, &[], false)
    }

    #[test]
    fn what_is_in_a_file() {
        let all = parse(&sample().file()).unwrap();
        let files: Vec<&str> = all.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(files, [r"file://C:\Müsic\夜\a 100%25.flac", r"file://C:\disc.iso", "http://radio.example/live", r"file://\\nas\music\b.cue"]);
        let pick = |number, seconds, rate, channels| Pick { number, seconds, rate, channels };
        let picks: Vec<Pick> = all.into_iter().map(|e| e.pick).collect();
        assert_eq!(picks, [pick(0, 61.5, 0, 0), pick(12, 200.25, 96000, 6), pick(0, 0.0, 0, 0), pick(3, 0.0, 0, 0)]);
        assert!(parse(&Made::default().file()).unwrap().is_empty());
        assert!(is_fpl("C:\\a.FPL") && !is_fpl("a.m3u") && !is_fpl("fpl"));
    }

    /// Cut anywhere it is an error, and no change of a byte or a number leads to a panic.
    #[test]
    fn damaged_files() {
        let whole = sample().file();
        for n in 0..whole.len() {
            assert!(parse(&whole[..n]).is_err(), "cut at {n}");
        }
        for i in 0..whole.len() {
            for to in [0, 1, 0x7f, 0x80, 0xff] {
                let mut bad = whole.clone();
                bad[i] = to;
                let _ = parse(&bad);
                bad[i..whole.len().min(i + 4)].fill(to);
                let _ = parse(&bad);
            }
        }
    }

    /// A small file that claims to be enormous, or names a long text over and over, is refused before it takes memory.
    #[test]
    fn hostile_files() {
        let with = |texts: &[u8], count: u32, tracks: &[u8]| [&MAGIC[..], &(texts.len() as u32).to_le_bytes(), texts, &count.to_le_bytes(), tracks].concat();
        let error = |raw: Vec<u8>| parse(&raw).err().unwrap().to_string();
        assert!(error(with(b"a\0", u32::MAX, &[])).contains("too many"));
        assert!(error(with(b"a\0", MOST_TRACKS, &[0; 12])).contains("ends too early"));
        assert!(error([&MAGIC[..], &[0xff; 4]].concat()).contains("ends too early"));
        // No 0 at its end, one too long, and a place outside.
        assert!(error(with(b"abc", 1, &[0; 12])).contains("no file"));
        assert!(error(with(&[vec![b'a'; LONGEST], vec![0]].concat(), 1, &[0; 12])).contains("no file"));
        assert!(error(with(b"a\0", 1, &[9; 12])).contains("no file"));
        let long = [vec![b'a'; LONGEST - 1], vec![0]].concat();
        assert!(error(with(&long, 5000, &vec![0; 5000 * 12])).contains("too much text"));
        let words = [&1u32.to_le_bytes()[..], &[0; 40 + 8], &[0xff; 4]].concat();
        assert!(parse(&with(b"a\0", 1, &words)).is_err());
        assert!(error(b"#EXTM3U\n".to_vec()).contains("not a playlist file"));
    }

    fn song(subtrack: u32, duration: f64, codec: &str, channels: u16) -> Track {
        Track { subtrack, duration, codec: codec.into(), rate: if codec == "mlp" { 96000 } else { 2_822_400 }, channels, title: format!("Title 1.{} Track {}", subtrack / 100 % 100, subtrack % 100), ..Default::default() }
    }

    fn version(first: u32, count: u32, picked: bool) -> Version {
        let format = crate::isoformat::Format { codec: "x".into(), bits: 24, rate: 96000, main: 2, lfe: 0 };
        Version { first, count, seconds: 0.0, format, lang: String::new(), programme: 1, picked }
    }

    fn numbers(tracks: &[Track], versions: &[Version], picks: &[Pick]) -> Vec<u32> {
        choose("C:/a.iso", tracks, versions, picks).iter().map(|t| t.subtrack).collect()
    }

    #[test]
    fn tracks_of_an_sacd() {
        let tracks: Vec<Track> = [(1001, 100.0, 6), (1002, 200.0, 6), (1, 101.0, 2), (2, 201.0, 2), (3, 300.0, 2)].map(|(n, s, c)| song(n, s, "dst", c)).into();
        let pick = |number, seconds| Pick { number, seconds, ..Default::default() };
        assert_eq!(numbers(&tracks, &[], &[pick(5, 200.0), pick(1, 101.0), pick(4, 0.0), pick(3, 300.5), pick(1, 101.0)]), [1002, 1, 1001, 3, 1]);
        // None has the number, or the one that has it is of another length.
        let before = crate::errlog::reported_here();
        assert_eq!(numbers(&tracks, &[], &[pick(6, 0.0), pick(0, 0.0), pick(u32::MAX, 0.0), pick(2, 300.1), pick(2, 250.0)]), [3]);
        assert_eq!(crate::errlog::reported_here(), before + 1);
        // One with a multichannel area only.
        assert_eq!(numbers(&tracks[..2], &[], &[pick(2, 200.0)]), [1002]);
    }

    /// Where numbers say nothing, length and format do.
    #[test]
    fn tracks_of_other_discs() {
        let tracks: Vec<Track> = [(10101, 100.0, 6), (10102, 200.0, 6), (10201, 100.1, 2), (10202, 200.1, 2), (10301, 100.1, 2)].map(|(n, s, c)| song(n, s, "mlp", c)).into();
        let versions = [version(10101, 2, true), version(10201, 2, true), version(10301, 1, false)];
        let pick = |seconds, channels| Pick { number: 7, seconds, rate: 96000, channels };
        assert_eq!(numbers(&tracks, &versions, &[pick(200.1, 2), pick(100.1, 2), pick(100.0, 6)]), [10202, 10201, 10101]);
        assert_eq!(numbers(&tracks, &versions, &[pick(150.0, 2), pick(0.0, 2), pick(100.0, 1)]), [0; 0]);
        let stereo = choose("a.iso", &tracks, &versions, &[pick(200.1, 2)]);
        assert_eq!((stereo[0].title.as_str(), stereo[0].track_no.as_str()), ("Track 2", "2"));
    }

    /// BARFOO_FPL=<file>: what a real one names, beside the tracks that are added for it.
    #[test]
    #[ignore]
    fn real_playlist() {
        let path = std::env::var("BARFOO_FPL").unwrap();
        let entries = parse(&crate::vfs::read_small(&path).unwrap()).unwrap();
        let (list, picks) = read(&path).unwrap();
        println!("{} tracks, {} found; {:?}", entries.len(), list.found.len(), list.problem());
        let wanted: Vec<_> = list.found.iter().zip(picks).map(|(p, pick)| (p.to_string_lossy().into_owned(), pick.unwrap_or_default())).collect();
        let added: Vec<Track> = crate::scan::wanted(&[path.into()]).iter().flat_map(|w| w.probe().inspect_err(|e| println!("{}: {e:#}", w.path)).unwrap_or_default()).collect();
        for (i, (file, pick)) in wanted.iter().enumerate() {
            match added.get(i) {
                Some(t) => println!("{}: {} {:.3} {} -> {} {:.3} {} {} {}", i + 1, pick.number, pick.seconds, pick.channels, t.subtrack, t.duration, t.channels, t.track_no, t.title),
                None => println!("{}: {} {:.3} -> nothing", i + 1, pick.number, pick.seconds),
            }
            assert!(added.get(i).is_none_or(|t| t.path == *file || file.to_lowercase().ends_with(".cue")), "{file}");
        }
        assert_eq!(added.len(), wanted.len());
    }

    #[test]
    fn parts_of_an_ordinary_file() {
        let tracks = [song(0, 300.0, "flac", 2)];
        let pick = |number, seconds| Pick { number, seconds, ..Default::default() };
        let count = |picks: &[Pick]| (choose("a.flac", &tracks, &[], picks).len(), crate::errlog::reported_here());
        let before = crate::errlog::reported_here();
        assert_eq!(count(&[pick(1, 300.0), pick(1, 0.0)]), (2, before));
        assert_eq!(count(&[pick(1, 100.0), pick(2, 100.0), pick(3, 100.0)]), (1, before + 1));
    }
}
