//! The rest of the right-click menu: File Operations > Delete, Send to playlist, Open
//! containing folder, ReplayGain, Tagging and Utilities.

use super::parts::{button_row, cancels, closes, confirm, drop_down, heading, label, message, padded, plural, stops, text_view, window};
use super::Ui;
use crate::rg::{self, Mode};
use crate::tags;
use crate::titlefmt::{self, Fields};
use crate::track::{file_name, Track};
use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

/// How often what a job has done to files is shown in the playlists: each time is a pass over
/// every one of them.
pub(super) const SHOW_EVERY: Duration = Duration::from_secs(1);

/// Do slow reading (`read`, on a thread of its own) before a window opens, then `then` with
/// what it gave. The files may be many, or on a sleeping network disk: when it takes a moment, a
/// small window says so and offers to give up. Asked again meanwhile, nothing happens.
pub(super) fn read_first<T: Send + 'static>(ui: &Rc<Ui>, what: &str, read: impl FnOnce(&AtomicBool) -> T + Send + 'static, then: impl FnOnce(&Rc<Ui>, T) + 'static) {
    if ui.reading.replace(true) {
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel();
    let c = cancel.clone();
    std::thread::spawn(move || {
        let _ = tx.send(read(&c));
    });
    let (ui, what) = (ui.clone(), what.to_string());
    let started = std::time::Instant::now();
    let mut waiting: Option<gtk::Window> = None;
    let mut then = Some(then);
    glib::timeout_add_local(Duration::from_millis(10), move || {
        let got = match rx.try_recv() {
            Err(TryRecvError::Empty) if !cancel.load(Ordering::Relaxed) => {
                if waiting.is_none() && started.elapsed() > Duration::from_millis(300) {
                    let win = window(&ui.win, &what, 320, 0);
                    let root = padded(10);
                    let (bbox, [stop]) = button_row(["Cancel"]);
                    stop.remove_css_class("suggested-action");
                    root.append(&label(&format!("{what}…")));
                    root.append(&bbox);
                    win.set_child(Some(&root));
                    closes(&stop, &win);
                    cancels(&win, &cancel);
                    win.present();
                    waiting = Some(win);
                }
                return glib::ControlFlow::Continue;
            }
            // Given up, or the reading failed badly.
            Err(_) => None,
            Ok(v) => Some(v).filter(|_| !cancel.load(Ordering::Relaxed)),
        };
        ui.reading.set(false);
        if let Some(w) = waiting.take() {
            w.close();
        }
        if let (Some(v), Some(then)) = (got, then.take()) {
            then(&ui, v);
        }
        glib::ControlFlow::Break
    });
}

/// `f` of each item, stopping early (with what there is) once `cancel` is set.
pub(super) fn each<T, R>(items: &[T], cancel: &AtomicBool, f: impl FnMut(&T) -> R) -> Vec<R> {
    items.iter().take_while(|_| !cancel.load(Ordering::Relaxed)).map(f).collect()
}

/// Copies of the selected tracks.
pub(super) fn selected(ui: &Ui) -> Vec<Track> {
    ui.selected().iter().map(|t| (**t).clone()).collect()
}

/// The selection's taggable files, one entry per file.
fn writable(ui: &Ui) -> Vec<Track> {
    let mut seen = HashSet::new();
    selected(ui).into_iter().filter(|t| tags::writable(t) && seen.insert(t.path.clone())).collect()
}

/// The selection's taggable tracks, one entry per track: files, and the tracks whose tags go into
/// an XML (see `tags::taggable`).
pub(super) fn taggable(ui: &Ui) -> Vec<Track> {
    let mut seen = HashSet::new();
    selected(ui).into_iter().filter(|t| tags::taggable(t) && seen.insert((t.path.clone(), t.subtrack))).collect()
}

/// Change these fields of a track's tags.
fn write(t: &Track, changes: &Fields) -> anyhow::Result<()> {
    tags::write_t(t, &tags::read_t(t)?, changes)
}

/// Run `work` on each file in the background with a progress window, then read the files
/// back so the playlist shows what changed. The window stays open with a summary: for each
/// file what changed (tags, pictures, size...), then the files left as they were.
pub(super) fn batch(ui: &Rc<Ui>, title: &str, tracks: Vec<Track>, work: impl Fn(usize, &Track) -> anyhow::Result<()> + Send + Sync + 'static) {
    batch_noted(ui, title, tracks, move |i, t| work(i, t).map(|_| None));
}

/// Most files that a batch works on at once: on a share most of the time is waiting.
const AT_ONCE: usize = 4;

