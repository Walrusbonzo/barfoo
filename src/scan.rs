//! Expand files and folders into probed tracks on background threads.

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

/// All audio files under the given paths, in natural (sorted) order.
pub fn expand(paths: &[PathBuf]) -> Vec<String> {
    expand_counted(paths, &AtomicUsize::new(0))
}

/// `expand`, counting files found into `found` as it goes.
fn expand_counted(paths: &[PathBuf], found: &AtomicUsize) -> Vec<String> {
    let mut files = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if crate::vfs::is_remote(&s) {
            let mut all = Vec::new();
            if crate::vfs::is_dir(&s) {
                crate::vfs::walk(&s, &mut all);
                all.retain(|f| is_audio(Path::new(f)));
            } else {
                all.push(s.into_owned());
            }
            found.fetch_add(all.len(), Ordering::Relaxed);
            files.extend(all);
        } else if p.is_dir() {
            for e in walkdir::WalkDir::new(p).follow_links(true).sort_by_file_name().into_iter().flatten() {
                if e.file_type().is_file() && is_audio(e.path()) {
                    files.push(e.path().to_string_lossy().into_owned());
                    found.fetch_add(1, Ordering::Relaxed);
                }
            }
        } else {
            files.push(p.to_string_lossy().into_owned());
        }
    }
    // An album file covered by a cue sheet is added through the sheet, not also whole.
    let covered: Vec<PathBuf> = files
        .iter()
        .filter(|f| f.to_ascii_lowercase().ends_with(".cue"))
        .flat_map(|f| crate::cue::referenced_files(f))
        .collect();
    files.retain(|f| !covered.iter().any(|c| c == Path::new(f)));
    files
}

/// How far an add has got, for the status bar.
#[derive(Default)]
pub struct Progress {
    /// Audio files found so far while the folders are listed.
    pub found: AtomicUsize,
    /// Files to read (set once listing is done), and files read.
    pub total: AtomicUsize,
    pub read: AtomicUsize,
    /// Files read at once just now, and files read per second (f64 bits; 0 until measured).
    pub active: AtomicUsize,
    pub rate: AtomicU64,
    pub listed: AtomicBool,
    pub finished: AtomicBool,
}

/// Most files read at once. How many really are is tuned as the add goes: more while that
/// makes it faster, fewer once it stops helping (a network share and a local disk differ).
const MAX_READERS: usize = 24;

/// Probe in parallel but deliver tracks in file order. `tag` is passed back with every batch.
pub fn spawn<T: Copy + Send + 'static>(paths: Vec<PathBuf>, tag: T, tx: Sender<(T, Vec<Track>)>) -> Arc<Progress> {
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
        p.active.store(2, Ordering::Relaxed);
        p.listed.store(true, Ordering::Relaxed);
        let next = AtomicUsize::new(0);
        let results: Mutex<std::collections::BTreeMap<usize, Vec<Track>>> = Mutex::default();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for w in 0..MAX_READERS {
                let (p, files, next, results, stop) = (&p, &files, &next, &results, &stop);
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
                    let tracks = match crate::decode::probe(&files[i]) {
                        Ok(t) => t,
                        Err(e) => {
                            // A disc image that can't be read (copy protection, damage) is
                            // reported rather than left out without a word.
                            let f = &files[i];
                            if f.to_ascii_lowercase().ends_with(".iso") || crate::bluray::is_folder_disc(f) {
                                crate::errlog::report(f, &format!("not added: {e:#}"));
                            }
                            Vec::new()
                        }
                    };
                    results.lock().unwrap().insert(i, tracks);
                    p.read.fetch_add(1, Ordering::Relaxed);
                });
            }
            // Hand over what is ready, in order, and tune the number of readers: files per
            // second over each 4-second window, compared with the one before.
            let (mut delivered, mut last_send) = (0usize, std::time::Instant::now());
            let mut pending: Vec<Track> = Vec::new();
            let (mut window, mut last_rate, mut step) = ((std::time::Instant::now(), 0usize), 0.0f64, 1i32);
            while delivered < n {
                std::thread::sleep(std::time::Duration::from_millis(100));
                {
                    let mut ready = results.lock().unwrap();
                    while let Some(t) = ready.remove(&delivered) {
                        pending.extend(t);
                        delivered += 1;
                        window.1 += 1;
                    }
                }
                if !pending.is_empty() && (pending.len() >= 256 || last_send.elapsed().as_millis() >= 500 || delivered == n) {
                    if tx.send((tag, std::mem::take(&mut pending))).is_err() {
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                    last_send = std::time::Instant::now();
                }
                let secs = window.0.elapsed().as_secs_f64();
                if secs >= 4.0 {
                    let rate = window.1 as f64 / secs;
                    if last_rate > 0.0 && rate < last_rate * 0.97 {
                        step = -step;
                    }
                    let now = p.active.load(Ordering::Relaxed) as i32;
                    p.active.store((now + step).clamp(1, MAX_READERS as i32) as usize, Ordering::Relaxed);
                    p.rate.store(rate.to_bits(), Ordering::Relaxed);
                    last_rate = rate;
                    window = (std::time::Instant::now(), 0);
                }
            }
            if !pending.is_empty() {
                let _ = tx.send((tag, pending));
            }
        });
    });
    progress
}
