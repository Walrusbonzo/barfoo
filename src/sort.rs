//! Playlist sorting, after foobar2000's Sort commands and column-header clicks.
//!
//! An album is its name together with its format (codec, bits, sample rate, channels), so two
//! releases of the same album in different formats (a 16/44.1 stereo FLAC and a DSD 5.1 SACD,
//! say) sort as separate albums instead of interleaving track by track.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::track::{leading_number, Track};
#[cfg(any(test, windows, target_os = "macos"))]
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    Artist,
    /// The "Default" sort: album artist, year, file path, then album (with its format), disc
    /// and track.
    ArtistYearAlbumDiscTrack,
    Album,
    TrackNumber,
    Title,
    Path,
    Year,
    /// Any other playlist column, by its id: numbers by value, text naturally.
    Column(&'static str),
}

/// Compare text the way people expect: ignoring case, numbers by value ("2" before "10").
#[cfg(any(test, windows, target_os = "macos"))]
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let [na, nb] = [&mut a, &mut b].map(|t| std::iter::from_fn(|| t.next_if(char::is_ascii_digit)).collect::<String>());
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                a.next();
                b.next();
            }
        }
    }
}

/// The track number; tracks without one go last.
fn track_number(t: &Track) -> u32 {
    leading_number(&t.track_no).unwrap_or(u32::MAX)
}

/// The album artist, or the artist when the tags have none.
pub fn album_artist(t: &Track) -> &str {
    if t.album_artist.trim().is_empty() { &t.artist } else { &t.album_artist }
}

/// The disc number; tracks without one count as disc 1 (single-disc albums).
fn disc_number(t: &Track) -> u32 {
    leading_number(&t.disc).unwrap_or(1)
}

/// Which part of a disc image a track is in, so two parts alike in name and format don't mix:
/// a DVD-Audio title, a Blu-ray playlist's audio stream, an SACD area.
pub fn disc_part(t: &Track) -> u32 {
    // Of nearly all files the last letters tell that they aren't one.
    let last = t.path.len().checked_sub(4).map(|at| &t.path.as_bytes()[at..]);
    if !last.is_some_and(|l| l.eq_ignore_ascii_case(b".iso") || l.eq_ignore_ascii_case(b"bdmv")) {
        return 0;
    }
    match t.codec.as_str() {
        _ if !crate::metabase::is_iso(&t.path) => 0,
        // Up to 255 tracks in each area.
        "dsd" | "dst" => t.subtrack / 1000,
        _ => t.subtrack / 100,
    }
}

/// Album, then its format, then disc and track.
#[cfg(test)]
fn album_order(a: &Track, b: &Track) -> Ordering {
    natural(&a.album, &b.album)
        .then_with(|| natural(&a.codec, &b.codec))
        .then_with(|| a.bits.cmp(&b.bits))
        .then_with(|| a.rate.cmp(&b.rate))
        .then_with(|| a.channels.cmp(&b.channels))
        .then_with(|| disc_part(a).cmp(&disc_part(b)))
        .then_with(|| disc_number(a).cmp(&disc_number(b)))
        .then_with(|| track_number(a).cmp(&track_number(b)))
        .then_with(|| a.subtrack.cmp(&b.subtrack))
        .then_with(|| natural(&a.path, &b.path))
}