/// `batch`, where the work may also say what it did to a file (lines put ahead of the changes
/// seen in the file).
pub(super) fn batch_noted(ui: &Rc<Ui>, title: &str, tracks: Vec<Track>, work: impl Fn(usize, &Track) -> anyhow::Result<Option<String>> + Send + Sync + 'static) {
    use super::changes::{self, Snapshot};
    if tracks.is_empty() {
        return message(ui, "None of the selected files can be changed this way (disc images, cue sheets and some formats can't).");
    }
    let n = tracks.len();
    let win = window(&ui.win, title, 760, 160);
    let root = padded(8);
    let status = label(&format!("{title}: 0 of {n}"));
    let bar = gtk::ProgressBar::new();
    let (scroll, log) = text_view(gtk::WrapMode::None, 120);
    scroll.set_visible(false);
    let (bbox, [stop]) = button_row(["Cancel"]);
    root.append(&status);
    root.append(&bar);
    root.append(&scroll);
    root.append(&bbox);
    win.set_child(Some(&root));
    win.present();
    let (cancel, finished) = stops(&stop, &win);
    let (tx, rx) = channel();
    let job = ui.begin_job(&cancel);
    // The tracks of one file one after another, several files at once.
    let mut files: Vec<Vec<usize>> = Vec::new();
    let mut of: HashMap<&str, usize> = HashMap::new();
    for (i, t) in tracks.iter().enumerate() {
        let f = *of.entry(t.path.as_str()).or_insert(files.len());
        if f == files.len() {
            files.push(Vec::new());
        }
        files[f].push(i);
    }
    let threads = crate::readers::start(tracks.iter().map(|t| t.path.as_str())).min(AT_ONCE).min(files.len());
    let shared = Arc::new((tracks.clone(), files, AtomicUsize::new(0), work));
    for _ in 0..threads {
        let (shared, tx, c) = (shared.clone(), tx.clone(), cancel.clone());
        std::thread::spawn(move || {
            let (list, files, next, work) = &*shared;
            while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                for &i in file {
                    if c.load(Ordering::Relaxed) {
                        return;
                    }
                    let t = &list[i];
                    let before = Snapshot::take(t);
                    // A fault with one file is told as an error of that file, and the others go on.
                    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(i, t)));
                    let r = done.unwrap_or_else(|e| Err(anyhow::anyhow!("barfoo failed ({})", crate::errlog::panic_text(&*e)))).map(|note| {
                        let after = Snapshot::take(t);
                        let mut lines: Vec<String> = note.iter().flat_map(|n| n.lines().map(str::to_string)).collect();
                        lines.extend(changes::describe(&before, &after));
                        let art = before.folder_picture_changed(&after).then(|| crate::art::folder_of(&t.path));
                        (lines, art, crate::decode::probe_every(&t.path).ok())
                    });
                    let _ = tx.send((i, r.map_err(|e| format!("{e:#}"))));
                }
            }
        });
    }
    drop(tx);
    let (ui, title) = (ui.clone(), title.to_string());
    let (mut errors, mut changed, mut done) = (0, 0, 0);
    let mut unchanged: Vec<String> = Vec::new();
    let mut last_folder = String::new();
    let (mut fresh_files, mut shown_at) = (HashMap::new(), std::time::Instant::now());
    // Results that came before those of tracks further up, and the track whose turn it is.
    let (mut early, mut turn) = (std::collections::BTreeMap::new(), 0);
    let show = {
        let (scroll, win) = (scroll.clone(), win.clone());
        move || {
            if !scroll.is_visible() {
                scroll.set_visible(true);
                win.set_default_size(760, 520);
            }
        }
    };
    glib::timeout_add_local(Duration::from_millis(50), move || loop {
        let _job = &job;
        let got = match early.remove(&turn) {
            Some(r) => Ok((turn, r)),
            None => match rx.try_recv() {
                Ok((i, r)) if i != turn => {
                    early.insert(i, r);
                    continue;
                }
                // Stopped: some in between were never done.
                Err(TryRecvError::Disconnected) => early.pop_first().ok_or(TryRecvError::Disconnected),
                got => got,
            },
        };
        if let Ok((i, _)) = &got {
            turn = i + 1;
        }
        if shown_at.elapsed() >= SHOW_EVERY || matches!(got, Err(TryRecvError::Disconnected)) {
            ui.apply_reprobe(&std::mem::take(&mut fresh_files));
            shown_at = std::time::Instant::now();
        }
        match got {
            Ok((i, r)) => {
                done += 1;
                let (folder, name) = changes::place(&tracks[i]);
                let mut text = String::new();
                let mut entry = |mark: &str, lines: &[String]| {
                    if folder != last_folder {
                        text.push_str(&format!("{}{folder}\n", if last_folder.is_empty() { "" } else { "\n" }));
                        last_folder = folder.clone();
                    }
                    text.push_str(&format!("  {mark} {name}\n"));
                    for l in lines {
                        text.push_str(&format!("      {l}\n"));
                    }
                };
                match r {
                    Ok((lines, art, fresh)) => {
                        if let Some(fresh) = fresh {
                            fresh_files.insert(tracks[i].path.clone(), fresh);
                        }
                        if let Some(dir) = art {
                            ui.art_refresh(&dir);
                        }
                        if lines.is_empty() {
                            unchanged.push(name.clone());
                        } else {
                            changed += 1;
                            entry("✓", &lines);
                        }
                    }
                    Err(e) => {
                        errors += 1;
                        entry("✗", &[e]);
                    }
                }
                if !text.is_empty() {
                    show();
                    let buf = log.buffer();
                    buf.insert(&mut buf.end_iter(), &text);
                }
                bar.set_fraction(done as f64 / n as f64);
                status.set_text(&format!("{title}: {done} of {n}"));
            }
            Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
            Err(TryRecvError::Disconnected) => {
                finished.set(true);
                if !unchanged.is_empty() {
                    show();
                    let shown = unchanged.iter().take(100).cloned().collect::<Vec<_>>().join(", ");
                    let more = if unchanged.len() > 100 { format!(" …and {} more", unchanged.len() - 100) } else { String::new() };
                    let buf = log.buffer();
                    let gap = if buf.char_count() > 0 { "\n" } else { "" };
                    buf.insert(&mut buf.end_iter(), &format!("{gap}Unchanged ({}): {shown}{more}\n", unchanged.len()));
                }
                let mut parts = vec![format!("{changed} changed"), format!("{} unchanged", unchanged.len())];
                if errors > 0 {
                    parts.push(format!("{errors} failed"));
                }
                if cancel.load(Ordering::Relaxed) && done < n {
                    parts.push(format!("stopped, {} not done", n - done));
                }
                status.set_text(&format!("{title}: {}", parts.join(", ")));
                stop.set_label("Close");
                return glib::ControlFlow::Break;
            }
        }
    });
}

