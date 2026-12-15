//! The playlist columns that can be shown: foobar2000's standard set plus format and
//! ReplayGain columns. Chosen by right-clicking the column headings.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::track::{fmt_time, Track};

pub struct Column {
    pub id: &'static str,
    pub title: &'static str,
    /// Fixed width in pixels; 0 = share the spare width.
    pub width: i32,
    pub right: bool,
}

const fn col(id: &'static str, title: &'static str, width: i32, right: bool) -> Column {
    Column { id, title, width, right }
}

/// In the order they appear, left to right, when shown.
pub const ALL: &[Column] = &[
    col("album_art", "Album Art", 120, false),
    col("artist", "Artist", 0, false),
    col("album_artist", "Album Artist", 0, false),
    col("track_artist", "Track Artist", 0, false),
    col("artist_album", "Artist - Album", 0, false),
    col("year", "Year", 70, false),
    col("album", "Album", 0, false),
    col("disc", "Disc", 50, true),
    col("track", "Track", 70, true),
    col("disc_track", "Disc/Track", 90, true),
    col("title", "Title", 0, false),
    col("title_artist", "Title / Track Artist", 0, false),
    col("genre", "Genre", 110, false),
    col("composer", "Composer", 0, false),
    col("comment", "Comment", 0, false),
    col("duration", "Duration", 90, true),
    col("codec", "Codec", 90, false),
    col("bitrate", "Bitrate", 90, true),
    col("bits", "Bits", 60, true),
    col("rate", "Hz", 100, true),
    col("channels", "Ch", 50, true),
    col("track_gain", "Track Gain", 100, true),
    col("track_peak", "Track Peak", 100, true),
    col("album_gain", "Album Gain", 100, true),
    col("album_peak", "Album Peak", 100, true),
    col("filename", "File Name", 0, false),
    col("path", "File Path", 0, false),
    col("size", "File Size", 90, true),
];

/// Shown until a different choice is made.
pub const DEFAULT: &[&str] = &["artist", "year", "album", "track", "title", "duration", "codec", "bits", "rate", "channels"];

fn album_artist(t: &Track) -> &str {
    if t.album_artist.trim().is_empty() { &t.artist } else { &t.album_artist }
}

/// The track's artist when it differs from the album artist (a guest on a compilation).
fn track_artist(t: &Track) -> &str {
    if !t.album_artist.trim().is_empty() && t.artist != t.album_artist { &t.artist } else { "" }
}

fn size_text(bytes: u64) -> String {
    match bytes {
        0 => String::new(),
        b if b >= 1 << 30 => format!("{:.2} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b => format!("{} KB", b.div_ceil(1024)),
    }
}

/// What a column shows for a track.
pub fn text(id: &str, t: &Track) -> String {
    match id {
        "artist" => t.artist.clone(),
        "album_artist" => album_artist(t).to_string(),
        "track_artist" => track_artist(t).to_string(),
        "artist_album" => match (album_artist(t), t.album.as_str()) {
            ("", a) | (a, "") => a.to_string(),
            (ar, al) => format!("{ar} - {al}"),
        },
        "year" => t.year.chars().take(4).collect(),
        "album" => t.album.clone(),
        "disc" => t.disc.clone(),
        "track" => t.track_no.clone(),
        "disc_track" => match (t.disc.as_str(), t.track_no.as_str()) {
            ("", n) => n.to_string(),
            (d, n) => format!("{d}.{n}"),
        },
        "title" => t.display_title(),
        "title_artist" => match track_artist(t) {
            "" => t.display_title(),
            a => format!("{} // {a}", t.display_title()),
        },
        "genre" => t.genre.clone(),
        "composer" => t.composer.clone(),
        "comment" => t.comment.lines().next().unwrap_or("").to_string(),
        "duration" => fmt_time(t.duration),
        "codec" => t.codec.to_uppercase(),
        "bitrate" => if t.bitrate > 0 { format!("{} kbps", t.bitrate) } else { String::new() },
        "bits" => if t.bits > 0 { t.bits.to_string() } else { String::new() },
        "rate" => t.rate.to_string(),
        "channels" => t.channels.to_string(),
        "track_gain" => t.track_gain.clone(),
        "track_peak" => t.track_peak.clone(),
        "album_gain" => t.album_gain.clone(),
        "album_peak" => t.album_peak.clone(),
        "filename" => std::path::Path::new(&t.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        "path" => t.path.clone(),
        "size" => size_text(t.size),
        _ => String::new(),
    }
}

/// A column's value as a number, for sorting the numeric columns by value.
pub fn number(id: &str, t: &Track) -> Option<f64> {
    let parse = |s: &str| s.trim().trim_end_matches("dB").trim().parse::<f64>().ok();
    Some(match id {
        "duration" => t.duration,
        "bitrate" => t.bitrate as f64,
        "bits" => t.bits as f64,
        "rate" => t.rate as f64,
        "channels" => t.channels as f64,
        "size" => t.size as f64,
        "track_gain" => parse(&t.track_gain)?,
        "track_peak" => parse(&t.track_peak)?,
        "album_gain" => parse(&t.album_gain)?,
        "album_peak" => parse(&t.album_peak)?,
        _ => return None,
    })
}

pub fn by_id(id: &str) -> Option<&'static Column> {
    ALL.iter().find(|c| c.id == id)
}
