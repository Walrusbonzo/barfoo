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

/// What Look up tags names a disc image.
pub const DEFAULT_DISC: &str = "[%album artist% - ]%album%";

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
    // In a folder that isn't there yet nothing has to be looked for.
    let mut folders = std::collections::HashMap::new();
    let mut there = |file: &Path| {
        let Some(folder) = file.parent() else { return file.exists() };
        let known = folders.get(folder).copied();
        known.unwrap_or_else(|| *folders.entry(folder.to_path_buf()).or_insert(folder.as_os_str().is_empty() || folder.exists())) && file.exists()
    };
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
        let dst = if op != Op::Rename && base.as_os_str().is_empty() {
            Err("no destination folder is chosen".into())
        } else if dst == src {
            Err("nothing to do: already named that".into())
        } else if there(&dst) && (op == Op::Copy || !same_file(src, &dst)) {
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
            // On Windows and macOS capitals make no difference.
            if !taken.insert(if cfg!(any(windows, target_os = "macos")) { d.to_string_lossy().to_lowercase().into() } else { d.clone() }) {
                s.dst = Err(format!("another selected file is also going to {}", d.display()));
            }
        }
    }
    steps
}

/// Is `dst`, which exists, the file `src` itself, under a name that differs only in its capitals? Not where one is a link to the other: a link
/// renamed to what it leads to would take its place.
fn same_file(src: &Path, dst: &Path) -> bool {
    if [src, dst].iter().any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink())) {
        return false;
    }
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    name(src) == name(dst) && src.canonicalize().is_ok_and(|a| dst.canonicalize().is_ok_and(|b| a == b))
}

/// Moves, renames or copies one file. It has its new name only once it is whole.
fn carry(src: &Path, dst: &Path, op: Op) -> Result<(), String> {
    carry_with(src, dst, op, |from, to| std::fs::copy(from, to).map(drop))
}

fn carry_with(src: &Path, dst: &Path, op: Op, bytes: impl Fn(&Path, &Path) -> std::io::Result<()>) -> Result<(), String> {
    let copy = || -> Result<(), String> {
        let part = crate::tags::beside(dst, "part");
        let all = || -> std::io::Result<()> {
            bytes(src, &part)?;
            // A file that can't be written to is copied with that, too.
            let rights = std::fs::metadata(&part)?.permissions();
            if rights.readonly() {
                let mut open = rights.clone();
                #[allow(clippy::permissions_set_readonly_false)]
                open.set_readonly(false);
                std::fs::set_permissions(&part, open)?;
            }
            // On the disk before a move deletes the original.
            let f = std::fs::File::options().write(true).open(&part)?;
            if let Ok(m) = std::fs::metadata(src).and_then(|m| m.modified()) {
                let _ = f.set_modified(m);
            }
            f.sync_all()?;
            drop(f);
            if rights.readonly() {
                std::fs::set_permissions(&part, rights)?;
            }
            std::fs::rename(&part, dst)
        };
        all().map_err(|e| {
            let _ = std::fs::remove_file(&part);
            format!("copy to {}: {e}", dst.display())
        })
    };
    match op {
        Op::Copy => copy()?,
        Op::Move | Op::Rename => {
            if let Err(e) = std::fs::rename(src, dst) {
                if dst.exists() {
                    return Err(format!("rename to {}: {e}", dst.display()));
                }
                copy()?;
                std::fs::remove_file(src).map_err(|e| {
                    // Not half a move: the copy would be in the way of the next try, and what goes along with the file stays at the old place, too.
                    let back = src.exists() && std::fs::remove_file(dst).is_ok();
                    format!("{}: could not remove the original{}: {e}", src.display(), if back { "" } else { ", which is copied" })
                })?;
            }
        }
    }
    Ok(())
}