/// The order for a sort key, as `sort` gives it. Ties fall back to album order, so a column sort keeps albums
/// together and in track order.
#[cfg(test)]
fn compare(key: Key, a: &Track, b: &Track) -> Ordering {
    let first = match key {
        Key::Artist => natural(&a.artist, &b.artist),
        Key::ArtistYearAlbumDiscTrack => natural(album_artist(a), album_artist(b))
            .then_with(|| natural(&a.year, &b.year))
            .then_with(|| natural(&a.path, &b.path)),
        Key::Album => natural(&a.album, &b.album).then_with(|| natural(&a.artist, &b.artist)),
        Key::TrackNumber => track_number(a).cmp(&track_number(b)),
        Key::Title => natural(&a.display_title(), &b.display_title()),
        Key::Path => natural(&a.path, &b.path).then_with(|| a.subtrack.cmp(&b.subtrack)),
        Key::Year => natural(&a.year, &b.year).then_with(|| natural(&a.artist, &b.artist)),
        Key::Column(id) => {
            // NaN (a tag of "nan" parses as one) counts as no number: it compares with nothing,
            // and the sort needs a consistent order.
            let number = |t: &Track| crate::columns::number(id, t).filter(|x| !x.is_nan());
            match (number(a), number(b)) {
                (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => natural(&crate::columns::text(id, a), &crate::columns::text(id, b)),
            }
        }
    };
    first.then_with(|| album_order(a, b))
}

/// `natural`'s order as bytes to compare: text in lower case, a run of digits as its length without
/// leading zeros and then the digits, and an end lower than anything else.
fn push_text(s: &str, out: &mut Vec<u8>) {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let plain = b[i..].iter().take_while(|c| c.is_ascii() && !c.is_ascii_digit()).count();
        if plain > 0 {
            let from = out.len();
            out.extend_from_slice(&b[i..i + plain]);
            out[from..].make_ascii_lowercase();
            i += plain;
        } else if b[i].is_ascii_digit() {
            let from = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let digits = s[from..i].trim_start_matches('0');
            out.push(b'0');
            out.extend_from_slice(&(digits.len() as u32).to_be_bytes());
            out.extend_from_slice(digits.as_bytes());
        } else {
            let c = s[i..].chars().next().unwrap();
            let mut lower = c.to_lowercase();
            let mut buf = [0; 4];
            out.extend_from_slice(lower.next().unwrap_or(c).encode_utf8(&mut buf).as_bytes());
            // Only 'İ' becomes two characters: it goes after every 'i'.
            if lower.next().is_some() {
                out.push(0xff);
            }
            i += c.len_utf8();
        }
    }
    out.push(0);
}

fn push_number(n: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(&n.to_be_bytes());
}

/// The order `compare` gives, worked out once per track instead of at every comparison, onto `out`.
fn bytes(key: Key, t: &Track, out: &mut Vec<u8>) {
    match key {
        Key::Artist => push_text(&t.artist, out),
        Key::ArtistYearAlbumDiscTrack => [album_artist(t), &t.year, &t.path].iter().for_each(|s| push_text(s, out)),
        Key::Album => [&t.album, &t.artist].iter().for_each(|s| push_text(s, out)),
        Key::TrackNumber => push_number(track_number(t), out),
        Key::Title => push_text(&t.display_title(), out),
        Key::Path => {
            push_text(&t.path, out);
            push_number(t.subtrack, out);
        }
        Key::Year => [&t.year, &t.artist].iter().for_each(|s| push_text(s, out)),
        Key::Column(id) => match crate::columns::number(id, t).filter(|n| !n.is_nan()) {
            Some(n) => {
                out.push(0);
                // -0 is 0; then bits that sort as the numbers do, below zero too.
                let b = (n + 0.0).to_bits();
                out.extend_from_slice(&(if b >> 63 == 1 { !b } else { b | 1 << 63 }).to_be_bytes());
            }
            None => {
                out.push(1);
                push_text(&crate::columns::text(id, t), out);
            }
        },
    }
    // Then `album_order`.
    push_text(&t.album, out);
    push_text(&t.codec, out);
    push_number(t.bits as u32, out);
    push_number(t.rate, out);
    push_number(t.channels as u32, out);
    push_number(disc_part(t), out);
    push_number(disc_number(t), out);
    push_number(track_number(t), out);
    push_number(t.subtrack, out);
    push_text(&t.path, out);
}

