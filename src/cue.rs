//! Cue sheets: an album stored as one audio file plus a .cue becomes one playlist entry per
//! track, each a time range within that file.

use crate::track::Track;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

struct CueTrack {
    number: u32,
    title: String,
    performer: String,
    /// INDEX 01 in seconds.
    start: f64,
}

struct CueFile {
    path: PathBuf,
    tracks: Vec<CueTrack>,
}

struct Sheet {
    title: String,
    performer: String,
    date: String,
    files: Vec<CueFile>,
}

/// The argument of a cue command: quoted text, or the rest of the line.
fn arg(rest: &str) -> String {
    let rest = rest.trim();
    match rest.strip_prefix('"') {
        Some(q) => q.split('"').next().unwrap_or("").to_string(),
        None => rest.to_string(),
    }
}

fn read_text(path: &Path) -> Result<String> {
    let raw = crate::vfs::read(&path.to_string_lossy())?;
    let raw = raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&raw);
    Ok(match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => raw.iter().map(|b| *b as char).collect(), // Latin-1
    })
}

/// The audio file a FILE line names; if it is missing, one with the same stem (a cue made
/// for a .wav often sits beside a .flac or .dts).
fn resolve(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if is_file(&direct) {
        return Some(direct);
    }
    let stem = Path::new(name).file_stem()?.to_string_lossy().into_owned();
    crate::config::AUDIO_EXTS
        .iter()
        .filter(|e| **e != "cue" && **e != "iso")
        .map(|e| dir.join(format!("{stem}.{e}")))
        .find(|p| is_file(p))
}

fn is_file(p: &Path) -> bool {
    crate::vfs::is_file(&p.to_string_lossy())
}

fn parse(path: &str) -> Result<Sheet> {
    let cue = Path::new(path);
    let dir = cue.parent().unwrap_or(Path::new("."));
    let mut sheet = Sheet { title: String::new(), performer: String::new(), date: String::new(), files: Vec::new() };
    for line in read_text(cue)?.lines() {
        let line = line.trim();
        let (cmd, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let track = sheet.files.last_mut().and_then(|f| f.tracks.last_mut());
        match (cmd.to_ascii_uppercase().as_str(), track) {
            ("FILE", _) => {
                // A file that cannot be found still opens a section, so its tracks are skipped.
                let path = resolve(dir, &arg(rest)).unwrap_or_default();
                sheet.files.push(CueFile { path, tracks: Vec::new() });
            }
            ("TRACK", _) => {
                let number = rest.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
                if let Some(f) = sheet.files.last_mut() {
                    f.tracks.push(CueTrack { number, title: String::new(), performer: String::new(), start: 0.0 });
                }
            }
            ("TITLE", Some(t)) => t.title = arg(rest),
            ("TITLE", None) => sheet.title = arg(rest),
            ("PERFORMER", Some(t)) => t.performer = arg(rest),
            ("PERFORMER", None) => sheet.performer = arg(rest),
            ("REM", None) => {
                if let Some(d) = rest.trim().strip_prefix("DATE") {
                    sheet.date = arg(d);
                }
            }
            ("INDEX", Some(t)) => {
                let mut it = rest.split_whitespace();
                if it.next().and_then(|n| n.parse::<u32>().ok()) == Some(1) {
                    // mm:ss:ff with 75 frames per second
                    let parts: Vec<f64> = it.next().unwrap_or("").split(':').filter_map(|p| p.parse().ok()).collect();
                    if let [m, s, f] = parts[..] {
                        t.start = m * 60.0 + s + f / 75.0;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(sheet)
}

/// Audio files a cue sheet covers (so a folder scan does not also add them whole).
pub fn referenced_files(path: &str) -> Vec<PathBuf> {
    parse(path).map(|s| s.files.into_iter().map(|f| f.path).filter(|p| is_file(p)).collect()).unwrap_or_default()
}

pub fn tracks(path: &str) -> Result<Vec<Track>> {
    let sheet = parse(path)?;
    let mut out = Vec::new();
    let mut failed = None;
    for file in &sheet.files {
        if !is_file(&file.path) {
            continue;
        }
        let audio = file.path.to_string_lossy().into_owned();
        // One file that can't be read doesn't take the other files' tracks with it.
        let base = match crate::decode::probe_file(&audio) {
            Ok(found) => found.into_iter().next(),
            Err(e) => {
                crate::errlog::report(&audio, &format!("left out of the cue sheet: {e:#}"));
                failed = Some(e);
                None
            }
        };
        let Some(base) = base else { continue };
        let first = out.len();
        for (i, t) in file.tracks.iter().enumerate() {
            let end = file.tracks.get(i + 1).map(|n| n.start).unwrap_or(base.duration);
            if end <= t.start {
                continue;
            }
            out.push(Track {
                subtrack: t.number.max(1),
                title: if t.title.is_empty() { format!("Track {}", t.number) } else { t.title.clone() },
                artist: [&t.performer, &sheet.performer, &base.artist].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default(),
                album: if sheet.title.is_empty() { base.album.clone() } else { sheet.title.clone() },
                track_no: t.number.to_string(),
                year: if sheet.date.is_empty() { base.year.clone() } else { sheet.date.clone() },
                duration: end - t.start,
                start: t.start,
                end,
                size: if base.duration > 0.0 { (base.size as f64 * (end - t.start) / base.duration) as u64 } else { 0 },
                ..base.clone()
            });
        }
        // Tags edited in barfoo for these tracks (folder's barfoo.xml, by track number).
        if crate::metabase::sidecar(&audio) {
            crate::metabase::overlay(&audio, &mut out[first..]);
        }
    }
    if let Some(e) = failed.filter(|_| out.is_empty()) {
        return Err(e);
    }
    if out.is_empty() {
        bail!("{path}: no playable tracks (is the audio file beside the cue sheet?)");
    }
    Ok(out)
}
