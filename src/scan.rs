//! Expand files and folders into probed tracks on background threads.

use crate::fpl::Pick;
use crate::isoformat::Version;
use crate::readers::MAX as MAX_READERS;
use crate::track::Track;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub fn is_audio(p: &Path) -> bool {
    // A Blu-ray folder joins by its BDMV/index.bdmv (not the copy in BDMV/BACKUP/).
    if crate::bluray::is_folder_disc(&p.to_string_lossy()) {
        return true;
    }
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| crate::config::AUDIO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// All audio files under the given paths, each folder's in file-name order.
pub fn expand(paths: &[PathBuf]) -> Vec<String> {
    wanted(paths).into_iter().map(|w| w.path).collect()
}

/// A file to add.
pub struct Wanted {
    pub path: String,
    /// Only these of its tracks, where a playlist file names them (.fpl). Empty: as if it were added by itself.
    picks: Vec<Pick>,
}

impl Wanted {
    fn all(path: String) -> Self {
        Wanted { path, picks: Vec::new() }
    }

    /// Its tracks, read from the file itself.
    pub fn probe(&self) -> anyhow::Result<Vec<Track>> {
        if self.picks.is_empty() {
            return crate::decode::probe(&self.path);
        }
        let (tracks, versions) = crate::decode::probe_versions(&self.path)?;
        Ok(crate::fpl::choose(&self.path, &tracks, &versions, &self.picks))
    }

    /// Its tracks as `probe` gives them. What is picked already isn't asked about.
    fn read(&self, probe: fn(&str, bool) -> (anyhow::Result<crate::filecache::Read>, bool), asking: bool) -> (anyhow::Result<crate::filecache::Read>, bool) {
        let (read, fresh) = probe(&self.path, asking || !self.picks.is_empty());
        if self.picks.is_empty() {
            return (read, fresh);
        }
        let chosen = |r: crate::filecache::Read| crate::filecache::Read { tracks: crate::fpl::choose(&self.path, &r.tracks, &r.versions, &self.picks), versions: Vec::new() };
        (read.map(chosen), fresh)
    }
}

/// `expand`, with the tracks that playlist files pick out of files with several.
pub fn wanted(paths: &[PathBuf]) -> Vec<Wanted> {
    expand_counted(paths, &AtomicUsize::new(0))
}

/// `wanted`, counting files found into `found` as it goes.
fn expand_counted(paths: &[PathBuf], found: &AtomicUsize) -> Vec<Wanted> {
    let mut files: Vec<Wanted> = Vec::new();
    let mut named = Vec::new();
    open_playlists(paths, &mut Vec::new(), &mut 0, &mut named);
    for (p, pick) in named {
        let s = p.to_string_lossy();
        if let Some(pick) = pick {
            // A disc's tracks mostly come one after the other: it is read once for them.
            match files.last_mut().filter(|l| !l.picks.is_empty() && l.path == s) {
                Some(last) => last.picks.push(pick),
                None => files.push(Wanted { path: s.into_owned(), picks: vec![pick] }),
            }
        } else if crate::vfs::is_remote(&s) {
            let mut all = Vec::new();
            if crate::vfs::is_dir(&s) {
                crate::vfs::walk(&s, &mut all);
                all.retain(|f| is_audio(Path::new(f)));
            } else {
                all.push(s.into_owned());
            }
            found.fetch_add(all.len(), Ordering::Relaxed);
            files.extend(all.into_iter().map(Wanted::all));
        } else if p.is_dir() {
            let mut all = Vec::new();
            walk(&p, found, &mut all);
            files.extend(all.into_iter().map(Wanted::all));
        } else {
            files.push(Wanted::all(s.into_owned()));
        }
    }
    // An album file covered by a cue sheet is added through the sheet, not also whole.
    let covered: std::collections::HashSet<PathBuf> = in_sheets(&files).iter().map(|f| same_file(f)).collect();
    if !covered.is_empty() {
        files.retain(|f| !f.picks.is_empty() || !covered.contains(&same_file(Path::new(&f.path))));
    }
    files
}

/// The files that cue sheets among these cover, but for sheets of which only some tracks are wanted. Sheets are read side by side: on a share each takes a few round trips.
fn in_sheets(files: &[Wanted]) -> Vec<PathBuf> {
    let sheets: Vec<&String> = files.iter().filter(|f| f.picks.is_empty()).map(|f| &f.path).filter(|f| f.to_ascii_lowercase().ends_with(".cue")).collect();
    let (next, all) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|s| {
        for _ in 0..sheets.len().min(8) {
            s.spawn(|| {
                while let Some(f) = sheets.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let found = crate::cue::referenced_files(f);
                    all.lock().unwrap().extend(found);
                }
            });
        }
    });
    all.into_inner().unwrap()
}