/// Sort tracks in `compare`'s order (which defines it), or the other way round. Tracks that tie
/// stay as they are.
pub fn sort<T: AsRef<Track>>(key: Key, descending: bool, tracks: &mut Vec<T>) {
    // All in one piece, and where each ends.
    let mut all = Vec::with_capacity(tracks.len() * 256);
    let mut ends = vec![0];
    for t in tracks.iter() {
        bytes(key, t.as_ref(), &mut all);
        ends.push(all.len());
    }
    let whole = |i: usize| &all[ends[i]..ends[i + 1]];
    // What they all begin with, such as the folder of the music, tells nothing. The 16 bytes after it nearly always tell enough.
    let same = (1..tracks.len()).fold(ends.get(1).copied().unwrap_or(0), |n, i| whole(0)[..n].iter().zip(whole(i)).take_while(|(a, b)| a == b).count());
    let mut order: Vec<(u128, usize)> = (0..tracks.len())
        .map(|i| {
            let mut first = [0; 16];
            first.iter_mut().zip(&whole(i)[same..]).for_each(|(to, b)| *to = *b);
            (u128::from_be_bytes(first), i)
        })
        .collect();
    let compare = |a: &(u128, usize), b: &(u128, usize)| a.0.cmp(&b.0).then_with(|| whole(a.1).cmp(whole(b.1)));
    if descending {
        order.sort_by(|a, b| compare(b, a));
    } else {
        order.sort_by(compare);
    }
    let mut from: Vec<Option<T>> = tracks.drain(..).map(Some).collect();
    tracks.extend(order.into_iter().filter_map(|(_, i)| from[i].take()));
}

