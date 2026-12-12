//! What an operation changed in a file, for the summary in the progress window: each file is
//! looked at just before and just after (tags, embedded pictures, the folder's picture, size,
//! and the layout details the Utilities change), and the differences are described.

use crate::tags;
use crate::titlefmt::Fields;
use crate::track::{fmt_time, Track};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

/// Most lines listed for one file before the rest are counted instead.
const MAX_LINES: usize = 25;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    exists: bool,
    /// Size and time of the file itself (not for tracks of a disc image, whose tags live in
    /// an XML beside it).
    size: Option<u64>,
    mtime: Option<SystemTime>,
    tags: Option<Fields>,
    pictures: Option<usize>,
    /// The folder's own picture (folder, cover or front).
    folder_picture: Option<String>,
    /// Tag formats, padding or index position, where the format has something to say.
    layout: Option<String>,
}

impl Snapshot {
    pub fn take(t: &Track) -> Snapshot {
        let meta = std::fs::metadata(&t.path).ok();
        let folder_picture = crate::art::default_image(&crate::art::images(&crate::art::folder_of(&t.path)));
        let mut s = Snapshot { exists: meta.is_some(), folder_picture, ..Default::default() };
        if crate::metabase::handles(t) {
            s.tags = tags::read_t(t).ok();
            return s;
        }
        s.size = meta.as_ref().map(|m| m.len());
        s.mtime = meta.and_then(|m| m.modified().ok());
        if t.subtrack == 0 {
            if let Ok((f, p)) = tags::read_with_pictures(&t.path) {
                s.tags = Some(f);
                s.pictures = Some(p);
            }
            s.layout = layout(&t.path);
        }
        s
    }

    /// Did the folder's picture change (one saved, replaced or removed)?
    pub fn folder_picture_changed(&self, after: &Snapshot) -> bool {
        self.folder_picture != after.folder_picture
    }
}

// ---------------------------------------------------------------------------------------
// Layout details

fn layout(path: &str) -> Option<String> {
    match tags::ext(path).as_str() {
        "mp3" => mp3_tags(path),
        "flac" => flac_padding(path).map(|p| format!("padding {}", bytes(p))),
        "m4a" | "mp4" => mp4_index_first(path).map(|front| if front { "index at the front" } else { "index at the end" }.to_string()),
        _ => None,
    }
}

/// The tag formats an MP3 carries: "ID3v2.4 + APEv2 + ID3v1".
fn mp3_tags(path: &str) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut head = [0u8; 10];
    f.read_exact(&mut head).ok()?;
    let tail_len = len.min(160);
    let mut tail = vec![0u8; tail_len as usize];
    f.seek(SeekFrom::End(-(tail_len as i64))).ok()?;
    f.read_exact(&mut tail).ok()?;
    let mut parts = Vec::new();
    if &head[..3] == b"ID3" {
        parts.push(format!("ID3v2.{}", head[3]));
    }
    let v1 = tail.len() >= 128 && &tail[tail.len() - 128..tail.len() - 125] == b"TAG";
    let before_v1 = if v1 { tail.len() - 128 } else { tail.len() };
    if before_v1 >= 32 && &tail[before_v1 - 32..before_v1 - 24] == b"APETAGEX" {
        parts.push("APEv2".to_string());
    }
    if v1 {
        parts.push("ID3v1".to_string());
    }
    Some(if parts.is_empty() { "no tags".to_string() } else { parts.join(" + ") })
}

/// Bytes of padding in a FLAC file's metadata.
fn flac_padding(path: &str) -> Option<u64> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).ok()?;
    if &magic != b"fLaC" {
        return None;
    }
    let mut padding = 0u64;
    for _ in 0..1000 {
        let mut h = [0u8; 4];
        f.read_exact(&mut h).ok()?;
        let len = u32::from_be_bytes([0, h[1], h[2], h[3]]) as u64;
        if h[0] & 0x7f == 1 {
            padding += len;
        }
        if h[0] & 0x80 != 0 {
            return Some(padding);
        }
        f.seek(SeekFrom::Current(len as i64)).ok()?;
    }
    None
}

/// Is an MP4's index (moov) ahead of its audio (mdat)?
fn mp4_index_first(path: &str) -> Option<bool> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut pos = 0u64;
    for _ in 0..1000 {
        if pos + 8 > len {
            return None;
        }
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut h = [0u8; 8];
        f.read_exact(&mut h).ok()?;
        match &h[4..8] {
            b"moov" => return Some(true),
            b"mdat" => return Some(false),
            _ => {}
        }
        let size = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64 {
            0 => return None,
            1 => {
                let mut big = [0u8; 8];
                f.read_exact(&mut big).ok()?;
                u64::from_be_bytes(big)
            }
            s => s,
        };
        if size < 8 {
            return None;
        }
        pos += size;
    }
    None
}