/// A folder that is listed, or what is in it.
struct Folder {
    path: PathBuf,
    /// Without links, the folders in which links were followed to get here.
    through: Vec<PathBuf>,
}

enum Item {
    File(String),
    /// By its number.
    Folder(usize),
}

/// What is left to list, and what was found.
#[derive(Default)]
struct Listing {
    left: Vec<(usize, Folder)>,
    /// By the folders' numbers.
    found: Vec<Vec<Item>>,
    /// Where something couldn't be looked into.
    failed: Vec<(PathBuf, std::io::Error)>,
    busy: usize,
}

/// The music in a folder and all those in it, in the order of the names, onto `files`. Many folders are listed at once: on a share each takes
/// some round trips.
fn walk(root: &Path, found: &AtomicUsize, files: &mut Vec<String>) {
    let all = Mutex::new(Listing { left: vec![(0, Folder { path: root.to_path_buf(), through: Vec::new() })], found: vec![Vec::new()], failed: Vec::new(), busy: 0 });
    let more = std::sync::Condvar::new();
    let work = |first: bool| {
        // Whatever ends this thread, the others don't wait for it.
        struct Busy<'a>(&'a Mutex<Listing>, &'a std::sync::Condvar);
        impl Drop for Busy<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).busy -= 1;
                self.1.notify_all();
            }
        }
        let mut now = all.lock().unwrap();
        loop {
            let Some((number, folder)) = now.left.pop() else {
                if now.busy == 0 {
                    return;
                }
                now = more.wait(now).unwrap();
                continue;
            };
            now.busy += 1;
            drop(now);
            let busy = Busy(&all, &more);
            let mut failed = Vec::new();
            let listed = list(&folder, &mut failed);
            let music = listed.iter().filter(|e| e.is_err()).count();
            found.fetch_add(music, Ordering::Relaxed);
            let mut lists = all.lock().unwrap();
            lists.failed.append(&mut failed);
            let items = listed.into_iter().map(|e| match e {
                Err(file) => Item::File(file),
                Ok(folder) => {
                    let number = lists.found.len();
                    lists.found.push(Vec::new());
                    lists.left.push((number, folder));
                    Item::Folder(number)
                }
            });
            let items = items.collect();
            lists.found[number] = items;
            drop(lists);
            drop(busy);
            if first {
                return;
            }
            now = all.lock().unwrap();
        }
    };
    work(true);
    let folders = all.lock().unwrap().left.len();
    if folders > 0 {
        // One arm gains nothing by going to and fro.
        let threads = if crate::readers::start(std::iter::once(&*root.to_string_lossy())) <= 2 { 2 } else { 16 };
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| work(false));
            }
        });
    }
    let Listing { found: mut lists, failed, .. } = all.into_inner().unwrap_or_else(|e| e.into_inner());
    failed.iter().for_each(|(at, e)| not_listed(at, e));
    let mut open = vec![std::mem::take(&mut lists[0]).into_iter()];
    while let Some(folder) = open.last_mut() {
        match folder.next() {
            Some(Item::File(f)) => files.push(f),
            Some(Item::Folder(n)) => open.push(std::mem::take(&mut lists[n]).into_iter()),
            None => drop(open.pop()),
        }
    }
}

