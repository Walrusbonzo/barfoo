//! Album art: finding a folder's picture, and a small copy of it kept in the database so the
//! playlist can show it quickly. Only the default pictures (folder, cover or front) are cached;
//! one picked by hand from the folder is read from the file each time.

#[cfg(feature = "gui")]
use anyhow::Result;
use std::path::Path;
#[cfg(feature = "gui")]
use std::path::PathBuf;

pub const EXTS: &[&str] = &["jpg", "jpeg", "png", "bmp"];
/// Names used for a folder's picture, best first.
const DEFAULT_NAMES: &[&str] = &["folder", "cover", "front"];
/// Longest side of the cached copy, in pixels.
#[cfg(feature = "gui")]
pub const THUMB: i32 = 500;

/// The folder a track's picture is looked for in.
pub fn folder_of(track_path: &str) -> String {
    // A Blu-ray folder's picture sits beside BDMV/, not in it.
    if crate::bluray::is_folder_disc(track_path) {
        return crate::bluray::root(track_path);
    }
    Path::new(track_path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Image files in a folder, sorted by name.
pub fn images(dir: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| Path::new(n).extension().is_some_and(|x| EXTS.contains(&x.to_string_lossy().to_lowercase().as_str())))
        .collect();
    out.sort_by_key(|n| n.to_lowercase());
    out
}

/// A track's picture as the file it is, for the app: the folder's default one, on a share too, else the one in the
/// track's file.
pub fn of_track(path: &str) -> Option<Vec<u8>> {
    /// Larger ones are no covers.
    const MOST: u64 = 24 << 20;
    let dir = folder_of(path);
    let names: Vec<String> = crate::vfs::list(&dir).unwrap_or_default().into_iter().filter(|(_, folder)| !folder).map(|(name, _)| name).collect();
    if let Some(name) = default_image(&names) {
        let file = crate::vfs::join(&dir, &name);
        if (1..=MOST).contains(&crate::vfs::size(&file)) {
            if let Ok(data) = crate::vfs::read(&file) {
                return Some(data);
            }
        }
    }
    if crate::metabase::is_iso(path) || path.to_lowercase().ends_with(".cue") {
        return None;
    }
    crate::tags::embedded_cover(path).ok().flatten().map(|(data, _)| data)
}

/// Is this file name one of the default pictures?
#[cfg(feature = "gui")]
pub fn is_default(name: &str) -> bool {
    let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    DEFAULT_NAMES.contains(&stem.as_str())
}

/// The default picture among a folder's images: folder, then cover, then front; JPEG, then
/// PNG, then BMP.
pub fn default_image(names: &[String]) -> Option<String> {
    let rank = |n: &String| {
        let p = Path::new(n);
        let stem = p.file_stem()?.to_string_lossy().to_lowercase();
        let ext = p.extension()?.to_string_lossy().to_lowercase();
        let s = DEFAULT_NAMES.iter().position(|d| *d == stem)?;
        let e = EXTS.iter().position(|x| *x == ext)?;
        Some((s, e))
    };
    names.iter().filter_map(|n| rank(n).map(|r| (r, n))).min().map(|(_, n)| n.clone())
}

/// The picture for a folder (the chosen file when given and still there, else the default),
/// as an image (JPEG, or PNG when it has transparency) no larger than THUMB, using and filling the cache for default pictures.
#[cfg(feature = "gui")]
pub fn load(db: &rusqlite::Connection, dir: &str, chosen: Option<&str>) -> Result<Option<Vec<u8>>> {
    let names = images(dir);
    let file = match chosen.filter(|c| names.iter().any(|n| n == c)) {
        Some(c) => c.to_string(),
        None => match default_image(&names) {
            Some(d) => d,
            None => return Ok(None),
        },
    };
    let path: PathBuf = Path::new(dir).join(&file);
    let key = path.to_string_lossy().into_owned();
    let mtime = std::fs::metadata(&path)?.modified()?.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let cache = is_default(&file);
    if cache {
        let hit: Option<Vec<u8>> =
            db.query_row("SELECT data FROM art WHERE path=?1 AND mtime=?2", rusqlite::params![key, mtime], |r| r.get(0)).ok();
        if hit.is_some() {
            return Ok(hit);
        }
    }
    let pix = gtk4::gdk_pixbuf::Pixbuf::from_file_at_scale(&path, THUMB, THUMB, true)?;
    // JPEG keeps the cache small (tens of KB a picture); PNG only where there is transparency.
    let png = if pix.has_alpha() { pix.save_to_bufferv("png", &[])? } else { pix.save_to_bufferv("jpeg", &[("quality", "88")])? };
    if cache {
        let _ = db.execute("INSERT OR REPLACE INTO art(path, mtime, data) VALUES(?1, ?2, ?3)", rusqlite::params![key, mtime, png]);
    }
    Ok(Some(png))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_of_tracks() {
        let dir = std::env::temp_dir().join(format!("barfoo-covers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (track, png) = (dir.join("a.flac"), dir.join("x.png"));
        let track_path = track.to_string_lossy().into_owned();
        let made = |args: &[&str], to: &std::path::Path| {
            crate::config::tool("ffmpeg").args(["-v", "error", "-y"]).args(args).arg(to).status().is_ok_and(|s| s.success())
        };
        if !made(&["-f", "lavfi", "-i", "color=red:size=16x16", "-frames:v", "1"], &png) {
            eprintln!("ffmpeg can't make a picture here: not tested");
            return;
        }
        let sine = ["-f", "lavfi", "-i", "sine=duration=0.1"];
        let mut with = sine.to_vec();
        let png_path = png.to_string_lossy().into_owned();
        with.extend(["-i", &png_path, "-map", "0", "-map", "1", "-c:v", "copy", "-disposition:v", "attached_pic"]);
        assert!(made(&with, &track));
        let picture = std::fs::read(&png).unwrap();
        // In a FLAC, and in a file that FFmpeg reads.
        assert_eq!(of_track(&track_path).as_deref(), Some(&picture[..]));
        let mp3 = dir.join("b.mp3");
        if made(&with, &mp3) {
            assert_eq!(of_track(&mp3.to_string_lossy()).as_deref(), Some(&picture[..]));
        }
        // The folder's own comes first.
        std::fs::write(dir.join("Cover.jpg"), b"not looked into").unwrap();
        assert_eq!(of_track(&track_path).as_deref(), Some(&b"not looked into"[..]));
        std::fs::remove_file(dir.join("Cover.jpg")).unwrap();
        assert!(made(&sine, &track));
        assert_eq!(of_track(&track_path), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn defaults() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(default_image(&n(&["back.jpg", "Front.png", "cover.png", "Cover.JPG"])), Some("Cover.JPG".into()));
        assert_eq!(default_image(&n(&["front.bmp", "scan1.jpg"])), Some("front.bmp".into()));
        assert_eq!(default_image(&n(&["scan1.jpg"])), None);
        #[cfg(feature = "gui")]
        assert!(is_default("FOLDER.jpg") && !is_default("back.jpg"));
    }
}
