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
}

pub const OPS: [(Op, &str); 3] = [(Op::Move, "Move"), (Op::Copy, "Copy"), (Op::Rename, "Rename")];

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

/// Moves, renames or copies one file.
fn carry(src: &Path, dst: &Path, op: Op) -> Result<(), String> {
    let copy = || -> Result<(), String> {
        std::fs::copy(src, dst).map_err(|e| {
            let _ = std::fs::remove_file(dst);
            format!("copy to {}: {e}", dst.display())
        })?;
        // On the disk before a move deletes the original.
        std::fs::File::options()
            .write(true)
            .open(dst)
            .and_then(|f| {
                if let Ok(m) = std::fs::metadata(src).and_then(|m| m.modified()) {
                    let _ = f.set_modified(m);
                }
                f.sync_all()
            })
            .map_err(|e| {
                let _ = std::fs::remove_file(dst);
                format!("copy to {}: {e}", dst.display())
            })
    };
    match op {
        Op::Copy => copy()?,
        Op::Move | Op::Rename => {
            if std::fs::rename(src, dst).is_err() {
                copy()?;
                std::fs::remove_file(src).map_err(|e| format!("copied, but could not remove the original: {e}"))?;
            }
        }
    }
    Ok(())
}

/// Carry out one step. Moves across file systems copy and then delete. Returns where the
/// file went, and what went wrong after it got there.
pub fn run(step: &Step, op: Op) -> Result<(PathBuf, Option<String>), String> {
    let dst = step.dst.clone()?;
    if dst.exists() {
        return Err(format!("{} already exists", dst.display()));
    }
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    // A hybrid WavPack's correction file goes along, and first: without it the other is lossy.
    let along = crate::wavpack::existing_correction(&step.src).map(|c| (PathBuf::from(c), PathBuf::from(crate::wavpack::correction(&dst.to_string_lossy()))));
    if let Some((from, to)) = &along {
        if to.exists() {
            return Err(format!("{} already exists", to.display()));
        }
        carry(from, to, op)?;
    }
    if let Err(e) = carry(Path::new(&step.src), &dst, op) {
        if let Some((from, to)) = &along {
            // Only where the file itself stayed.
            if Path::new(&step.src).exists() && !dst.exists() {
                let _ = if op == Op::Copy { std::fs::remove_file(to).map_err(|e| e.to_string()) } else { carry(to, from, op) };
            }
        }
        return Err(e);
    }
    // Tags barfoo keeps for the file in its folder's barfoo.xml go with it.
    let note = crate::metabase::follow(&step.src, &dst.to_string_lossy(), op == Op::Copy)
        .err()
        .map(|e| format!("its tags in barfoo.xml stayed where they were: {e:#}"));
    Ok((dst, note))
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

    /// A hybrid WavPack's two files stay together, or both stay where they are.
    #[test]
    fn correction_files_go_along() {
        let root = std::env::temp_dir().join(format!("barfoo-fileops-wvc-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let read = |name: &str| std::fs::read_to_string(root.join(name)).ok();
        let step = |src: &str, dst: &str| Step { src: root.join(src).to_string_lossy().into_owned(), dst: Ok(root.join(dst)) };
        for (name, what) in [("a.wv", "main"), ("a.wvc", "rest"), ("taken.wvc", "other")] {
            std::fs::write(root.join(name), what).unwrap();
        }
        run(&step("a.wv", "b.wv"), Op::Rename).unwrap();
        assert_eq!([read("a.wv"), read("a.wvc"), read("b.wv"), read("b.wvc")], [None, None, Some("main".into()), Some("rest".into())]);
        run(&step("b.wv", "in/c.wv"), Op::Copy).unwrap();
        assert_eq!([read("b.wvc"), read("in/c.wv"), read("in/c.wvc")], [Some("rest".into()), Some("main".into()), Some("rest".into())]);
        assert!(run(&step("b.wv", "taken.wv"), Op::Move).is_err());
        assert_eq!([read("b.wv"), read("b.wvc"), read("taken.wvc")], [Some("main".into()), Some("rest".into()), Some("other".into())]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn tags_in_barfoo_xml_go_along() {
        let root = std::env::temp_dir().join(format!("barfoo-fileops-xml-{}", std::process::id()));
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        let path = |dir: &Path, name: &str| dir.join(name).to_string_lossy().into_owned();
        let track = |p: &str| Track { path: p.into(), ..Default::default() };
        for (name, title) in [("one.wav", "One"), ("two.wav", "Two")] {
            std::fs::write(a.join(name), b"").unwrap();
            let f = titlefmt::Fields::from([("title".to_string(), title.to_string())]);
            crate::metabase::write(&track(&path(&a, name)), &f).unwrap();
        }
        let title = |p: String| crate::metabase::read(&track(&p)).unwrap().get("title").cloned();
        let step = |src: String, dst: PathBuf| Step { src, dst: Ok(dst) };
        // Renamed within its folder, then moved out of it.
        let (_, note) = run(&step(path(&a, "one.wav"), a.join("uno.wav")), Op::Rename).unwrap();
        assert_eq!(note, None);
        assert_eq!((title(path(&a, "uno.wav")).as_deref(), title(path(&a, "one.wav"))), (Some("One"), None));
        run(&step(path(&a, "uno.wav"), b.join("uno.wav")), Op::Move).unwrap();
        assert_eq!((title(path(&b, "uno.wav")).as_deref(), title(path(&a, "uno.wav"))), (Some("One"), None));
        // A copy takes a copy of them.
        run(&step(path(&a, "two.wav"), b.join("dos.wav")), Op::Copy).unwrap();
        assert_eq!((title(path(&b, "dos.wav")).as_deref(), title(path(&a, "two.wav")).as_deref()), (Some("Two"), Some("Two")));
        // The last file moved out takes the folder's barfoo.xml with it.
        run(&step(path(&a, "two.wav"), b.join("two.wav")), Op::Move).unwrap();
        assert!(!a.join("barfoo.xml").exists());
        assert_eq!(title(path(&b, "two.wav")).as_deref(), Some("Two"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