/// The folders (Ok) and the music (Err) in a folder, by name.
fn list(folder: &Folder, failed: &mut Vec<(PathBuf, std::io::Error)>) -> Vec<Result<Folder, String>> {
    let entries = match std::fs::read_dir(&folder.path) {
        Ok(entries) => entries,
        Err(e) => {
            failed.push((folder.path.clone(), e));
            return Vec::new();
        }
    };
    let mut names: Vec<(std::ffi::OsString, std::io::Result<std::fs::FileType>)> = Vec::new();
    for e in entries {
        match e {
            Ok(e) => names.push((e.file_name(), e.file_type())),
            Err(e) => {
                failed.push((folder.path.clone(), e));
                break;
            }
        }
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::with_capacity(names.len());
    for (name, kind) in names {
        let path = folder.path.join(name);
        let link = kind.as_ref().is_ok_and(|k| k.is_symlink());
        let kind = if link { std::fs::metadata(&path).map(|m| m.file_type()) } else { kind };
        match kind {
            Ok(k) if k.is_dir() => {
                let mut through = folder.through.clone();
                if link {
                    let (Ok(here), Ok(to)) = (folder.path.canonicalize(), path.canonicalize()) else { continue };
                    through.push(here);
                    // A link back to a folder above it has nothing more to give.
                    if through.iter().any(|t| t.starts_with(&to)) {
                        continue;
                    }
                }
                out.push(Ok(Folder { path, through }));
            }
            Ok(k) if k.is_file() && is_audio(&path) && !unfinished(&path) => out.push(Err(path.to_string_lossy().into_owned())),
            Ok(_) => {}
            Err(e) => failed.push((path, e)),
        }
    }
    out
}

/// Is this what a conversion or an edit of tags leaves when barfoo is broken off (`tags::beside`, and the converter's own names)?
fn unfinished(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().strip_prefix('.').is_some_and(|n| n.starts_with("barfoo-") || n.contains(".barfoo-")))
}

/// Tell of a folder, or a link to music, that couldn't be looked into: what is there is missing from the playlist.
fn not_listed(at: &Path, e: &std::io::Error) {
    // One that leads nowhere and isn't music is no loss.
    if e.kind() != std::io::ErrorKind::NotFound || is_audio(at) {
        crate::errlog::report(&at.to_string_lossy(), &format!("not added: {e}"));
    }
}

/// A path to tell whether two name one file: a sheet may write a name in other capitals than its folder has, where
/// that makes no difference.
fn same_file(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    // macOS also takes an accented letter for the same as the letter and its accent: there the file's number tells.
    #[cfg(target_os = "macos")]
    if !s.is_ascii() {
        use std::os::unix::fs::MetadataExt;
        if let Ok(m) = std::fs::symlink_metadata(p) {
            return format!("{}:{}", m.dev(), m.ino()).into();
        }
    }
    if cfg!(any(windows, target_os = "macos")) || crate::vfs::has_scheme(&s, "smb://") { s.to_lowercase().into() } else { p.into() }
}

/// `paths` with the files that playlist files (.m3u, .fpl) name in their place, and the disc a tag
/// XML belongs to in its. Only for a playlist
/// file added itself: those in an added folder are passed over, as they mostly name the music
/// beside them, which would then be added twice.
///
/// `within`: the playlist files that these were named in, one inside the other. `more`: how many of those that others name were opened.
fn open_playlists(paths: &[PathBuf], within: &mut Vec<PathBuf>, more: &mut usize, out: &mut Vec<(PathBuf, Option<Pick>)>) {
    for p in paths {
        let s = p.to_string_lossy();
        if crate::xmllist::is_xml(&s) && !crate::vfs::is_dir(&s) {
            match crate::xmllist::music(&s) {
                // Dropped together with its disc, that is one disc.
                Ok(found) => out.extend(found.into_iter().filter(|f| !paths.contains(f)).map(|f| (f, None))),
                Err(e) => crate::errlog::report(&s, &format!("not added: {e:#}")),
            }
            continue;
        }
        let fpl = crate::fpl::is_fpl(&s);
        if !(fpl || crate::m3u::is_m3u(&s)) || crate::vfs::is_dir(&s) {
            out.push((p.clone(), None));
            continue;
        }
        // One may name another, but not itself, straight or through others: that would have no end.
        let this = same_file(p);
        if within.contains(&this) {
            continue;
        }
        if within.len() > 4 {
            crate::errlog::report(&s, "not added: too many playlist files inside one another");
            continue;
        }
        // A few that name each other many times over would be opened without an end.
        if !within.is_empty() {
            if *more >= 1000 || out.len() > 1_000_000 {
                if *more < usize::MAX {
                    crate::errlog::report(&s, "not added: too many playlist files inside others");
                }
                *more = usize::MAX;
                continue;
            }
            *more += 1;
        }
        let read = if fpl { crate::fpl::read(&s) } else { crate::m3u::read(&s).map(|list| (list, Vec::new())) };
        match read {
            Ok((list, picks)) => {
                if let Some(what) = list.problem() {
                    crate::errlog::report(&s, &what);
                }
                // foobar2000's name tracks only, never other playlist files.
                if fpl {
                    out.extend(list.found.into_iter().zip(picks));
                    continue;
                }
                within.push(this);
                open_playlists(&list.found, within, more, out);
                within.pop();
            }
            Err(e) => crate::errlog::report(&s, &format!("not added: {e:#}")),
        }
    }
}

