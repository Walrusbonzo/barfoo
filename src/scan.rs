//! Expand files and folders into probed tracks on background threads.

use crate::track::Track;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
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
    let mut files = Vec::new();
    for p in paths {
        if p.is_dir() {
            for e in walkdir::WalkDir::new(p).follow_links(true).sort_by_file_name().into_iter().flatten() {
                if e.file_type().is_file() && is_audio(e.path()) {
                    files.push(e.path().to_string_lossy().into_owned());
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

/// Probe in parallel but deliver batches in order. `tag` is passed back with every batch.
pub fn spawn<T: Copy + Send + 'static>(paths: Vec<PathBuf>, tag: T, tx: Sender<(T, Vec<Track>)>) {
    std::thread::spawn(move || {
        let files = expand(&paths);
        const BATCH: usize = 64;
        const WORKERS: usize = 8;
        for group in files.chunks(BATCH * WORKERS) {
            let results: Arc<Mutex<Vec<(usize, Vec<Track>)>>> = Arc::default();
            std::thread::scope(|s| {
                for (i, batch) in group.chunks(BATCH).enumerate() {
                    let results = results.clone();
                    s.spawn(move || {
                        let tracks = batch.iter().filter_map(|f| crate::decode::probe(f).ok()).flatten().collect();
                        results.lock().unwrap().push((i, tracks));
                    });
                }
            });
            let mut r = std::mem::take(&mut *results.lock().unwrap());
            r.sort_by_key(|(i, _)| *i);
            for (_, tracks) in r {
                if !tracks.is_empty() && tx.send((tag, tracks)).is_err() {
                    return;
                }
            }
        }
    });
}