// ---------------------------------------------------------------------------------------
// Describing

/// "1,234,567".
fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn bytes(n: u64) -> String {
    format!("{} byte{}", thousands(n), if n == 1 { "" } else { "s" })
}

fn human(n: u64) -> String {
    match n {
        n if n >= 1_000_000_000 => format!("{:.2} GB", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{:.2} MB", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.1} KB", n as f64 / 1e3),
        n => bytes(n),
    }
}

/// A tag value on one line, shortened if long.
fn shown(v: &str) -> String {
    let one: String = v.replace(['\r', '\n'], " ⏎ ");
    if one.chars().count() > 60 {
        format!("\"{}…\"", one.chars().take(59).collect::<String>())
    } else {
        format!("\"{one}\"")
    }
}

/// How tags changed, one line per field.
fn tag_lines(before: &Fields, after: &Fields) -> Vec<String> {
    let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut out = Vec::new();
    for k in keys {
        let name = k.to_uppercase();
        match (before.get(k), after.get(k)) {
            (Some(a), Some(b)) if a != b => out.push(format!("{name}: {} → {}", shown(a), shown(b))),
            (None, Some(b)) => out.push(format!("{name} added: {}", shown(b))),
            (Some(a), None) => out.push(format!("{name} removed (was {})", shown(a))),
            _ => {}
        }
    }
    out
}

/// Every change between two looks at a file, one line each.
pub fn describe(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    if before.exists && !after.exists {
        return vec!["the file is gone".to_string()];
    }
    let mut out = Vec::new();
    if let (Some(a), Some(b)) = (&before.tags, &after.tags) {
        out.extend(tag_lines(a, b));
    }
    if let (Some(a), Some(b)) = (before.pictures, after.pictures) {
        if a != b {
            out.push(match (a, b) {
                (_, 0) => format!("embedded picture{} removed", if a == 1 { "" } else { "s" }),
                _ => format!("embedded pictures: {a} → {b}"),
            });
        }
    }
    match (&before.folder_picture, &after.folder_picture) {
        (None, Some(n)) => out.push(format!("saved {n} as the folder's picture")),
        (Some(a), Some(b)) if a != b => out.push(format!("folder picture: {a} → {b}")),
        (Some(a), None) => out.push(format!("folder picture {a} is gone")),
        _ => {}
    }
    if let (Some(a), Some(b)) = (&before.layout, &after.layout) {
        if a != b {
            out.push(format!("{a} → {b}"));
        }
    }
    if let (Some(a), Some(b)) = (before.size, after.size) {
        if a != b {
            let delta = if b > a { format!("+{}", bytes(b - a)) } else { format!("−{}", bytes(a - b)) };
            out.push(format!("size: {} → {} ({delta})", human(a), human(b)));
        }
    }
    if out.is_empty() && before.mtime.is_some() && before.mtime != after.mtime {
        out.push("rewritten; tags, pictures and size are as they were".to_string());
    }
    if out.len() > MAX_LINES {
        let more = out.len() - (MAX_LINES - 1);
        out.truncate(MAX_LINES - 1);
        out.push(format!("…and {more} more"));
    }
    out
}

/// How a playlist entry differs from what was just read from its file (Reload info).
pub fn entry_changes(old: &Track, new: &Track) -> Vec<String> {
    let pairs: [(&str, String, String); 16] = [
        ("TITLE", old.title.clone(), new.title.clone()),
        ("ARTIST", old.artist.clone(), new.artist.clone()),
        ("ALBUM", old.album.clone(), new.album.clone()),
        ("ALBUM ARTIST", old.album_artist.clone(), new.album_artist.clone()),
        ("TRACKNUMBER", old.track_no.clone(), new.track_no.clone()),
        ("DISCNUMBER", old.disc.clone(), new.disc.clone()),
        ("DATE", old.year.clone(), new.year.clone()),
        ("GENRE", old.genre.clone(), new.genre.clone()),
        ("COMPOSER", old.composer.clone(), new.composer.clone()),
        ("REPLAYGAIN_TRACK_GAIN", old.track_gain.clone(), new.track_gain.clone()),
        ("REPLAYGAIN_ALBUM_GAIN", old.album_gain.clone(), new.album_gain.clone()),
        ("length", fmt_time(old.duration), fmt_time(new.duration)),
        ("codec", old.codec.clone(), new.codec.clone()),
        ("sample rate", old.rate.to_string(), new.rate.to_string()),
        ("bits", old.bits.to_string(), new.bits.to_string()),
        ("channels", old.channels.to_string(), new.channels.to_string()),
    ];
    pairs
        .into_iter()
        .filter(|(_, a, b)| a != b)
        .map(|(k, a, b)| match (a.is_empty(), b.is_empty()) {
            (true, false) => format!("{k} added: {}", shown(&b)),
            (false, true) => format!("{k} removed (was {})", shown(&a)),
            _ => format!("{k}: {} → {}", shown(&a), shown(&b)),
        })
        .collect()
}