/// A file that is often found among music and isn't any: no loss.
fn stray(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".cue") || crate::track::file_name(path).starts_with("._")
}

/// How far an add has got, for the status bar.
#[derive(Default)]
pub struct Progress {
    /// Audio files found so far while the folders are listed.
    pub found: AtomicUsize,
    /// Files to read (set once listing is done), and files done.
    pub total: AtomicUsize,
    pub read: AtomicUsize,
    /// Of those done, the ones not remembered from before (`filecache`).
    pub fresh: AtomicUsize,
    /// Files read at once just now, and files read per second (f64 bits; 0 until measured).
    pub active: AtomicUsize,
    pub rate: AtomicU64,
    pub listed: AtomicBool,
    pub finished: AtomicBool,
}

/// A disc with more than one version of its music, waiting to hear which to add.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub struct Offer {
    pub path: String,
    pub versions: Vec<Version>,
    /// More files of the same add come after it.
    pub more: bool,
    pub reply: Sender<Answer>,
}

/// The versions to add (none: leave the disc out), by index.
pub struct Answer {
    pub chosen: Vec<usize>,
    /// Do likewise for the discs still to come in this add.
    pub same: bool,
}

/// The tracks of the chosen versions.
fn keep(mut tracks: Vec<Track>, versions: &[Version], chosen: &[usize]) -> Vec<Track> {
    tracks.retain(|t| chosen.iter().any(|&i| versions[i].has(t.subtrack)));
    // DVD-Audio songs are numbered through all the titles listed, and named after theirs when
    // there are several: count again over what is left. DVD-Video songs keep theirs.
    let stand_in = |t: &Track| t.title.starts_with("Title ") && t.title.contains(" Track ");
    if tracks.iter().all(|t| stand_in(t) && crate::dvdv::locate(t.subtrack).is_none()) {
        for (i, t) in tracks.iter_mut().enumerate() {
            t.track_no = (i + 1).to_string();
            if chosen.len() == 1 {
                t.title = format!("Track {}", i + 1);
            }
        }
    }
    tracks
}

/// Probe in parallel but deliver tracks in file order. `tag` is passed back with every batch.
/// With `ask`, a disc with several versions is offered there, and those after it wait for the
/// answer (they are read meanwhile); otherwise ISO Track Loading picks.
pub fn spawn<T: Copy + Send + 'static>(paths: Vec<PathBuf>, tag: T, tx: Sender<(T, Vec<Track>)>, ask: Option<Sender<Offer>>) -> Arc<Progress> {
    spawn_with(paths, tag, tx, ask, crate::filecache::probe)
}