// ---------------------------------------------------------------------------------------
// Top level

pub fn send_to_playlist(ui: &Rc<Ui>) {
    let tracks = selected(ui);
    if tracks.is_empty() {
        return;
    }
    let lists: Vec<(i64, String)> = ui.db.borrow().playlists().unwrap_or_default();
    let win = window(&ui.win, "Send to playlist", 420, 0);
    let root = padded(10);
    let mut names: Vec<String> = lists.iter().map(|(_, n)| n.clone()).collect();
    names.push("New playlist…".into());
    let pick = drop_down(&names);
    let name = gtk::Entry::builder().placeholder_text("Name of the new playlist").visible(lists.is_empty()).build();
    {
        let (name, n) = (name.clone(), lists.len() as u32);
        pick.connect_selected_notify(move |d| name.set_visible(d.selected() == n));
    }
    let (bbox, [cancel, send]) = button_row(["Cancel", "Send"]);
    root.append(&label(&format!("Copy {} track{} to:", tracks.len(), plural(tracks.len()))));
    root.append(&pick);
    root.append(&name);
    root.append(&bbox);
    win.set_child(Some(&root));
    closes(&cancel, &win);
    {
        let (ui, w) = (ui.clone(), win.clone());
        send.connect_clicked(move |_| {
            let i = pick.selected() as usize;
            let id = if i < lists.len() {
                lists[i].0
            } else {
                let n = name.text().trim().to_string();
                let n = if n.is_empty() { format!("Playlist {}", lists.len() + 1) } else { n };
                match ui.add_playlist(&n) {
                    Ok(id) => id,
                    Err(e) => return message(&ui, &format!("Could not create the playlist: {e:#}")),
                }
            };
            let copies: Vec<Track> = tracks.iter().map(|t| Track { id: 0, ..t.clone() }).collect();
            // Delivered like a folder scan: stored, then shown.
            let _ = ui.scan_tx.send((id, copies));
            w.close();
        });
    }
    win.present();
}