/// A shuffled order for Randomize.
pub fn shuffle<T>(items: &mut [T]) {
    let mut s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
    for i in (1..items.len()).rev() {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        items.swap(i, (s % (i as u64 + 1)) as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(album: &str, n: &str, codec: &str, rate: u32, ch: u16) -> Track {
        Track { album: album.into(), track_no: n.into(), codec: codec.into(), rate, channels: ch, artist: "A".into(), ..Default::default() }
    }

    /// `sort` gives exactly what `compare` does, whatever is in the tags.
    #[test]
    fn same_as_compare() {
        let words = [
            "", "a", "A", "Abba", "ABBA", "abba 2", "Abba 10", "abba 02", "a1b", "a01b", "a1", "1a", "0", "00", "007", "7", "10", "99999999999999999999999", "Émile", "émile", "Zoë", "zoe",
            "İzel", "iz", "i", "İ", "j", "ß", "ẞ", "ΟΔΟΣ", "οδος", "Björk", "björk 3", "日本", "日本 2", "🎵", " x", "!", "~", "a/b", "a:b", "a b", "3/12", "12", "x9", "x10", "-6.54 dB", "+1.2 dB", "-10 dB", "0.98",
            "1973", "1973-05-01", "D:\\Music\\1.flac", "D:\\Music\\1\\x.flac", "/d.iso", "/D.ISO", "/b/BDMV/index.bdmv", "٣", "é", "é1",
        ];
        let mut s = 0x9e3779b97f4a7c15u64;
        let mut pick = |n: usize| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % n as u64) as usize
        };
        let v: Vec<std::sync::Arc<Track>> = (0..1500)
            .map(|i| {
                let mut w = || words[pick(words.len())].to_string();
                let mut t = Track {
                    id: i, path: w(), title: w(), artist: w(), album: w(), track_no: w(), year: w(), album_artist: w(), disc: w(), codec: w(), genre: w(), composer: w(), comment: w(),
                    track_gain: w(), track_peak: w(), album_gain: w(), album_peak: w(), ..Default::default()
                };
                t.duration = [0.0, 0.5, 200.25, 1e9][pick(4)];
                t.rate = [0, 44100, 96000, 2822400][pick(4)];
                t.bits = [0, 1, 16, 24][pick(4)];
                t.channels = [1, 2, 6][pick(3)];
                t.subtrack = [0, 1, 2, 101, 102, 201, 1001][pick(7)];
                t.bitrate = [0, 320, 900][pick(3)];
                t.size = [0, 5, 1 << 40][pick(3)];
                std::sync::Arc::new(t)
            })
            .collect();
        let mut keys = vec![Key::Artist, Key::ArtistYearAlbumDiscTrack, Key::Album, Key::TrackNumber, Key::Title, Key::Path, Key::Year];
        keys.extend(crate::columns::ALL.iter().map(|c| Key::Column(c.id)));
        for key in keys {
            for descending in [false, true] {
                let mut want = v.clone();
                want.sort_by(|a, b| {
                    let o = compare(key, a, b);
                    if descending { o.reverse() } else { o }
                });
                let mut got = v.clone();
                sort(key, descending, &mut got);
                assert!(got.iter().zip(&want).all(|(a, b)| a.id == b.id), "{key:?} {descending}");
            }
        }
    }

    #[test]
    fn albums_split_by_format() {
        let mut v = vec![
            t("Moon", "2", "flac", 44100, 2),
            t("Moon", "1", "dsd", 2822400, 6),
            t("Moon", "1", "flac", 44100, 2),
            t("Moon", "2", "dsd", 2822400, 6),
            t("Moon", "10", "flac", 44100, 2),
        ];
        v.sort_by(|a, b| compare(Key::Album, a, b));
        // The sort itself, from another order.
        let mut sorted: Vec<std::sync::Arc<Track>> = v.iter().rev().cloned().map(Into::into).collect();
        sort(Key::Album, false, &mut sorted);
        assert!(sorted.iter().zip(&v).all(|(a, b)| (&a.codec, &a.track_no) == (&b.codec, &b.track_no)));
        let got: Vec<(String, String)> = v.iter().map(|t| (t.codec.clone(), t.track_no.clone())).collect();
        let want = [("dsd", "1"), ("dsd", "2"), ("flac", "1"), ("flac", "2"), ("flac", "10")];
        assert_eq!(got, want.map(|(a, b)| (a.to_string(), b.to_string())));
        assert_eq!(natural("Track 2", "track 10"), Ordering::Less);
        // Disc before track: disc 1 track 9 before disc 2 track 1.
        let mut d = vec![t("Box", "1", "flac", 44100, 2), t("Box", "9", "flac", 44100, 2)];
        d[0].disc = "2".into();
        d.sort_by(|a, b| compare(Key::ArtistYearAlbumDiscTrack, a, b));
        assert_eq!((d[0].track_no.as_str(), d[1].disc.as_str()), ("9", "2"));
    }

    #[test]
    fn nan_sorts_as_no_number() {
        // "nan" in a peak tag parses as a float; the rest are numbers, or no tag.
        let peaks = ["0.5", "nan", "0.25", "", "1.0", "NaN", "0.75", "-0.0", "0.125", "inf", "0.0", "-1"];
        let key = Key::Column("track_peak");
        let mut v: Vec<Track> = (0..64)
            .map(|i| Track { path: format!("{:02}.flac", (i * 37) % 64), track_peak: peaks[(i * 5) % peaks.len()].into(), ..Default::default() })
            .collect();
        // The sort itself gives the same.
        let mut sorted: Vec<std::sync::Arc<Track>> = v.iter().cloned().map(Into::into).collect();
        sort(key, false, &mut sorted);
        v.sort_by(|a, b| compare(key, a, b));
        assert!(sorted.iter().zip(&v).all(|(a, b)| a.path == b.path));
        let number = |t: &Track| t.track_peak.parse::<f64>().ok().filter(|x| !x.is_nan());
        let numbered = v.iter().take_while(|t| number(t).is_some()).count();
        assert_eq!(numbered, v.iter().filter(|t| number(t).is_some()).count(), "numbers first, then the rest");
        assert!(v[..numbered].windows(2).all(|w| number(&w[0]) <= number(&w[1])));
        assert!(v.windows(2).all(|w| compare(key, &w[0], &w[1]) != Ordering::Greater));
    }
}