/// Carry out one step. Moves across file systems copy and then delete. Returns where the
/// file went, and what went wrong after it got there.
pub fn run(step: &Step, op: Op) -> Result<(PathBuf, Option<String>), String> {
    let dst = step.dst.clone()?;
    let src = Path::new(&step.src);
    let taken = |from: &Path, to: &Path| to.exists() && (op == Op::Copy || !same_file(from, to));
    if taken(src, &dst) {
        return Err(format!("{} already exists", dst.display()));
    }
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    // A hybrid WavPack's correction file goes along, and first: without it the other is lossy.
    let along = crate::wavpack::existing_correction(&step.src).map(|c| (PathBuf::from(c), PathBuf::from(crate::wavpack::correction(&dst.to_string_lossy()))));
    if let Some((from, to)) = &along {
        if taken(from, to) {
            return Err(format!("{} already exists", to.display()));
        }
        carry(from, to, op)?;
    }
    if let Err(e) = carry(src, &dst, op) {
        if let Some((from, to)) = &along {
            // Only where the file itself stayed.
            if src.exists() && (!dst.exists() || same_file(src, &dst)) {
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

/// Is this a track of a disc image (whose one file holds them all)?
pub fn on_image(t: &Track) -> bool {
    t.subtrack != 0 && t.path.to_lowercase().ends_with(".iso")
}

/// Can Look up tags name this track's file: an audio file by itself, or a disc image?
pub fn nameable(t: &Track) -> bool {
    !crate::vfs::is_remote(&t.path) && (on_image(t) || (t.subtrack == 0 && !t.path.to_lowercase().ends_with(".cue")))
}

/// The tags that are the same on every song that has them: what names a whole disc.
pub fn shared(songs: &[titlefmt::Fields]) -> titlefmt::Fields {
    let mut all = titlefmt::Fields::new();
    let mut differ = std::collections::HashSet::new();
    for (k, v) in songs.iter().flatten() {
        if all.entry(k.clone()).or_insert_with(|| v.clone()) != v {
            differ.insert(k);
        }
    }
    all.retain(|k, _| !differ.contains(k));
    all
}

/// New names in the same folder from tags: an audio file's own, or for a disc image's tracks the
/// disc's (`shared`). A file whose tags lack something the pattern needs
/// keeps its name.
pub fn plan_names(items: &[(Track, titlefmt::Fields)], pattern: &str, disc_pattern: &str) -> Vec<Step> {
    let (mut seen, mut taken) = (std::collections::HashSet::new(), std::collections::HashSet::new());
    items
        .iter()
        .filter(|(t, _)| nameable(t) && seen.insert(t.path.as_str()))
        .map(|(t, fields)| {
            let src = Path::new(&t.path);
            let ext = src.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
            let dst = match titlefmt::complete(if on_image(t) { disc_pattern } else { pattern }, fields) {
                None => Err("the XML has no tag for part of the name".into()),
                Some(name) => {
                    let dst = src.with_file_name(format!("{}{ext}", titlefmt::sanitize(&name.replace('/', "-"))));
                    if dst == src {
                        Err("already named that".into())
                    } else if dst.exists() && !same_but_case(src, &dst) {
                        Err(format!("{} already exists", dst.file_name().unwrap_or_default().to_string_lossy()))
                    } else if !taken.insert(dst.to_string_lossy().to_lowercase()) {
                        Err("another selected file gets the same name".into())
                    } else {
                        Ok(dst)
                    }
                }
            };
            Step { src: t.path.clone(), dst }
        })
        .collect()
}

/// Windows and macOS find a file by any spelling of its name, so a new one can seem to be there already.
fn same_but_case(a: &Path, b: &Path) -> bool {
    // A disk of macOS' may tell capitals apart all the same: then the other one is another file.
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        let number = |p: &Path| std::fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()));
        if number(b).is_some_and(|n| number(a) != Some(n)) {
            return false;
        }
    }
    cfg!(any(windows, target_os = "macos")) && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Rename a file within its folder, and with it the XML that holds its tags. Never copies.
pub fn rename_tagged(step: &Step) -> Result<PathBuf, String> {
    let dst = step.dst.clone()?;
    let src = Path::new(&step.src);
    let name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let same = same_but_case(src, &dst);
    if dst.exists() && !same {
        return Err(format!("{} already exists", name(&dst)));
    }
    let rename = |a: &Path, b: &Path| {
        std::fs::rename(a, b).map_err(|e| match e.raw_os_error() {
            Some(32) if cfg!(windows) => format!("{} is in use: stop playing it, then try again", name(a)),
            _ => format!("{}: {e}", name(a)),
        })
    };
    let undo = |e: String| {
        let _ = std::fs::rename(&dst, src);
        e
    };
    if step.src.to_lowercase().ends_with(".iso") {
        let (from, to) = (src.with_extension("xml"), dst.with_extension("xml"));
        // An XML with the new name is fine only as this disc's one and only.
        if to.exists() && !same && (from.exists() || !crate::metabase::belongs(&to, &step.src)) {
            return Err(format!("{} already exists", name(&to)));
        }
        rename(src, &dst)?;
        if from.exists() {
            rename(&from, &to).map_err(undo)?;
        }
    } else {
        // A hybrid WavPack's correction file goes along, and first: without it the other is lossy.
        let along = crate::wavpack::existing_correction(&step.src).map(|c| (PathBuf::from(c), PathBuf::from(crate::wavpack::correction(&dst.to_string_lossy()))));
        let back = |e: String| {
            if let Some((from, to)) = &along {
                let _ = std::fs::rename(to, from);
            }
            e
        };
        if let Some((from, to)) = &along {
            if to.exists() && !same {
                return Err(format!("{} already exists", name(to)));
            }
            rename(from, to)?;
        }
        rename(src, &dst).map_err(back)?;
        crate::metabase::follow(&step.src, &dst.to_string_lossy(), false).map_err(|e| back(undo(format!("{e:#}"))))?;
    }
    Ok(dst)
}

/// Delete a file with `gone` (for good, or to the trash), and a hybrid WavPack's correction file after it: only when the .wv itself went, as
/// the other one alone is lossy music. An error means that the file is still there; else, what is left of it.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn delete(path: &str, gone: impl Fn(&Path) -> Result<(), String>) -> Result<Option<String>, String> {
    let along = crate::wavpack::existing_correction(path);
    gone(Path::new(path)).map_err(|e| format!("{path}: {e}"))?;
    Ok(along.and_then(|c| gone(Path::new(&c)).err().map(|e| format!("{c}: {e}"))))
}

/// The size of these files together, each counted once however many tracks it holds.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn total_size<'a>(paths: impl Iterator<Item = &'a str>) -> u64 {
    paths.collect::<std::collections::HashSet<_>>().into_iter().map(crate::vfs::size).sum()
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
    fn names_from_tags() {
        let dir = std::env::temp_dir().join(format!("barfoo-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let item = |file: &str, subtrack: u32, tags: &[(&str, &str)]| {
            std::fs::write(dir.join(file), file).unwrap();
            let t = Track { path: dir.join(file).to_string_lossy().into_owned(), subtrack, ..Default::default() };
            (t, tags.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<titlefmt::Fields>())
        };
        let song = |artist: &str| [("album", "Mix"), ("artist", artist)].map(|(k, v)| (k.to_string(), v.to_string())).into_iter().collect::<titlefmt::Fields>();
        let mix = shared(&[song("One"), song("Two"), song("One")]);
        let items = vec![
            item("a.dts", 0, &[("title", "AC/DC"), ("tracknumber", "1")]),
            item("b.dts", 0, &[("tracknumber", "2")]),
            item("c.dts", 0, &[("title", "AC/DC"), ("tracknumber", "1")]),
            (item("d.iso", 1, &[]).0, mix.clone()),
            (item("d.iso", 2, &[]).0, mix.clone()),
            item("e.iso", 1, &[("album", "Solo"), ("artist", "One")]),
            item("f.cue", 1, &[("title", "x"), ("tracknumber", "1")]),
        ];
        std::fs::write(dir.join("d.xml"), "disc tags").unwrap();
        std::fs::write(dir.join("One - Solo.xml"), "<root><store id=\"other\"/></root>").unwrap();
        let store = |id: &str, v: &str| format!("<store id=\"{id}\" type=\"FILE\"><track id=\"0\"><meta name=\"COMMENT\" value=\"{v}\"/></track></store>");
        std::fs::write(dir.join("barfoo.xml"), format!("<root>{}{}{}</root>", store("01. AC-DC.dts", "stale"), store("a.dts", "mine"), store("c.dts", "c"))).unwrap();
        let steps = plan_names(&items, DEFAULT_RENAME, DEFAULT_DISC);
        assert_eq!(steps.len(), 5, "one per file, none for a cue sheet");
        assert_eq!(steps[0].dst.as_ref().unwrap(), &dir.join("01. AC-DC.dts"));
        assert!(steps[1].dst.is_err() && steps[2].dst.is_err());
        assert_eq!(steps[3].dst.as_ref().unwrap(), &dir.join("Mix.iso"), "its songs have different artists");
        assert_eq!(steps[4].dst.as_ref().unwrap(), &dir.join("One - Solo.iso"));
        rename_tagged(&steps[0]).unwrap();
        assert!(dir.join("01. AC-DC.dts").exists() && !dir.join("a.dts").exists());
        let xml = std::fs::read_to_string(dir.join("barfoo.xml")).unwrap();
        assert!(xml.contains("mine") && !xml.contains("stale") && !xml.contains("a.dts") && xml.contains("c.dts"), "{xml}");
        let hybrid = |n: &str| Step { src: dir.join("h.wv").to_string_lossy().into_owned(), dst: Ok(dir.join(n)) };
        for (n, what) in [("h.wv", "main"), ("h.wvc", "rest"), ("taken.wvc", "other")] {
            std::fs::write(dir.join(n), what).unwrap();
        }
        assert!(rename_tagged(&hybrid("taken.wv")).is_err() && dir.join("h.wv").exists() && dir.join("h.wvc").exists());
        rename_tagged(&hybrid("new.wv")).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("new.wvc")).unwrap(), "rest");
        assert!(dir.join("new.wv").exists() && !dir.join("h.wv").exists() && !dir.join("h.wvc").exists());
        rename_tagged(&steps[3]).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("Mix.xml")).unwrap(), "disc tags");
        assert!(dir.join("Mix.iso").exists() && !dir.join("d.iso").exists() && !dir.join("d.xml").exists());
        assert!(rename_tagged(&steps[4]).unwrap_err().contains("already exists"), "another disc's XML has that name");
        assert!(dir.join("e.iso").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn move_and_rename() {
        let root = crate::testing::Folder::new("fileops");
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
    }

    /// A hybrid WavPack's two files stay together, or both stay where they are.
    #[test]
    fn correction_files_go_along() {
        let root = crate::testing::Folder::new("fileops-wvc");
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
    }

    /// Where the original can't be deleted neither of the two is moved.
    #[cfg(windows)]
    #[test]
    fn half_a_move_is_undone() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = crate::testing::Folder::new("fileops-held");
        for held in ["a.wv", "a.wvc"] {
            for name in ["a.wv", "a.wvc"] {
                std::fs::write(root.join(name), name).unwrap();
            }
            // Others may read it, but not delete it.
            let _open = std::fs::File::options().read(true).share_mode(1).open(root.join(held)).unwrap();
            let step = Step { src: root.join("a.wv").to_string_lossy().into_owned(), dst: Ok(root.join("b.wv")) };
            let e = run(&step, Op::Move).unwrap_err();
            assert!(e.contains(held), "{e}");
            let mut names: Vec<_> = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name()).collect();
            names.sort();
            assert_eq!(names, ["a.wv", "a.wvc"], "{held} held");
        }
    }

    /// A name whose capitals change only: the file and what goes with it are renamed, and a real clash is still refused.
    #[test]
    fn other_capitals() {
        let root = crate::testing::Folder::new("fileops-case");
        for (name, what) in [("track.wv", "main"), ("track.wvc", "rest"), ("other.wv", "other")] {
            std::fs::write(root.join(name), what).unwrap();
        }
        let item = |name: &str, title: &str| {
            let t = Track { path: root.join(name).to_string_lossy().into_owned(), ..Default::default() };
            (t, titlefmt::Fields::from([("title".to_string(), title.to_string())]))
        };
        assert!(plan(&[item("other.wv", "track")], Op::Rename, None, "%title%")[0].dst.is_err());
        if cfg!(any(windows, target_os = "macos")) {
            assert!(plan(&[item("other.wv", "TRACK")], Op::Rename, None, "%title%")[0].dst.is_err());
            assert!(plan(&[item("track.wv", "Track")], Op::Copy, None, "%title%")[0].dst.is_err());
            assert!(plan(&[item("track.wv", "New"), item("other.wv", "NEW")], Op::Rename, None, "%title%")[1].dst.is_err());
        }
        let steps = plan(&[item("track.wv", "Track")], Op::Rename, None, "%title%");
        run(&steps[0], Op::Rename).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["Track.wv", "Track.wvc", "other.wv"]);
        // A link whose name differs from the file's only in capitals doesn't take the file's place.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            std::os::unix::fs::symlink(root.join("other.wv"), root.join("Other.wv")).unwrap();
            assert!(plan(&[item("Other.wv", "other")], Op::Rename, None, "%title%")[0].dst.is_err());
        }
    }

    /// A copy that fails in the middle leaves nothing behind, and one that fits has its own date.
    #[test]
    fn copies_are_whole_or_not_there() {
        let root = crate::testing::Folder::new("fileops-part");
        let (a, b) = (root.join("a.flac"), root.join("b.flac"));
        std::fs::write(&a, "music").unwrap();
        let half = |_: &Path, to: &Path| {
            assert!(!b.exists());
            std::fs::write(to, "mu")?;
            Err(std::io::Error::other("no room"))
        };
        assert!(carry_with(&a, &b, Op::Copy, half).unwrap_err().contains("no room"));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        carry(&a, &b, Op::Copy).unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "music");
        assert_eq!(std::fs::metadata(&a).unwrap().modified().unwrap(), std::fs::metadata(&b).unwrap().modified().unwrap());
        assert_eq!(total_size([&a, &b, &a].map(|p| p.to_str().unwrap()).into_iter()), 10);
        // One that can't be written to, as from a CD-R.
        let c = root.join("c.flac");
        let set = |p: &Path, on: bool| {
            let mut rights = std::fs::metadata(p).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            rights.set_readonly(on);
            std::fs::set_permissions(p, rights).unwrap();
        };
        set(&a, true);
        carry(&a, &c, Op::Copy).unwrap();
        assert!(std::fs::metadata(&c).unwrap().permissions().readonly());
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "music");
        [&a, &c].iter().for_each(|p| set(p, false));
    }

    /// The .wvc stays where its .wv can't be deleted.
    #[test]
    fn deleted_together() {
        let root = crate::testing::Folder::new("fileops-delete");
        let wv = root.join("a.wv");
        for name in ["a.wv", "a.wvc"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        let path = wv.to_string_lossy();
        let remove = |p: &Path| std::fs::remove_file(p).map_err(|e| e.to_string());
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _open = std::fs::File::options().read(true).share_mode(0).open(&wv).unwrap();
            assert!(delete(&path, remove).is_err());
            assert!(wv.exists() && root.join("a.wvc").exists());
        }
        assert!(delete(&path, |p| if p == wv { Err("in use".into()) } else { remove(p) }).is_err());
        assert!(root.join("a.wvc").exists());
        assert!(delete(&path, |p| if p != wv { Err("in use".into()) } else { remove(p) }).unwrap().unwrap().contains("a.wvc: in use"));
        std::fs::write(&wv, "x").unwrap();
        assert_eq!(delete(&path, remove), Ok(None));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn tags_in_barfoo_xml_go_along() {
        let root = crate::testing::Folder::new("fileops-xml");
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
        // To where it is, by another spelling of its folder.
        let same = if cfg!(windows) { root.join("A") } else { root.join("link") };
        #[cfg(unix)]
        std::os::unix::fs::symlink(&a, &same).unwrap();
        run(&step(path(&a, "two.wav"), same.join("two.wav")), Op::Move).unwrap();
        assert_eq!(title(path(&a, "two.wav")).as_deref(), Some("Two"));
        // The last file moved out takes the folder's barfoo.xml with it.
        run(&step(path(&a, "two.wav"), b.join("two.wav")), Op::Move).unwrap();
        assert!(!a.join("barfoo.xml").exists());
        assert_eq!(title(path(&b, "two.wav")).as_deref(), Some("Two"));
    }
}