/// Start Explorer with an option and a path. It reads its own command line: the quotes go round
/// the path only, and always, as a comma would end it. It knows only backslashes. No file name
/// can hold a quote.
#[cfg(windows)]
fn explorer(option: &str, path: &str) {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    // Without its console (`leave_console`) barfoo has no valid handles to pass on, and nothing
    // starts that is to have them.
    let started = std::process::Command::new("explorer")
        .raw_arg(format!("{option}\"{}\"", path.replace('/', "\\")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(e) = started {
        eprintln!("barfoo: can't start Explorer: {e}");
    }
}

/// Have macOS open a folder in Finder.
#[cfg(target_os = "macos")]
fn finder(args: &[&std::ffi::OsStr]) {
    match std::process::Command::new("/usr/bin/open").args(args).spawn() {
        // Waited for, or it stays as a zombie.
        Ok(mut c) => drop(std::thread::Builder::new().spawn(move || c.wait())),
        Err(e) => eprintln!("barfoo: can't start Finder: {e}"),
    }
}

/// Open a folder in the file manager.
pub fn show_folder(dir: &Path) {
    #[cfg(windows)]
    explorer("", &dir.to_string_lossy());
    #[cfg(target_os = "macos")]
    finder(&[dir.as_os_str()]);
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = gio::AppInfo::launch_default_for_uri(&gio::File::for_path(dir).uri(), gio::AppLaunchContext::NONE);
}

/// Show the file in Explorer, selected.
#[cfg(windows)]
pub fn open_folder(ui: &Rc<Ui>) {
    let Some(t) = selected(ui).into_iter().next() else { return };
    explorer("/select,", &t.path);
}

/// Show the file in Finder, selected.
#[cfg(target_os = "macos")]
pub fn open_folder(ui: &Rc<Ui>) {
    let Some(t) = selected(ui).into_iter().next() else { return };
    finder(&["-R".as_ref(), t.path.as_ref()]);
}

/// Show the file in the file manager, selected (freedesktop FileManager1), or open its folder.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn open_folder(ui: &Rc<Ui>) {
    let Some(t) = selected(ui).into_iter().next() else { return };
    let file = gio::File::for_path(&t.path);
    let shown = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok().is_some_and(|bus| {
        bus.call_sync(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1",
            "ShowItems",
            Some(&(vec![file.uri().to_string()], "").to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            3000,
            gio::Cancellable::NONE,
        )
        .is_ok()
    });
    if !shown {
        if let Some(dir) = Path::new(&t.path).parent() {
            show_folder(dir);
        }
    }
}

// ---------------------------------------------------------------------------------------
// File Operations > Delete

pub fn delete(ui: &Rc<Ui>) {
    let mut seen = HashSet::new();
    let (mut files, mut skipped) = (Vec::new(), 0);
    for t in selected(ui) {
        // Its file holds other tracks too.
        if t.subtrack != 0 || t.path.to_lowercase().ends_with(".cue") {
            skipped += 1;
        } else if seen.insert(t.path.clone()) {
            files.push(t.path);
        }
    }
    if files.is_empty() {
        return message(ui, "Tracks of cue sheets and disc images are not deleted from here: their file holds the other tracks too.");
    }
    // A hybrid WavPack is two files. Looked for on a thread: on a share that takes a while.
    read_first(ui, "Looking for the files", move |cancel| {
        let names: Vec<String> = each(&files, cancel, |f| [Some(f.clone()), crate::wavpack::existing_correction(f)]).into_iter().flatten().flatten().collect();
        (files, names)
    }, move |ui, (files, names)| delete_window(ui, files, names, skipped));
}

fn delete_window(ui: &Rc<Ui>, files: Vec<String>, names: Vec<String>, skipped: usize) {
    let win = window(&ui.win, "Confirm file removal", 620, 380);
    let root = padded(10);
    let question = label(&format!("Delete {} file{} from disk?", names.len(), plural(names.len())));
    root.append(&question);
    let (scroll, view) = text_view(gtk::WrapMode::WordChar, 120);
    view.buffer().set_text(&names.join("\n"));
    root.append(&scroll);
    if skipped > 0 {
        let l = label(&format!("{skipped} track{} of cue sheets or disc images left alone.", if skipped == 1 { " is" } else { "s are" }));
        l.add_css_class("dim-label");
        root.append(&l);
    }
    let trash = gtk::CheckButton::with_label("Send to the trash if possible");
    trash.set_active(true);
    let now = gtk::CheckButton::with_label("Delete immediately");
    now.set_group(Some(&trash));
    let prune = gtk::CheckButton::with_label("Remove empty folders left behind");
    prune.set_active(true);
    root.append(&trash);
    root.append(&now);
    root.append(&prune);
    let (bbox, [cancel, delete]) = button_row(["Cancel", "Delete"]);
    delete.remove_css_class("suggested-action");
    delete.add_css_class("destructive-action");
    root.append(&bbox);
    win.set_child(Some(&root));
    closes(&cancel, &win);
    {
        let (ui, w) = (ui.clone(), win.clone());
        delete.connect_clicked(move |b| {
            b.set_sensitive(false);
            let cancel = Arc::new(AtomicBool::new(false));
            cancels(&w, &cancel);
            let job = ui.begin_job(&cancel);
            let (ui, w, question) = (ui.clone(), w.clone(), question.clone());
            let (now, prune) = (now.is_active(), prune.is_active());
            let (n, mut left) = (files.len(), files.clone().into_iter());
            let mut gone = HashSet::new();
            let mut errors = Vec::new();
            // One file each time the window has nothing else to do.
            glib::idle_add_local(move || {
                let _job = &job;
                if let Some(f) = left.next().filter(|_| !cancel.load(Ordering::Relaxed)) {
                    let r = crate::fileops::delete(&f, |p| {
                        if now {
                            std::fs::remove_file(p).map_err(|e| e.to_string())
                        } else {
                            gio::File::for_path(p).trash(gio::Cancellable::NONE).map_err(|e| e.to_string())
                        }
                    });
                    match r {
                        Ok(rest) => {
                            let _ = ui.db.borrow().delete_path(&f);
                            if prune {
                                crate::fileops::remove_empty_folders(Path::new(&f));
                            }
                            gone.insert(f);
                            errors.extend(rest);
                        }
                        Err(e) => errors.push(e),
                    }
                    question.set_text(&format!("Deleting: {} of {n}", n - left.len()));
                    return glib::ControlFlow::Continue;
                }
                ui.remove_paths(&gone);
                w.close();
                if !errors.is_empty() {
                    message(&ui, &format!("Some files could not be deleted:\n\n{}", errors.join("\n")));
                }
                glib::ControlFlow::Break
            });
        });
    }
    win.present();
}

// ---------------------------------------------------------------------------------------
// ReplayGain

pub fn replaygain(ui: &Rc<Ui>, mode: Mode) {
    let mut seen = HashSet::new();
    let tracks: Vec<Track> = selected(ui).into_iter().filter(|t| seen.insert((t.path.clone(), t.subtrack))).collect();
    if tracks.is_empty() {
        return;
    }
    let n = tracks.len();
    let win = window(&ui.win, "ReplayGain scan", 560, 140);
    win.set_modal(false);
    let root = padded(8);
    let status = label(&format!("Scanning {n} track{}…", plural(n)));
    let bar = gtk::ProgressBar::new();
    let (bbox, [stop]) = button_row(["Cancel"]);
    root.append(&status);
    root.append(&bar);
    root.append(&bbox);
    win.set_child(Some(&root));
    win.present();
    let cancel = Arc::new(AtomicBool::new(false));
    closes(&stop, &win);
    cancels(&win, &cancel);
    let rx = rg::spawn(tracks.clone(), None, cancel.clone());
    let job = ui.begin_job(&cancel);
    let mut at = vec![0.0; n];
    let mut finished = false;
    let mut results: Vec<Option<Result<rg::Measure, String>>> = vec![None; n];
    let started = std::time::Instant::now();
    let audio: f64 = tracks.iter().map(|t| t.duration).sum();
    let ui = ui.clone();
    glib::timeout_add_local(Duration::from_millis(100), move || {
        let _job = &job;
        loop {
            match rx.try_recv() {
                Ok(rg::Progress::At(i, f)) => at[i] = f,
                Ok(rg::Progress::Done(i, r)) => {
                    at[i] = 1.0;
                    results[i] = Some(r);
                }
                Ok(rg::Progress::Finished) => finished = true,
                Err(TryRecvError::Empty) => break,
                // Over, also where a fault ended one of the threads.
                Err(TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            if cancel.load(Ordering::Relaxed) {
                win.close();
                return glib::ControlFlow::Break;
            }
            // Another job is reading files: the results wait for it.
            if ui.reading.get() {
                return glib::ControlFlow::Continue;
            }
            win.close();
            let (tracks, results) = (tracks.clone(), std::mem::take(&mut results));
            // The albums go by the tracks' tags.
            let list = tracks.clone();
            read_first(&ui, "Reading tags", move |cancel| each(&list, cancel, tags::fields), move |ui, fields| {
                show_results(ui, mode, &tracks, &fields, &results)
            });
            return glib::ControlFlow::Break;
        }
        let f = at.iter().sum::<f64>() / n as f64;
        bar.set_fraction(f);
        let speed = audio * f / started.elapsed().as_secs_f64().max(0.1);
        status.set_text(&format!("Scanning {n} track{}… {speed:.0}x realtime", plural(n)));
        glib::ControlFlow::Continue
    });
}

fn show_results(ui: &Rc<Ui>, mode: Mode, tracks: &[Track], fields: &[Fields], results: &[Option<Result<rg::Measure, String>>]) {
    // Album groups by the chosen rule; album gain gates all of an album's blocks together.
    let measures: Vec<Option<&rg::Measure>> = results.iter().map(|r| r.as_ref().and_then(|r| r.as_ref().ok())).collect();
    let keys: Vec<Option<String>> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| measures.get(i).copied().flatten().and_then(|_| rg::album_key(mode, t, &fields[i])))
        .collect();
    let album_of = rg::albums(&keys, &measures);

    let win = window(&ui.win, "ReplayGain scan results", 900, 480);
    let root = padded(8);
    let grid = gtk::Grid::builder().row_spacing(4).column_spacing(18).build();
    for (c, h) in ["Name", "Track gain", "Track peak", "Album gain", "Album peak"].iter().enumerate() {
        grid.attach(&heading(h), c as i32, 0, 1, 1);
    }
    // track -> fields to write
    let mut writes: Vec<(Track, Fields)> = Vec::new();
    let mut not_writable = 0;
    for (i, t) in tracks.iter().enumerate() {
        let r = (i + 1) as i32;
        let name = label(&t.display_title());
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_hexpand(true);
        grid.attach(&name, 0, r, 1, 1);
        match results.get(i) {
            Some(Some(Ok(m))) => {
                let tg = rg::gain(&m.blocks);
                let album = album_of.get(i).and_then(|a| a.as_ref());
                let cells = [
                    tg.map(rg::fmt_gain).unwrap_or("-".into()),
                    rg::fmt_peak(m.peak),
                    album.and_then(|a| a.0).map(rg::fmt_gain).unwrap_or_default(),
                    album.map(|a| rg::fmt_peak(a.1)).unwrap_or_default(),
                ];
                for (c, v) in cells.iter().enumerate() {
                    grid.attach(&label(v), c as i32 + 1, r, 1, 1);
                }
                if !tags::taggable(t) {
                    not_writable += 1;
                    continue;
                }
                let mut f = Fields::new();
                if let Some(g) = tg {
                    f.insert("replaygain_track_gain".into(), rg::fmt_gain(g));
                    f.insert("replaygain_track_peak".into(), rg::fmt_peak(m.peak));
                }
                if let Some((Some(g), p)) = album {
                    f.insert("replaygain_album_gain".into(), rg::fmt_gain(*g));
                    f.insert("replaygain_album_peak".into(), rg::fmt_peak(*p));
                }
                if !f.is_empty() {
                    writes.push((t.clone(), f));
                }
            }
            Some(Some(Err(e))) => {
                let l = label(&format!("error: {e}"));
                l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                grid.attach(&l, 1, r, 4, 1);
            }
            _ => {}
        }
    }
    root.append(&gtk::ScrolledWindow::builder().child(&grid).vexpand(true).build());
    if not_writable > 0 {
        let l = label(&format!("{not_writable} track{} can't be tagged (cue sheets over files with tags of their own): shown only.", plural(not_writable)));
        l.add_css_class("dim-label");
        root.append(&l);
    }
    let (bbox, [cancel, update]) = button_row(["Cancel", "Update file tags"]);
    update.set_sensitive(!writes.is_empty());
    root.append(&bbox);
    win.set_child(Some(&root));
    closes(&cancel, &win);
    {
        let (ui, w) = (ui.clone(), win.clone());
        update.connect_clicked(move |_| {
            w.close();
            let (list, changes): (Vec<Track>, Vec<Fields>) = writes.iter().cloned().unzip();
            batch(&ui, "Writing ReplayGain tags", list, move |i, t| write(t, &changes[i]));
        });
    }
    win.present();
}

pub fn remove_replaygain(ui: &Rc<Ui>) {
    batch(ui, "Removing ReplayGain information", taggable(ui), |_, t| {
        let cur = tags::read_t(t)?;
        let changes: Fields = cur.keys().filter(|k| k.starts_with("replaygain_")).map(|k| (k.clone(), String::new())).collect();
        tags::write_t(t, &cur, &changes)
    });
}

// ---------------------------------------------------------------------------------------
// Tagging

pub fn auto_track_number(ui: &Rc<Ui>) {
    let list = taggable(ui);
    let n = list.len();
    batch(ui, "Numbering tracks", list, move |i, t| {
        write(t, &Fields::from([("tracknumber".into(), format!("{:02}", i + 1)), ("totaltracks".into(), n.to_string())]))
    });
}

/// A dialog with a preview of the values a pattern produces, then writes them.
fn pattern_dialog(
    ui: &Rc<Ui>,
    title: &'static str,
    first: (&'static str, &'static str),
    second: (&'static str, &'static str),
    compute: Rc<dyn Fn(&str, &str, &Fields) -> Option<Fields>>,
) {
    let list = taggable(ui);
    if list.is_empty() {
        return message(ui, "None of the selected files can be tagged.");
    }
    let of = list.clone();
    read_first(ui, "Reading tags", move |cancel| each(&of, cancel, tags::fields), move |ui, fields| {
        pattern_window(ui, title, first, second, compute, list, Rc::new(fields))
    });
}

fn pattern_window(
    ui: &Rc<Ui>,
    title: &'static str,
    first: (&str, &str),
    second: (&str, &str),
    compute: Rc<dyn Fn(&str, &str, &Fields) -> Option<Fields>>,
    list: Vec<Track>,
    fields: Rc<Vec<Fields>>,
) {
    let win = window(&ui.win, title, 760, 480);
    let root = padded(8);
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(12).build();
    let a = gtk::Entry::builder().text(first.1).hexpand(true).build();
    let b = gtk::Entry::builder().text(second.1).hexpand(true).build();
    grid.attach(&label(first.0), 0, 0, 1, 1);
    grid.attach(&a, 1, 0, 1, 1);
    grid.attach(&label(second.0), 0, 1, 1, 1);
    grid.attach(&b, 1, 1, 1, 1);
    root.append(&grid);
    root.append(&label("Preview"));
    let (scroll, view) = text_view(gtk::WrapMode::WordChar, 120);
    root.append(&scroll);
    let (bbox, [cancel, ok]) = button_row(["Cancel", "Write tags"]);
    root.append(&bbox);
    win.set_child(Some(&root));
    let refresh = {
        let (a, b, view, list, fields, compute, ok) = (a.clone(), b.clone(), view.clone(), list.clone(), fields.clone(), compute.clone(), ok.clone());
        Rc::new(move || {
            let mut text = String::new();
            let mut any = false;
            for (i, (t, f)) in list.iter().zip(fields.iter()).enumerate() {
                if i >= 200 {
                    // Beyond what is shown, only whether there is anything to write.
                    any |= compute(&a.text(), &b.text(), f).is_some();
                    if any {
                        break;
                    }
                    continue;
                }
                let name = file_name(&t.path);
                match compute(&a.text(), &b.text(), f) {
                    Some(out) => {
                        any = true;
                        let shown: Vec<String> = out.iter().map(|(k, v)| format!("{} = {v}", k.to_uppercase())).collect();
                        text.push_str(&format!("{name}\n  {}\n", shown.join("  ·  ")));
                    }
                    None => text.push_str(&format!("{name}\n  ✗ does not match\n")),
                }
            }
            ok.set_sensitive(any);
            view.buffer().set_text(&text);
        })
    };
    for e in [&a, &b] {
        let r = refresh.clone();
        e.connect_changed(move |_| r());
    }
    refresh();
    closes(&cancel, &win);
    {
        let (ui, w) = (ui.clone(), win.clone());
        ok.connect_clicked(move |_| {
            let mut todo = Vec::new();
            let mut changes = Vec::new();
            for (t, f) in list.iter().zip(fields.iter()) {
                if let Some(out) = compute(&a.text(), &b.text(), f) {
                    todo.push(t.clone());
                    changes.push(out);
                }
            }
            w.close();
            batch(&ui, title, todo, move |i, t| write(t, &changes[i]));
        });
    }
    win.present();
}

pub fn format_from_fields(ui: &Rc<Ui>) {
    pattern_dialog(
        ui,
        "Format from other fields",
        ("Destination field", "title"),
        ("Formatting pattern", "[%artist% - ]%title%"),
        Rc::new(|field, pattern, f| {
            let field = field.trim().to_lowercase();
            if field.is_empty() || tags::TECHNICAL.contains(&field.as_str()) {
                return None;
            }
            Some(Fields::from([(field, titlefmt::format(pattern, f))]))
        }),
    );
}

pub fn fill_values(ui: &Rc<Ui>) {
    pattern_dialog(
        ui,
        "Automatically fill values",
        ("Source", "%filename%"),
        ("Pattern", "%tracknumber% - %title%"),
        Rc::new(|source, pattern, f| parse_fill(pattern, &titlefmt::format(source, f))),
    );
}

/// Read field values out of `text` by a pattern of %fields% and literal text: each field runs
/// up to the next literal. `%_%` or `%dummy%` skips a part.
pub fn parse_fill(pattern: &str, text: &str) -> Option<Fields> {
    enum Part {
        Lit(String),
        Field(String),
    }
    let mut parts = Vec::new();
    let mut rest = pattern;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('%') {
            let end = stripped.find('%')?;
            parts.push(Part::Field(stripped[..end].to_lowercase()));
            rest = &stripped[end + 1..];
        } else {
            let end = rest.find('%').unwrap_or(rest.len());
            parts.push(Part::Lit(rest[..end].to_string()));
            rest = &rest[end..];
        }
    }
    let mut out = Fields::new();
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        match part {
            Part::Lit(l) => {
                if !text[pos..].starts_with(l.as_str()) {
                    return None;
                }
                pos += l.len();
            }
            Part::Field(name) => {
                let end = match parts.get(i + 1) {
                    Some(Part::Lit(l)) => pos + text[pos..].find(l.as_str())?,
                    Some(Part::Field(_)) => return None,
                    None => text.len(),
                };
                let v = text[pos..end].trim();
                if !name.is_empty() && name != "_" && name != "dummy" {
                    out.insert(name.clone(), v.to_string());
                }
                pos = end;
            }
        }
    }
    (pos == text.len() && !out.is_empty()).then_some(out)
}

// ---------------------------------------------------------------------------------------
// Utilities

pub fn optimize(ui: &Rc<Ui>, minimize: bool) {
    let title = if minimize { "Optimizing files (minimum size)" } else { "Optimizing files" };
    batch(ui, title, writable(ui), move |_, t| tags::optimize(&t.path, minimize));
}

/// Utilities > Optimize MP4 layout: the selected MP4 files at their smallest.
pub fn optimize_mp4(ui: &Rc<Ui>) {
    let list: Vec<Track> = writable(ui).into_iter().filter(|t| matches!(tags::ext(&t.path).as_str(), "m4a" | "mp4")).collect();
    if list.is_empty() {
        return message(ui, "Optimizing MP4 layout: none of the selected files is M4A OR MP4.");
    }
    batch(ui, "Optimizing MP4 layout", list, |_, t| tags::optimize(&t.path, true));
}

/// Utilities > Rebuild MP3 stream: repair each selected MP3 (see `mp3fix`), listing what was
/// wrong with which file and leaving sound ones untouched.
pub fn rebuild_mp3(ui: &Rc<Ui>) {
    let list: Vec<Track> = writable(ui).into_iter().filter(|t| tags::ext(&t.path) == "mp3").collect();
    if list.is_empty() {
        return message(ui, "Rebuilding MP3 streams: none of the selected files is MP3.");
    }
    batch_noted(ui, "Rebuilding MP3 streams", list, |_, t| Ok(crate::mp3fix::repair(&t.path)?.note()));
}

pub fn remove_pictures(ui: &Rc<Ui>) {
    let list = writable(ui);
    let read = move |cancel: &AtomicBool| list.into_iter().filter(|t| !cancel.load(Ordering::Relaxed) && tags::has_picture(&t.path)).collect();
    read_first(ui, "Looking for pictures", read, confirm_remove_pictures);
}

fn confirm_remove_pictures(ui: &Rc<Ui>, list: Vec<Track>) {
    if list.is_empty() {
        return message(ui, "None of the selected files has an embedded picture.");
    }
    let ui2 = ui.clone();
    confirm(
        &ui.win,
        &format!("Remove the embedded pictures from {} file{}?", list.len(), plural(list.len())),
        "Use with caution: this can't be undone.",
        "Remove pictures",
        move || batch(&ui2, "Removing pictures", list, |_, t| tags::clear_pictures(&t.path)),
    );
}

pub fn rewrite_tags(ui: &Rc<Ui>) {
    batch(ui, "Rewriting file tags", writable(ui), |_, t| tags::rewrite(&t.path));
}

pub fn remove_tags(ui: &Rc<Ui>) {
    let list = writable(ui);
    if list.is_empty() {
        return message(ui, "None of the selected files can be changed this way.");
    }
    let ui2 = ui.clone();
    confirm(
        &ui.win,
        &format!("Remove all tags from {} file{}?", list.len(), plural(list.len())),
        "This will irreversibly erase the metadata of the selected tracks, embedded pictures included. The audio is not touched.",
        "Remove tags",
        move || batch(&ui2, "Removing tags", list, |_, t| tags::remove_all(&t.path)),
    );
}

pub fn reload_info(ui: &Rc<Ui>) {
    let all = selected(ui);
    // Every selected entry of each file (a disc image has one per track), to compare with
    // what the file says now.
    let mut entries: HashMap<String, Vec<Track>> = HashMap::new();
    for t in &all {
        entries.entry(t.path.clone()).or_default().push(t.clone());
    }
    let mut seen = HashSet::new();
    let list: Vec<Track> = all.into_iter().filter(|t| seen.insert(t.path.clone())).collect();
    batch_noted(ui, "Reloading info", list, move |_, t| {
        let fresh = crate::decode::probe_every(&t.path)?;
        let mut lines = Vec::new();
        for old in entries.get(&t.path).into_iter().flatten() {
            let Some(new) = fresh.iter().find(|n| n.subtrack == old.subtrack) else { continue };
            let diff = super::changes::entry_changes(old, new);
            if diff.is_empty() {
                continue;
            }
            let prefix = if old.subtrack > 0 { format!("track {}: ", old.track_no) } else { String::new() };
            lines.extend(diff.into_iter().map(|d| format!("{prefix}{d}")));
        }
        Ok((!lines.is_empty()).then(|| lines.join("\n")))
    });
}

pub fn sanitize(ui: &Rc<Ui>) {
    let list = writable(ui);
    if list.is_empty() {
        return message(ui, "None of the selected files can be tagged.");
    }
    let win = window(&ui.win, "Tag sanitizer", 620, 0);
    let root = padded(8);
    root.append(&label("Fields to keep, separated by commas:"));
    let retain = gtk::Entry::builder().text(tags::SANITIZE_RETAIN).hexpand(true).build();
    root.append(&retain);
    root.append(&label("Embedded pictures:"));
    let pictures = gtk::DropDown::from_strings(&["Keep", "Remove all", "Save the front cover as the folder's picture (unless it has one), then remove"]);
    root.append(&pictures);
    let rg = gtk::CheckButton::with_label("Keep ReplayGain information");
    rg.set_active(true);
    let year = gtk::CheckButton::with_label("Reduce the date to a four-digit year");
    let disc = gtk::CheckButton::with_label("Drop disc numbers from single-disc albums");
    root.append(&rg);
    root.append(&year);
    root.append(&disc);
    let (bbox, [cancel, start]) = button_row(["Cancel", "Start"]);
    root.append(&bbox);
    win.set_child(Some(&root));
    closes(&cancel, &win);
    {
        let (ui, w) = (ui.clone(), win.clone());
        start.connect_clicked(move |_| {
            let s = tags::Sanitize {
                retain: retain.text().split(',').map(|f| f.trim().to_lowercase()).filter(|f| !f.is_empty()).collect(),
                keep_replaygain: rg.is_active(),
                year_only: year.is_active(),
                drop_single_disc: disc.is_active(),
                pictures: match pictures.selected() {
                    1 => tags::Pictures::Clear,
                    2 => tags::Pictures::MoveToFolder,
                    _ => tags::Pictures::Keep,
                },
            };
            w.close();
            batch_noted(&ui, "Sanitizing tags", list.clone(), move |_, t| {
                let saved = tags::sanitize(&t.path, &s)?;
                Ok(saved.map(|p| format!("saved {} as the folder's picture", p.file_name().unwrap_or_default().to_string_lossy())))
            });
        });
    }
    win.present();
}

/// Tagging > Copy name(s): "[artist - ]title" per selected track to the clipboard.
pub fn copy_names(ui: &Rc<Ui>) {
    let lines: Vec<String> = selected(ui)
        .iter()
        .map(|t| {
            let mut f = Fields::new();
            f.insert("artist".into(), t.artist.clone());
            f.insert("title".into(), t.display_title());
            titlefmt::format("[%artist% - ]%title%", &f)
        })
        .collect();
    if !lines.is_empty() {
        ui.win.clipboard().set_text(&lines.join("\n"));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fill() {
        let f = super::parse_fill("%tracknumber% - %artist% - %title%", "03 - Band - A - B").unwrap();
        assert_eq!(f["tracknumber"], "03");
        assert_eq!(f["artist"], "Band");
        assert_eq!(f["title"], "A - B");
        assert!(super::parse_fill("%tracknumber%. %title%", "no dot here").is_none());
    }
}
