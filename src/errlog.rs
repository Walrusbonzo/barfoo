//! Decode problems: each is appended to decode-errors.log beside the playlist database
//! (barfoo.db), printed to stderr, and kept for the window to show until it has been seen.

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::track::fmt_time;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// One problem, as the window shows it.
#[derive(Clone, Debug)]
pub struct Problem {
    /// The file (and track, for a disc image or cue sheet), as `source` describes it.
    pub source: String,
    pub what: String,
}

/// Problems not yet shown in the window.
static NEW: Mutex<Vec<Problem>> = Mutex::new(Vec::new());

pub fn log_path() -> PathBuf {
    crate::config::data_dir().join("decode-errors.log")
}

/// The local time as "2026-12-12 21:04:05".
fn now() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        #[cfg(windows)]
        libc::localtime_s(&mut tm, &t);
        #[cfg(not(windows))]
        libc::localtime_r(&t, &mut tm);
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

/// How a track is named in the log: the file, and for a track inside a disc image or cue
/// sheet, which one.
pub fn source(path: &str, subtrack: u32) -> String {
    if subtrack == 0 {
        return path.to_string();
    }
    // Without the file, what kind of disc it was (and so which track) can't be told.
    if !crate::vfs::exists(path) {
        return format!("{path} · subtrack {subtrack} (file not found)");
    }
    let which = if path.to_ascii_lowercase().ends_with(".iso") || crate::bluray::is_folder_disc(path) {
        if crate::bluray::is_bluray(path) {
            let (playlist, stream, chapter) = crate::bluray::locate(subtrack);
            format!("track {chapter} (playlist {playlist:05}, audio stream {})", stream + 1)
        } else if subtrack >= 10000 {
            format!("title {}.{} track {}", subtrack / 10000, subtrack / 100 % 100, subtrack % 100)
        } else if subtrack >= 1000 {
            format!("track {} (multichannel)", subtrack - 1000)
        } else {
            format!("track {subtrack} (stereo)")
        }
    } else {
        format!("track {subtrack}")
    };
    format!("{path} · {which}")
}

/// Record a problem with `source` (see `source`).
pub fn report(source: &str, what: &str) {
    eprintln!("barfoo: {source}: {what}");
    let line = format!("{}  {source}\n    {what}\n", now());
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Tests leave the user's log alone.
    if !cfg!(test) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    let mut new = NEW.lock().unwrap();
    new.push(Problem { source: source.to_string(), what: what.to_string() });
    // Without a window to take them (the headless daemon), keep only the latest.
    if new.len() > 200 {
        let extra = new.len() - 200;
        new.drain(..extra);
    }
}

/// What a caught panic said.
pub fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "a fault in barfoo".into())
}

/// Problems reported since the last call.
pub fn take_new() -> Vec<Problem> {
    std::mem::take(&mut *NEW.lock().unwrap())
}

/// "the audio ends at 4:16, 3:02 before the track should (7:18)…": for data that runs out
/// early. Times are file times; `start` is where the track begins in the file.
pub fn early_end(at: f64, expected: f64, start: f64) -> String {
    // Data that ran out before the track even began ends at its start.
    let at = at.max(start);
    format!(
        "the audio ends at {}, {} before the track should ({}): the file or disc image is probably incomplete or damaged",
        fmt_time(at - start),
        fmt_time(expected - at),
        fmt_time(expected - start)
    )
}

/// The log's text (empty when there is none).
pub fn read_log() -> String {
    std::fs::read_to_string(log_path()).unwrap_or_default()
}

pub fn clear_log() -> std::io::Result<()> {
    match std::fs::remove_file(log_path()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn early_end_wording() {
        let m = super::early_end(17.8, 30.0, 20.0);
        assert!(m.starts_with("the audio ends at 0:00, 0:10 before the track should (0:10)"), "{m}");
        assert!(super::early_end(8.0, 217.0, 0.0).starts_with("the audio ends at 0:08, 3:29 before the track should (3:37)"));
    }

    #[test]
    fn names() {
        assert_eq!(super::source("/m/a.flac", 0), "/m/a.flac");
        assert_eq!(super::source("Cargo.toml", 3), "Cargo.toml · track 3");
        assert_eq!(super::source("/no/such.iso", 44005), "/no/such.iso · subtrack 44005 (file not found)");
    }
}
