//! Moving, copying and renaming files by a title-formatting pattern, after foobar2000's
//! File Operations: plan first (shown as a preview), then carry out file by file.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::titlefmt;
use crate::track::Track;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Op {
    Move,
    Copy,
    Rename,
    /// Hard link: a second name for the same file, on the same file system.
    Link,
}

pub const OPS: [(Op, &str); 4] = [(Op::Move, "Move"), (Op::Copy, "Copy"), (Op::Rename, "Rename"), (Op::Link, "Hard link")];

pub const DEFAULT_MOVE: &str = "%album artist%/[%date% - ]%album%/[%discnumber%.]%tracknumber%. %title%";
pub const DEFAULT_RENAME: &str = "[%discnumber%.]%tracknumber%. %title%";

/// One file and where it would go, or why it is left alone.
#[derive(Clone, Debug)]
pub struct Step {
    pub src: String,
    pub dst: Result<PathBuf, String>,
}

/// Work out the destinations. Disc images and cue-sheet tracks are left alone: their file
/// holds several tracks, so a per-track name means nothing.
/// `items` carries each track's fields (`tags::fields`), read once by the caller so the
/// preview can be redone on every keystroke.
pub fn plan(items: &[(Track, titlefmt::Fields)], op: Op, folder: Option<&Path>, pattern: &str) -> Vec<Step> {
    let mut seen = std::collections::HashSet::new();
    let mut steps = Vec::new();
    for (t, fields) in items {
        if !seen.insert(t.path.clone()) {
            continue;
        }
        if t.subtrack != 0 || t.path.to_lowercase().ends_with(".cue") {
            steps.push(Step { src: t.path.clone(), dst: Err("disc image or cue sheet: left alone".into()) });
            continue;
        }
        let src = Path::new(&t.path);
        let name = titlefmt::sanitize(&titlefmt::format(pattern, fields));
        let ext = src.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let base = match (op, folder) {
            (Op::Rename, _) | (_, None) => src.parent().map(Path::to_path_buf).unwrap_or_default(),
            (_, Some(f)) => f.to_path_buf(),
        };
        let dst = base.join(format!("{name}{ext}"));
        let dst = if dst == src {
            Err("nothing to do: already named that".into())
        } else if dst.exists() {
            Err(format!("{} already exists", dst.display()))
        } else {
            Ok(dst)
        };
        steps.push(Step { src: t.path.clone(), dst });
    }
    // Two files formatting to the same name would overwrite each other.
    let mut taken = std::collections::HashSet::new();
    for s in steps.iter_mut() {
        if let Ok(d) = &s.dst {
            if !taken.insert(d.clone()) {
                s.dst = Err(format!("another selected file is also going to {}", d.display()));
            }
        }
    }
    steps
}

/// Carry out one step. Moves across file systems copy and then delete.
pub fn run(step: &Step, op: Op) -> Result<PathBuf, String> {
    let dst = step.dst.clone()?;
    if dst.exists() {
        return Err(format!("{} already exists", dst.display()));
    }
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let src = Path::new(&step.src);
    let copy = || -> Result<(), String> {
        std::fs::copy(src, &dst).map_err(|e| {
            let _ = std::fs::remove_file(&dst);
            format!("copy to {}: {e}", dst.display())
        })?;
        if let Ok(m) = std::fs::metadata(src).and_then(|m| m.modified()) {
            let _ = std::fs::File::options().write(true).open(&dst).and_then(|f| f.set_modified(m));
        }
        Ok(())
    };
    match op {
        Op::Copy => copy()?,
        Op::Link => std::fs::hard_link(src, &dst).map_err(|e| {
            if e.raw_os_error() == Some(libc::EXDEV) {
                "source and destination must be on the same device".to_string()
            } else {
                format!("link {}: {e}", dst.display())
            }
        })?,
        Op::Move | Op::Rename => {
            if std::fs::rename(src, &dst).is_err() {
                copy()?;
                std::fs::remove_file(src).map_err(|e| format!("copied, but could not remove the original: {e}"))?;
            }
        }
    }
    Ok(dst)
}

/// Remove the folder a file was moved out of, and its parents, while they are empty. Stops
/// at the library folders and at three levels.
pub fn remove_empty_folders(moved_from: &Path) {
    let roots: Vec<PathBuf> = crate::config::library().iter().filter_map(|r| r.canonicalize().ok()).collect();
    let mut dir = moved_from.parent().map(Path::to_path_buf);
    for _ in 0..3 {
        let Some(d) = dir else { break };
        if d.canonicalize().map(|c| roots.contains(&c)).unwrap_or(true) || std::fs::remove_dir(&d).is_err() {
            break;
        }
        dir = d.parent().map(Path::to_path_buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_and_rename() {
        let root = std::env::temp_dir().join(format!("barfoo-fileops-{}", std::process::id()));
        let src_dir = root.join("in");
        std::fs::create_dir_all(&src_dir).unwrap();
        let mk = |name: &str, title: &str, n: &str| {
            let p = src_dir.join(name);
            std::fs::write(&p, title).unwrap();
            let t = Track { path: p.to_string_lossy().into_owned(), ..Default::default() };
            let mut f = titlefmt::Fields::new();
            for (k, v) in [("artist", "Band"), ("album", "Record"), ("title", title), ("tracknumber", n)] {
                f.insert(k.into(), v.into());
            }
            (t, f)
        };
        let items = vec![mk("a.flac", "One", "1"), mk("b.flac", "Two", "2"), mk("c.flac", "One", "1")];
        let dest = root.join("out");
        let steps = super::plan(&items, Op::Move, Some(&dest), DEFAULT_MOVE);
        assert_eq!(steps[0].dst.as_ref().unwrap(), &dest.join("Band/Record/01. One.flac"));
        assert!(steps[2].dst.is_err(), "a clash is refused");
        for s in steps.iter().filter(|s| s.dst.is_ok()) {
            run(s, Op::Move).unwrap();
            remove_empty_folders(Path::new(&s.src));
        }
        assert_eq!(std::fs::read_to_string(dest.join("Band/Record/02. Two.flac")).unwrap(), "Two");
        assert!(src_dir.join("c.flac").exists() && !src_dir.join("a.flac").exists());
        // Rename in place.
        let moved = vec![(Track { path: dest.join("Band/Record/02. Two.flac").to_string_lossy().into_owned(), ..Default::default() }, items[1].1.clone())];
        let steps = super::plan(&moved, Op::Rename, None, "%title% - %artist%");
        run(&steps[0], Op::Rename).unwrap();
        assert!(dest.join("Band/Record/Two - Band.flac").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