/// The folder a track's file is in, and the name to show for the track.
pub fn place(t: &Track) -> (String, String) {
    let p = Path::new(&t.path);
    let folder = p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let mut name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| t.path.clone());
    if t.subtrack > 0 {
        name.push_str(&format!(" · {} {}", t.track_no, t.display_title()));
    }
    (folder, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(pairs: &[(&str, &str)]) -> Fields {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn tags_sizes_and_pictures() {
        let before = Snapshot {
            exists: true,
            size: Some(5_195_717),
            tags: Some(f(&[("date", "1976-10-11"), ("comment", "ripped"), ("title", "Tiger")])),
            pictures: Some(1),
            layout: Some("ID3v2.3 + ID3v1".into()),
            ..Default::default()
        };
        let after = Snapshot {
            exists: true,
            size: Some(5_194_672),
            tags: Some(f(&[("date", "1976"), ("title", "Tiger"), ("genre", "Pop")])),
            pictures: Some(0),
            folder_picture: Some("folder.png".into()),
            layout: Some("ID3v2.4".into()),
            ..Default::default()
        };
        assert_eq!(
            describe(&before, &after),
            vec![
                "COMMENT removed (was \"ripped\")",
                "DATE: \"1976-10-11\" → \"1976\"",
                "GENRE added: \"Pop\"",
                "embedded picture removed",
                "saved folder.png as the folder's picture",
                "ID3v2.3 + ID3v1 → ID3v2.4",
                "size: 5.20 MB → 5.19 MB (−1,045 bytes)",
            ]
        );
        assert!(describe(&before, &before).is_empty());
    }

    #[test]
    fn rewritten_without_visible_change_and_long_lists() {
        let t0 = SystemTime::UNIX_EPOCH;
        let a = Snapshot { exists: true, size: Some(10), mtime: Some(t0), ..Default::default() };
        let b = Snapshot { mtime: Some(t0 + std::time::Duration::from_secs(5)), ..a.clone() };
        assert_eq!(describe(&a, &b), vec!["rewritten; tags, pictures and size are as they were"]);
        let many: Fields = (0..40).map(|i| (format!("k{i:02}"), "v".to_string())).collect();
        let c = Snapshot { exists: true, tags: Some(many), ..Default::default() };
        let d = Snapshot { exists: true, tags: Some(Fields::new()), ..Default::default() };
        let lines = describe(&c, &d);
        assert_eq!(lines.len(), MAX_LINES);
        assert_eq!(lines.last().unwrap(), "…and 16 more");
    }

    #[test]
    fn numbers_and_values() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(999), "999");
        assert_eq!(human(4096), "4.1 KB");
        assert_eq!(shown("a\nb"), "\"a ⏎ b\"");
        assert!(shown(&"x".repeat(100)).ends_with("…\""));
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Runs the Utilities on scratch copies and prints their summaries:
    /// BARFOO_SUMMARY_DIR=<dir with a.flac b.mp3 c.m4a d.mp3> cargo test summaries -- --ignored --nocapture
    #[test]
    #[ignore]
    fn summaries() {
        let dir = std::env::var("BARFOO_SUMMARY_DIR").unwrap();
        let t = |name: &str| Track { path: format!("{dir}/{name}"), ..Default::default() };
        let run = |label: &str, tr: &Track, op: &dyn Fn(&str) -> anyhow::Result<()>| {
            let before = Snapshot::take(tr);
            op(&tr.path).unwrap();
            let after = Snapshot::take(tr);
            println!("== {label} ({})", place(tr).1);
            for l in describe(&before, &after) {
                println!("      {l}");
            }
        };
        run("Optimize file layout + minimize", &t("a.flac"), &|p| tags::optimize(p, true));
        run("Optimize file layout", &t("a.flac"), &|p| tags::optimize(p, false));
        run("Optimize file layout (again)", &t("a.flac"), &|p| tags::optimize(p, false));
        run("Rewrite file tags", &t("b.mp3"), &|p| tags::rewrite(p));
        run("Optimize MP4 layout", &t("c.m4a"), &|p| tags::optimize(p, true));
        let s = tags::Sanitize {
            retain: tags::SANITIZE_RETAIN.split(',').map(str::to_string).collect(),
            keep_replaygain: true,
            year_only: true,
            drop_single_disc: true,
            pictures: tags::Pictures::MoveToFolder,
        };
        run("Sanitize tags", &t("a.flac"), &|p| tags::sanitize(p, &s));
        run("Remove tags", &t("b.mp3"), &|p| tags::remove_all(p));
        run("Rebuild MP3 stream", &t("d.mp3"), &|p| crate::mp3fix::repair(p).map(|_| ()));
    }
}