/// `spawn`, reading each file with `probe`.
fn spawn_with<T: Copy + Send + 'static>(
    paths: Vec<PathBuf>,
    tag: T,
    tx: Sender<(T, Vec<Track>)>,
    ask: Option<Sender<Offer>>,
    probe: fn(&str, bool) -> (anyhow::Result<crate::filecache::Read>, bool),
) -> Arc<Progress> {
    let ask = ask.filter(|_| crate::isoformat::asking());
    let progress = Arc::new(Progress::default());
    let p = progress.clone();
    std::thread::spawn(move || {
        // Finished however this ends.
        struct Done(Arc<Progress>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.finished.store(true, Ordering::Relaxed);
            }
        }
        let _done = Done(p.clone());
        let files = expand_counted(&paths, &p.found);
        let n = files.len();
        p.total.store(n, Ordering::Relaxed);
        p.active.store(crate::readers::start(files.iter().map(|f| f.path.as_str())), Ordering::Relaxed);
        p.listed.store(true, Ordering::Relaxed);
        let next = AtomicUsize::new(0);
        let results: Mutex<std::collections::BTreeMap<usize, (Vec<Track>, Vec<Version>)>> = Mutex::default();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for w in 0..MAX_READERS {
                let (p, files, next, results, stop, asking) = (&p, &files, &next, &results, &stop, ask.is_some());
                s.spawn(move || loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    // Only the first `active` readers work; the rest wait their turn.
                    if w >= p.active.load(Ordering::Relaxed) {
                        if next.load(Ordering::Relaxed) >= n {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        continue;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        return;
                    }
                    let f = &files[i].path;
                    let (read, fresh) = match std::panic::catch_unwind(|| files[i].read(probe, asking)) {
                        Ok((read, fresh)) => (Ok(read), fresh),
                        Err(p) => (Err(p), true),
                    };
                    if fresh {
                        p.fresh.fetch_add(1, Ordering::Relaxed);
                    }
                    let tracks = match read {
                        Ok(Ok(r)) => (r.tracks, r.versions),
                        Ok(Err(e)) => {
                            // What can't be read (damage, copy protection) is reported rather than left out without a word. But a sheet
                            // often lies beside the tracks that were made of its file, and macOS puts "._" files beside others.
                            if let Err(e) = crate::vfs::File::open(f).map_err(anyhow::Error::from).and(if stray(f) { Ok(()) } else { Err(e) }) {
                                crate::errlog::report(f, &format!("not added: {e:#}"));
                            }
                            Default::default()
                        }
                        // A file that trips a fault in barfoo's own reading is reported and
                        // left out; the add waits for every file, so it must still count.
                        Err(p) => {
                            crate::errlog::report(f, &format!("not added: barfoo failed reading it ({})", crate::errlog::panic_text(&*p)));
                            Default::default()
                        }
                    };
                    results.lock().unwrap().insert(i, tracks);
                    p.read.fetch_add(1, Ordering::Relaxed);
                });
            }
            // Hand over what is ready, in order, and tune the number of readers.
            let (mut delivered, mut last_send) = (0usize, std::time::Instant::now());
            let mut pending: Vec<Track> = Vec::new();
            // The choice to repeat for the discs still to come.
            let mut same: Option<Vec<Version>> = None;
            let (mut tuner, mut tuned) = (crate::readers::Tuner::new(), 0);
            // Files done and those of them read by then, and the readers there were before remembered files took over: those are only looked at,
            // by all readers there can be.
            let (mut before, mut readers) = ((0, 0), None);
            while delivered < n {
                std::thread::sleep(std::time::Duration::from_millis(if n < 50 { 20 } else { 100 }));
                loop {
                    let Some((tracks, versions)) = results.lock().unwrap().remove(&delivered) else { break };
                    let tracks = match (&ask, &same) {
                        _ if versions.is_empty() => tracks,
                        (Some(_), Some(like)) => keep(tracks, &versions, &crate::isoformat::like(like, &versions)),
                        (Some(ask), None) if versions.len() > 1 => {
                            // What comes before the disc shows while the question is open.
                            if !pending.is_empty() && tx.send((tag, std::mem::take(&mut pending))).is_err() {
                                stop.store(true, Ordering::Relaxed);
                                return;
                            }
                            let (reply, answer) = std::sync::mpsc::channel();
                            let offer = Offer { path: files[delivered].path.clone(), versions: versions.clone(), more: delivered + 1 < n, reply };
                            let answer = ask.send(offer).ok().and_then(|_| answer.recv().ok());
                            let chosen = answer.as_ref().map(|a| a.chosen.clone()).unwrap_or_default();
                            if answer.is_some_and(|a| a.same) && !chosen.is_empty() {
                                same = Some(chosen.iter().map(|&i| versions[i].clone()).collect());
                            }
                            keep(tracks, &versions, &chosen)
                        }
                        _ => tracks,
                    };
                    pending.extend(tracks);
                    delivered += 1;
                }
                if !pending.is_empty() && (pending.len() >= 256 || last_send.elapsed().as_millis() >= 500 || delivered == n) {
                    // In small batches: remembered files come by the thousand.
                    while !pending.is_empty() {
                        let rest = pending.split_off(pending.len().min(500));
                        if tx.send((tag, std::mem::replace(&mut pending, rest))).is_err() {
                            stop.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                    last_send = std::time::Instant::now();
                }
                crate::filecache::flush();
                let now = (p.read.load(Ordering::Relaxed), p.fresh.load(Ordering::Relaxed));
                if now.1 > before.1 {
                    if let Some(n) = readers.take() {
                        p.active.store(n, Ordering::Relaxed);
                        (tuner, tuned) = (crate::readers::Tuner::new(), now.1);
                    }
                } else if now.0 > before.0 && readers.is_none() {
                    readers = Some(p.active.swap(MAX_READERS, Ordering::Relaxed));
                }
                before = now;
                if readers.is_none() {
                    if let Some(rate) = tuner.update(now.1 - tuned, &p.active) {
                        p.rate.store(rate.to_bits(), Ordering::Relaxed);
                    }
                }
            }
            if !pending.is_empty() {
                let _ = tx.send((tag, pending));
            }
        });
    });
    progress
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An album isn't added whole beside the tracks of its cue sheet, whatever capitals the sheet names it in.
    #[cfg(windows)]
    #[test]
    fn covered_in_other_capitals() {
        let d = crate::cue::tests::Folder::new("covered");
        d.wav("album.wav", 2);
        d.wav("sub/Album.wav", 2);
        d.wav("other.wav", 2);
        let sheet = |name: &str| format!("FILE \"{name}\" WAVE\nTRACK 01 AUDIO\nINDEX 01 0:0:0\n");
        let cue = d.put("x.cue", sheet("Album.WAV"));
        let dir = Path::new(&cue).parent().unwrap().to_path_buf();
        let found = || expand(&[dir.clone()]).iter().map(|f| Path::new(f).strip_prefix(&dir).unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(found(), ["other.wav", r"sub\Album.wav", "x.cue"]);
        d.put("x.cue", sheet("SUB/album.WAV") + &sheet("Album.wav"));
        assert_eq!(found(), ["other.wav", "x.cue"]);
    }

    /// One playlist file that names another a thousand times doesn't open it without an end.
    #[test]
    fn playlists_inside_others_have_an_end() {
        let dir = crate::testing::Folder::new("scan-many");
        std::fs::write(dir.join("1.mp3"), b"").unwrap();
        std::fs::write(dir.join("inner.m3u"), "1.mp3\n").unwrap();
        std::fs::write(dir.join("outer.m3u"), "inner.m3u\n".repeat(1100)).unwrap();
        let mut out = Vec::new();
        open_playlists(&[dir.join("outer.m3u")], &mut Vec::new(), &mut 0, &mut out);
        assert_eq!(out.len(), 1000);
    }

    /// A file that a cue sheet names in other capitals isn't added a second time, and what can't be listed is reported.
    #[test]
    fn sheets_in_other_capitals_and_folders_out_of_reach() {
        let dir = crate::testing::Folder::new("scan-cue");
        std::fs::write(dir.join("album.flac"), b"").unwrap();
        std::fs::write(dir.join("other.flac"), b"").unwrap();
        // What was broken off isn't music.
        for name in [".other.barfoo-12-part0.flac", ".barfoo-12-0.tmp.mp3"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let name = if cfg!(windows) { "Album.FLAC" } else { "album.flac" };
        std::fs::write(dir.join("album.cue"), format!("FILE \"{name}\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n")).unwrap();
        let names = |v: Vec<String>| v.iter().map(|f| Path::new(f).file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(names(expand(&[dir.to_path_buf()])), ["album.cue", "other.flac"]);
        // Nor one whose accents the sheet writes in another way.
        #[cfg(target_os = "macos")]
        {
            let dir = crate::testing::Folder::new("scan-accents");
            std::fs::write(dir.join("Cafe\u{301}.flac"), b"").unwrap();
            std::fs::write(dir.join("a.cue"), "FILE \"Caf\u{e9}.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n").unwrap();
            assert_eq!(names(expand(&[dir.to_path_buf()])), ["a.cue"]);
        }
        let before = crate::errlog::reported_here();
        for name in ["gone.flac", "gone.txt"] {
            not_listed(&dir.join(name), &std::fs::read_dir(dir.join(name)).unwrap_err());
        }
        assert_eq!(crate::errlog::reported_here(), before + 1);
        // Where a folder can be closed off, the rest is found all the same.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let closed = dir.join("closed");
            std::fs::create_dir(&closed).unwrap();
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0)).unwrap();
            if std::fs::read_dir(&closed).is_err() {
                assert_eq!(names(expand(&[dir.to_path_buf()])), ["album.cue", "other.flac"]);
                assert_eq!(crate::errlog::reported_here(), before + 2);
            }
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    /// Folders listed side by side give their music in the order of one after the other.
    #[test]
    fn folders_in_the_order_of_their_names() {
        let dir = crate::testing::Folder::new("scan-walk");
        for i in 0..400 {
            let folder = dir.join(format!("{}/{}{}", i % 7, i % 31, ["", "/b", "/B/c d"][i % 3]));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(format!("{i}.{}", ["flac", "txt", "MP3"][i % 3])), b"").unwrap();
            std::fs::write(folder.join(".wv"), b"").unwrap();
        }
        #[cfg(unix)]
        for (link, to) in [("0/up", "0"), ("1/there", "2"), ("2/back", "1"), ("3/one.flac", "0/0/0.flac"), ("gone", "nowhere")] {
            std::os::unix::fs::symlink(dir.join(to), dir.join(link)).unwrap();
        }
        let files = |e: walkdir::DirEntry| (e.file_type().is_file() && is_audio(e.path())).then(|| e.path().to_string_lossy().into_owned());
        let want: Vec<String> = walkdir::WalkDir::new(&dir).follow_links(true).sort_by_file_name().into_iter().filter_map(|e| files(e.ok()?)).collect();
        let (found, mut got) = (AtomicUsize::new(0), Vec::new());
        walk(&dir, &found, &mut got);
        assert!(want.len() > 100 && got == want, "{} of {}", got.len(), want.len());
        assert_eq!(found.into_inner(), want.len());
    }

    /// A DVD-Video's songs keep their numbers, also where only some have a title of their own.
    #[test]
    fn partly_tagged_songs_keep_their_numbers() {
        let song = |stream, n: u32| Track {
            subtrack: crate::dvdv::subtrack(2, stream, n as usize),
            title: if n <= 3 { format!("Song {n}") } else { format!("Title 2 Track {n}") },
            track_no: n.to_string(),
            ..Default::default()
        };
        let tracks: Vec<Track> = (0..2).flat_map(|s| (1..=10).map(move |n| (s, n))).map(|(s, n)| song(s, n)).collect();
        let version = |stream| Version {
            first: crate::dvdv::subtrack(2, stream, 1),
            count: 10,
            seconds: 600.0,
            format: crate::isoformat::Format::parse("AC-3 / lossy / 48kHz / 5.1").unwrap(),
            lang: String::new(),
            programme: 2,
            picked: stream == 0,
        };
        let kept = keep(tracks, &[version(0), version(1)], &[1]);
        assert_eq!(kept.iter().map(|t| t.track_no.as_str()).collect::<Vec<_>>(), ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]);
        assert_eq!((kept[2].title.as_str(), kept[3].title.as_str()), ("Song 3", "Title 2 Track 4"));
    }

    #[test]
    fn playlist_files() {
        let dir = crate::testing::Folder::new("scan-m3u");
        std::fs::create_dir_all(dir.join("album")).unwrap();
        for f in ["2.mp3", "1.mp3", "album/a.flac", "album/b.flac"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        // Another playlist, a folder, and itself.
        std::fs::write(dir.join("outer.m3u8"), "2.mp3\ninner.m3u\nalbum\n").unwrap();
        std::fs::write(dir.join("inner.m3u"), "1.mp3\n").unwrap();
        std::fs::write(dir.join("loop.m3u"), format!("1.mp3\n{}2.mp3\n", "loop.m3u\nround.m3u\n".repeat(50))).unwrap();
        std::fs::write(dir.join("round.m3u"), "loop.m3u\n").unwrap();
        let names = |p: PathBuf| -> Vec<String> {
            expand(&[p]).iter().map(|f| Path::new(f).file_name().unwrap().to_string_lossy().into_owned()).collect()
        };
        assert_eq!(names(dir.join("outer.m3u8")), ["2.mp3", "1.mp3", "a.flac", "b.flac"]);
        assert_eq!(names(dir.join("loop.m3u")), ["1.mp3", "2.mp3"]);
        // In a folder they are passed over.
        assert_eq!(names(dir.to_path_buf()), ["1.mp3", "2.mp3", "a.flac", "b.flac"]);
    }

    /// foobar2000's playlist: its order, what isn't there, and single tracks of a cue sheet, also beside the sheet's whole file.
    #[test]
    fn playlists_of_foobar2000() {
        let d = crate::cue::tests::Folder::new("scan-fpl");
        let a = d.wav("Bjørk 夜/a 100%25.wav", 2);
        let album = d.wav("album.wav", 6);
        let track = |n: u32| format!("TRACK 0{n} AUDIO\nTITLE \"T{n}\"\nINDEX 01 0:{}:0\n", (n - 1) * 2);
        let cue = d.put("x.cue", format!("FILE \"album.wav\" WAVE\n{}{}{}", track(1), track(2), track(3)));
        let at = |p: &str| format!("file://{p}");
        let made = crate::fpl::tests::Made::default()
            .track(&at(&cue), 3, 2.0, &[], false)
            .track(&at(&cue), 1, 2.0, &[], true)
            .track(&at(&a), 0, 2.0, &[], false)
            .bare(&at(&album), 0)
            .bare(&at(&format!("{album}.gone")), 0)
            .bare("unpack://zip|9|file://C:\\a.zip|b.wav", 0)
            .bare(&at(&a), 0)
            .bare(&at(&cue), 2);
        let list = d.put("list.fpl", made.file());
        let (read, picks) = crate::fpl::read(&list).unwrap();
        assert_eq!((read.found.len(), picks.len(), read.missing.len(), read.others), (6, 6, 1, 1));
        assert!(read.problem().unwrap().starts_with("1 of 7 files not found"));
        let want = ["x.cue 3", "x.cue 1", "a 0", "album 0", "a 0", "x.cue 2"];
        let name = |t: &Track| match t.subtrack {
            0 => format!("{} 0", Path::new(&t.path).file_stem().unwrap().to_string_lossy().split(' ').next().unwrap()),
            n => format!("x.cue {n}"),
        };
        let probed: Vec<String> = wanted(&[PathBuf::from(&list)]).iter().flat_map(|w| w.probe().unwrap()).map(|t| name(&t)).collect();
        assert_eq!(probed, want);
        // As the window adds it, and named in another playlist file.
        let outer = d.put("outer.m3u8", "list.fpl\n");
        let probe: fn(&str, bool) -> (anyhow::Result<crate::filecache::Read>, bool) =
            |p, _| (crate::decode::probe(p).map(|tracks| crate::filecache::Read { tracks, versions: Vec::new() }), true);
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_with(vec![outer.into()], (), tx, None, probe);
        let added: Vec<String> = rx.into_iter().flat_map(|(_, t): ((), Vec<Track>)| t).map(|t| name(&t)).collect();
        assert_eq!(added, want);
        // A damaged one adds nothing, and says so.
        let cut = d.put("cut.fpl", &made.file()[..100]);
        let before = crate::errlog::reported_here();
        assert!(expand(&[cut.into()]).is_empty());
        assert_eq!(crate::errlog::reported_here(), before + 1);
    }

    #[test]
    fn a_file_that_panics_is_left_out_and_the_add_ends() {
        let dir = crate::testing::Folder::new("scan");
        for n in ["1.flac", "2.flac", "3.flac"] {
            std::fs::write(dir.join(n), b"").unwrap();
        }
        let probe: fn(&str, bool) -> (anyhow::Result<crate::filecache::Read>, bool) = |p, _| {
            if p.ends_with("2.flac") {
                panic!("a damaged file");
            }
            (Ok(crate::filecache::Read { tracks: vec![Track { path: p.into(), ..Default::default() }], versions: Vec::new() }), true)
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let progress = spawn_with(vec![dir.to_path_buf()], (), tx, None, probe);
        let mut got = Vec::new();
        // The sender goes when the add is over.
        while let Ok((_, tracks)) = rx.recv_timeout(std::time::Duration::from_secs(10)) {
            got.extend(tracks.into_iter().map(|t| t.path));
        }
        assert!(progress.finished.load(Ordering::Relaxed), "the add never ended");
        assert!(["/a/b.CUE", "/a/._1.flac"].iter().all(|f| stray(f)) && !["/a/1.flac", "/._a/b.wv"].iter().any(|f| stray(f)));
        assert_eq!(got, [dir.join("1.flac"), dir.join("3.flac")].map(|p| p.to_string_lossy().into_owned()));
    }
}
