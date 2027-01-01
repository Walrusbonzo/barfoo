//! One barfoo window at a time, on Windows and macOS: a barfoo started while another is open (a file opened with
//! it in Explorer, or the shortcut again) gives its files to that one and ends.
//!
//! GTK does this through D-Bus, which is Linux's; on Windows it needs a helper program and can't
//! be counted on. macOS keeps to one only where barfoo is opened from Finder, not from a terminal. Here the first barfoo holds a lock on a file as long as it runs, which the system lets go
//! however it ends. The others leave a note in a folder, which the first looks into several times a second,
//! and stay until it is taken. If the first closes instead, one of them takes its place, so no file is lost.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Being the one with the window, for as long as this is kept.
pub struct First {
    _lock: std::fs::File,
    notes: PathBuf,
}

/// Notes older than this were left by a barfoo that gave up or was ended.
const STALE: Duration = Duration::from_secs(120);

/// Become the first (then `files` are the caller's to add), or give `files` to the one there is: None.
/// After `patience` the note is left for it to find.
pub fn begin(dir: &Path, files: &[PathBuf], patience: Duration) -> std::io::Result<Option<First>> {
    let notes = dir.join("open");
    std::fs::create_dir_all(&notes)?;
    let lock = std::fs::File::options().create(true).truncate(false).write(true).open(dir.join("window.lock"))?;
    let until = Instant::now() + patience;
    let mut left: Option<PathBuf> = None;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                if let Some(note) = left {
                    let _ = std::fs::remove_file(note);
                }
                return Ok(Some(First { _lock: lock, notes }));
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        match &left {
            None => left = Some(leave(&notes, files)?),
            // Taken: done.
            Some(note) if !note.exists() => return Ok(None),
            Some(_) => {}
        }
        if Instant::now() >= until {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Write a note naming `files` (none: only show the window).
fn leave(notes: &Path, files: &[PathBuf]) -> std::io::Result<PathBuf> {
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let name = notes.join(format!("{time:015}-{}-{n}", std::process::id()));
    let names: Vec<_> = files.iter().map(|f| f.to_string_lossy()).collect();
    // Named .txt only once it is whole.
    let part = name.with_extension("new");
    std::fs::write(&part, serde_json::json!(names).to_string())?;
    let note = name.with_extension("txt");
    std::fs::rename(&part, &note)?;
    Ok(note)
}

impl First {
    /// The files of the notes left since the last call, in order; None when there is no note.
    pub fn take(&self) -> Option<Vec<PathBuf>> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(&self.notes).ok()?.flatten().map(|e| e.path()).collect();
        found.sort();
        let mut files = None;
        for note in found {
            let age = std::fs::metadata(&note).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
            let whole = note.extension().is_some_and(|e| e == "txt");
            if !whole && age < STALE {
                continue;
            }
            let text = std::fs::read_to_string(&note);
            // One that stays would be taken again and again.
            if std::fs::remove_file(&note).is_err() || !whole || age >= STALE {
                continue;
            }
            let names: Vec<String> = text.ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            files.get_or_insert_with(Vec::new).extend(names.into_iter().map(PathBuf::from));
        }
        files
    }
}

/// Files opened together. Explorer starts one barfoo for each, and they come in any order: they are
/// gathered until no more come for a moment, then put in order of name.
pub struct Arriving {
    files: Vec<PathBuf>,
    /// From how many barfoos.
    from: usize,
    last: Instant,
}

const QUIET: Duration = Duration::from_millis(500);

impl Arriving {
    /// `files`: this barfoo's own.
    pub fn new(files: &[PathBuf]) -> Self {
        Arriving { files: files.to_vec(), from: usize::from(!files.is_empty()), last: Instant::now() }
    }

    pub fn add(&mut self, files: Vec<PathBuf>) {
        if !files.is_empty() {
            self.files.extend(files);
            self.from += 1;
            self.last = Instant::now();
        }
    }

    /// The files, once they are all there.
    pub fn ready(&mut self) -> Option<Vec<PathBuf>> {
        if self.files.is_empty() || self.last.elapsed() < QUIET {
            return None;
        }
        let mut files = std::mem::take(&mut self.files);
        // Those one barfoo was given are in the order they were given in.
        if std::mem::take(&mut self.from) > 1 {
            files.sort_by(|a, b| crate::sort::natural(&a.to_string_lossy(), &b.to_string_lossy()));
        }
        Some(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opened_together_come_in_order() {
        let p = |s: &str| PathBuf::from(s);
        let mut a = Arriving::new(&[p("10 b")]);
        a.add(vec![p("2 a")]);
        a.add(vec![]);
        a.add(vec![p("1 c")]);
        assert!(a.ready().is_none());
        std::thread::sleep(QUIET);
        assert_eq!(a.ready(), Some(vec![p("1 c"), p("2 a"), p("10 b")]));
        assert!(a.ready().is_none());
        // Given together: as they were given.
        a.add(vec![p("z"), p("a")]);
        std::thread::sleep(QUIET);
        assert_eq!(a.ready(), Some(vec![p("z"), p("a")]));
    }

    #[test]
    fn files_reach_the_first() {
        let dir = crate::testing::Folder::new("handover");
        let secs = Duration::from_secs;
        let first = begin(&dir, &[], secs(5)).unwrap().expect("nobody else");
        assert!(first.take().is_none());
        // Twelve at once, one without a file.
        let others: Vec<_> = (0..12)
            .map(|i| {
                let dir = dir.to_path_buf();
                std::thread::spawn(move || {
                    let files: Vec<PathBuf> = if i == 0 { vec![] } else { vec![format!("C:\\Müsic\\{i} \"q\".flac").into(), "b".into()] };
                    begin(&dir, &files, Duration::from_secs(20)).unwrap().is_none()
                })
            })
            .collect();
        let mut got = Vec::new();
        while !others.iter().all(|t| t.is_finished()) {
            got.extend(first.take().unwrap_or_default());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(others.into_iter().all(|t| t.join().unwrap()));
        assert_eq!(got.len(), 22);
        for i in 1..12 {
            assert!(got.contains(&format!("C:\\Müsic\\{i} \"q\".flac").into()));
        }
        // The first closes without taking it: the next takes over, and no note is left.
        let d = dir.to_path_buf();
        let next = std::thread::spawn(move || begin(&d, &["x".into()], Duration::from_secs(20)).unwrap());
        std::thread::sleep(Duration::from_millis(300));
        drop(first);
        let next = next.join().unwrap().expect("the first is gone");
        assert!(next.take().is_none());
        // One that doesn't answer in time still finds the note.
        assert!(begin(&dir, &["y".into()], Duration::from_millis(100)).unwrap().is_none());
        assert_eq!(next.take(), Some(vec![PathBuf::from("y")]));
        drop(next);
    }
}
