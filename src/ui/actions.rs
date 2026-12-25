//! The rest of the right-click menu: File Operations > Delete, Send to playlist, Open
//! containing folder, ReplayGain, Tagging and Utilities.

use super::Ui;
use crate::rg::{self, Mode};
use crate::tags;
use crate::titlefmt::{self, Fields};
use crate::track::Track;
use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

fn label(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    l
}

fn window(ui: &Ui, title: &str, width: i32, height: i32) -> gtk::Window {
    gtk::Window::builder().title(title).transient_for(&ui.win).modal(true).default_width(width).default_height(height).build()
}

fn padded(spacing: i32) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, spacing);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&b, 14);
    }
    b
}

fn button_row(labels: &[&str]) -> (gtk::Box, Vec<gtk::Button>) {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    b.set_halign(gtk::Align::End);
    let buttons: Vec<gtk::Button> = labels.iter().map(|l| gtk::Button::with_label(l)).collect();
    if let Some(last) = buttons.last() {
        last.add_css_class("suggested-action");
    }
    for x in &buttons {
        b.append(x);
    }
    (b, buttons)
}

fn text_view() -> (gtk::ScrolledWindow, gtk::TextView) {
    let v = gtk::TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(gtk::WrapMode::WordChar).build();
    let s = gtk::ScrolledWindow::builder().child(&v).vexpand(true).hexpand(true).min_content_height(120).build();
    (s, v)
}

fn message(ui: &Ui, text: &str) {
    gtk::AlertDialog::builder().message(text).modal(true).build().show(Some(&ui.win));
}

/// Ask a yes/no question; `then` runs on yes.
fn confirm(ui: &Ui, text: &str, detail: &str, yes: &str, then: impl FnOnce() + 'static) {
    let d = gtk::AlertDialog::builder().message(text).detail(detail).buttons(["Cancel", yes]).cancel_button(0).default_button(1).modal(true).build();
    d.choose(Some(&ui.win), gio::Cancellable::NONE, move |r| {
        if r == Ok(1) {
            then();
        }
    });
}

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
                    let win = window(&ui, &what, 320, 0);
                    let root = padded(10);
                    let (bbox, b) = button_row(&["Cancel"]);
                    b[0].remove_css_class("suggested-action");
                    root.append(&label(&format!("{what}…")));
                    root.append(&bbox);
                    win.set_child(Some(&root));
                    let w = win.clone();
                    b[0].connect_clicked(move |_| w.close());
                    let c = cancel.clone();
                    win.connect_close_request(move |_| {
                        c.store(true, Ordering::Relaxed);
                        glib::Propagation::Proceed
                    });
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

fn selected(ui: &Ui) -> Vec<Track> {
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

/// Run `work` on each file in the background with a progress window, then read the files
/// back so the playlist shows what changed. The window stays open with a summary: for each
/// file what changed (tags, pictures, size...), then the files left as they were.
pub(super) fn batch(ui: &Rc<Ui>, title: &str, tracks: Vec<Track>, work: impl Fn(usize, &Track) -> anyhow::Result<()> + Send + 'static) {
    batch_noted(ui, title, tracks, move |i, t| work(i, t).map(|_| None));
}

/// `batch`, where the work may also say what it did to a file (lines put ahead of the changes
/// seen in the file).
fn batch_noted(ui: &Rc<Ui>, title: &str, tracks: Vec<Track>, work: impl Fn(usize, &Track) -> anyhow::Result<Option<String>> + Send + 'static) {
    use super::changes::{self, Snapshot};
    if tracks.is_empty() {
        return message(ui, "None of the selected files can be changed this way (disc images, cue sheets and some formats can't).");
    }
    let n = tracks.len();
    let win = window(ui, title, 760, 160);
    let root = padded(8);
    let status = label(&format!("{title}: 0 of {n}"));
    let bar = gtk::ProgressBar::new();
    let (scroll, log) = text_view();
    log.set_wrap_mode(gtk::WrapMode::None);
    scroll.set_visible(false);
    let (bbox, b) = button_row(&["Cancel"]);
    root.append(&status);
    root.append(&bar);
    root.append(&scroll);
    root.append(&bbox);
    win.set_child(Some(&root));
    win.present();
    let cancel = Arc::new(AtomicBool::new(false));
    let finished = Rc::new(Cell::new(false));
    {
        let (cancel, finished, w) = (cancel.clone(), finished.clone(), win.clone());
        b[0].connect_clicked(move |_| {
            if finished.get() {
                w.close();
            } else {
                cancel.store(true, Ordering::Relaxed);
            }
        });
    }
    {
        let cancel = cancel.clone();
        win.connect_close_request(move |_| {
            cancel.store(true, Ordering::Relaxed);
            glib::Propagation::Proceed
        });
    }
    let (tx, rx) = channel();
    let list = tracks.clone();
    let c = cancel.clone();
    std::thread::spawn(move || {
        for (i, t) in list.iter().enumerate() {
            if c.load(Ordering::Relaxed) {
                break;
            }
            let before = Snapshot::take(t);
            let r = work(i, t).map(|note| {
                let after = Snapshot::take(t);
                let mut lines: Vec<String> = note.iter().flat_map(|n| n.lines().map(str::to_string)).collect();
                lines.extend(changes::describe(&before, &after));
                let art = before.folder_picture_changed(&after).then(|| crate::art::folder_of(&t.path));
                (lines, art, crate::decode::probe_every(&t.path).unwrap_or_default())
            });
            let _ = tx.send((i, r.map_err(|e| format!("{e:#}"))));
        }
    });
    let (ui, title) = (ui.clone(), title.to_string());
    let (mut errors, mut changed, mut done) = (0, 0, 0);
    let mut unchanged: Vec<String> = Vec::new();
    let mut last_folder = String::new();
    let (mut fresh_files, mut shown_at) = (HashMap::new(), std::time::Instant::now());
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
        let got = rx.try_recv();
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
                        fresh_files.insert(tracks[i].path.clone(), fresh);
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
                b[0].set_label("Close");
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
    let win = window(ui, "Send to playlist", 420, 0);
    let root = padded(10);
    let mut names: Vec<String> = lists.iter().map(|(_, n)| n.clone()).collect();
    names.push("New playlist…".into());
    let pick = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let name = gtk::Entry::builder().placeholder_text("Name of the new playlist").visible(lists.is_empty()).build();
    if lists.is_empty() {
        pick.set_selected(0);
    }
    {
        let (name, n) = (name.clone(), lists.len() as u32);
        pick.connect_selected_notify(move |d| name.set_visible(d.selected() == n));
    }
    let (bbox, b) = button_row(&["Cancel", "Send"]);
    root.append(&label(&format!("Copy {} track{} to:", tracks.len(), if tracks.len() == 1 { "" } else { "s" })));
    root.append(&pick);
    root.append(&name);
    root.append(&bbox);
    win.set_child(Some(&root));
    {
        let w = win.clone();
        b[0].connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        b[1].connect_clicked(move |_| {
            let i = pick.selected() as usize;
            let id = if i < lists.len() {
                lists[i].0
            } else {
                let n = name.text().trim().to_string();
                let n = if n.is_empty() { format!("Playlist {}", lists.len() + 1) } else { n };
                match ui.db.borrow().create_playlist(&n) {
                    Ok(id) => {
                        ui.add_tab(id, &n, Vec::new());
                        id
                    }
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

/// Open a folder in the file manager.
pub fn show_folder(dir: &Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
    #[cfg(not(windows))]
    let _ = gio::AppInfo::launch_default_for_uri(&gio::File::for_path(dir).uri(), gio::AppLaunchContext::NONE);
}

/// Show the file in Explorer, selected.
#[cfg(windows)]
pub fn open_folder(ui: &Rc<Ui>) {
    use std::os::windows::process::CommandExt;
    let Some(t) = selected(ui).into_iter().next() else { return };
    // Explorer reads its own command line: the quotes go round the path only, and it knows
    // only backslashes. No file name can hold a quote.
    let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", t.path.replace('/', "\\"))).spawn();
}

/// Show the file in the file manager, selected (freedesktop FileManager1), or open its folder.
#[cfg(not(windows))]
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
            // A hybrid WavPack is two files.
            let along = crate::wavpack::existing_correction(&t.path);
            files.push(t.path);
            files.extend(along);
        }
    }
    if files.is_empty() {
        return message(ui, "Tracks of cue sheets and disc images are not deleted from here: their file holds the other tracks too.");
    }
    let win = window(ui, "Confirm file removal", 620, 380);
    let root = padded(10);
    root.append(&label(&format!("Delete {} file{} from disk?", files.len(), if files.len() == 1 { "" } else { "s" })));
    let (scroll, view) = text_view();
    view.buffer().set_text(&files.join("\n"));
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
    let (bbox, b) = button_row(&["Cancel", "Delete"]);
    b[1].remove_css_class("suggested-action");
    b[1].add_css_class("destructive-action");
    root.append(&bbox);
    win.set_child(Some(&root));
    {
        let w = win.clone();
        b[0].connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        b[1].connect_clicked(move |_| {
            let mut gone = HashSet::new();
            let mut errors = Vec::new();
            for f in &files {
                let r = if now.is_active() {
                    std::fs::remove_file(f).map_err(|e| e.to_string())
                } else {
                    gio::File::for_path(f).trash(gio::Cancellable::NONE).map_err(|e| e.to_string())
                };
                match r {
                    Ok(()) => {
                        let _ = ui.db.borrow().delete_path(f);
                        if prune.is_active() {
                            crate::fileops::remove_empty_folders(Path::new(f));
                        }
                        gone.insert(f.clone());
                    }
                    Err(e) => errors.push(format!("{f}: {e}")),
                }
            }
            ui.remove_paths(&gone);
            w.close();
            if !errors.is_empty() {
                message(&ui, &format!("Some files could not be deleted:\n\n{}", errors.join("\n")));
            }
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
    let win = window(ui, "ReplayGain scan", 560, 140);
    win.set_modal(false);
    let root = padded(8);
    let status = label(&format!("Scanning {n} track{}…", if n == 1 { "" } else { "s" }));
    let bar = gtk::ProgressBar::new();
    let (bbox, b) = button_row(&["Cancel"]);
    root.append(&status);
    root.append(&bar);
    root.append(&bbox);
    win.set_child(Some(&root));
    win.present();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let (c, w) = (cancel.clone(), win.clone());
        b[0].connect_clicked(move |_| {
            c.store(true, Ordering::Relaxed);
            w.close();
        });
    }
    {
        let cancel = cancel.clone();
        win.connect_close_request(move |_| {
            cancel.store(true, Ordering::Relaxed);
            glib::Propagation::Proceed
        });
    }
    let rx = rg::spawn(tracks.clone(), cancel.clone());
    let mut at = vec![0.0; n];
    let mut finished = false;
    let mut results: Vec<Option<Result<rg::Measure, String>>> = vec![None; n];
    let started = std::time::Instant::now();
    let audio: f64 = tracks.iter().map(|t| t.duration).sum();
    let ui = ui.clone();
    glib::timeout_add_local(Duration::from_millis(100), move || {
        while let Ok(p) = rx.try_recv() {
            match p {
                rg::Progress::At(i, f) => at[i] = f,
                rg::Progress::Done(i, r) => {
                    at[i] = 1.0;
                    results[i] = Some(r);
                }
                rg::Progress::Finished => finished = true,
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
        status.set_text(&format!("Scanning {n} track{}… {speed:.0}x realtime", if n == 1 { "" } else { "s" }));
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

    let win = window(ui, "ReplayGain scan results", 900, 480);
    let root = padded(8);
    let grid = gtk::Grid::builder().row_spacing(4).column_spacing(18).build();
    for (c, h) in ["Name", "Track gain", "Track peak", "Album gain", "Album peak"].iter().enumerate() {
        let l = label(h);
        l.add_css_class("heading");
        grid.attach(&l, c as i32, 0, 1, 1);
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
        let l = label(&format!("{not_writable} track{} can't be tagged (cue sheets over files with tags of their own): shown only.",
            if not_writable == 1 { "" } else { "s" }));
        l.add_css_class("dim-label");
        root.append(&l);
    }
    let (bbox, b) = button_row(&["Cancel", "Update file tags"]);
    b[1].set_sensitive(!writes.is_empty());
    root.append(&bbox);
    win.set_child(Some(&root));
    {
        let w = win.clone();
        b[0].connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        b[1].connect_clicked(move |_| {
            w.close();
            let (list, changes): (Vec<Track>, Vec<Fields>) = writes.iter().cloned().unzip();
            batch(&ui, "Writing ReplayGain tags", list, move |i, t| {
                let cur = tags::read_t(t)?;
                tags::write_t(t, &cur, &changes[i])
            });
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
        let cur = tags::read_t(t)?;
        let mut f = Fields::new();
        f.insert("tracknumber".into(), format!("{:02}", i + 1));
        f.insert("totaltracks".into(), n.to_string());
        tags::write_t(t, &cur, &f)
    });
}

/// A dialog with a preview of the values a pattern produces, then writes them.
fn pattern_dialog(
    ui: &Rc<Ui>,
    title: &'static str,
    first: (&'static str, &'static str),
    second: (&'static str, &'static str),
    compute: Rc<dyn Fn(&str, &str, &Track, &Fields) -> Option<Fields>>,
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
    compute: Rc<dyn Fn(&str, &str, &Track, &Fields) -> Option<Fields>>,
    list: Vec<Track>,
    fields: Rc<Vec<Fields>>,
) {
    let win = window(ui, title, 760, 480);
    let root = padded(8);
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(12).build();
    let a = gtk::Entry::builder().text(first.1).hexpand(true).build();
    let b2 = gtk::Entry::builder().text(second.1).hexpand(true).build();
    grid.attach(&label(first.0), 0, 0, 1, 1);
    grid.attach(&a, 1, 0, 1, 1);
    grid.attach(&label(second.0), 0, 1, 1, 1);
    grid.attach(&b2, 1, 1, 1, 1);
    root.append(&grid);
    root.append(&label("Preview"));
    let (scroll, view) = text_view();
    root.append(&scroll);
    let (bbox, b) = button_row(&["Cancel", "Write tags"]);
    root.append(&bbox);
    win.set_child(Some(&root));
    let refresh = {
        let (a, b2, view, list, fields, compute, ok) = (a.clone(), b2.clone(), view.clone(), list.clone(), fields.clone(), compute.clone(), b[1].clone());
        Rc::new(move || {
            let mut text = String::new();
            let mut any = false;
            for (i, (t, f)) in list.iter().zip(fields.iter()).enumerate() {
                if i >= 200 {
                    // Beyond what is shown, only whether there is anything to write.
                    any |= compute(&a.text(), &b2.text(), t, f).is_some();
                    if any {
                        break;
                    }
                    continue;
                }
                let name = Path::new(&t.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                match compute(&a.text(), &b2.text(), t, f) {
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
    for e in [&a, &b2] {
        let r = refresh.clone();
        e.connect_changed(move |_| r());
    }
    refresh();
    {
        let w = win.clone();
        b[0].connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        b[1].connect_clicked(move |_| {
            let mut todo = Vec::new();
            let mut changes = Vec::new();
            for (t, f) in list.iter().zip(fields.iter()) {
                if let Some(out) = compute(&a.text(), &b2.text(), t, f) {
                    todo.push(t.clone());
                    changes.push(out);
                }
            }
            w.close();
            batch(&ui, title, todo, move |i, t| {
                let cur = tags::read_t(t)?;
                tags::write_t(t, &cur, &changes[i])
            });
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
        Rc::new(|field, pattern, _, f| {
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
        Rc::new(|source, pattern, _, f| parse_fill(pattern, &titlefmt::format(source, f))),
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

/// Utilities > Optimize MP4 layout: the MP4 tidy-up, on the selected files of that format.
pub fn format_tidy(ui: &Rc<Ui>, ext: &'static [&'static str], title: &'static str) {
    let list: Vec<Track> = writable(ui).into_iter().filter(|t| ext.contains(&tags::ext(&t.path).as_str())).collect();
    if list.is_empty() {
        return message(ui, &format!("{title}: none of the selected files is {}.", ext.join(" or ").to_uppercase()));
    }
    batch(ui, title, list, |_, t| tags::optimize(&t.path, true));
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
        ui,
        &format!("Remove the embedded pictures from {} file{}?", list.len(), if list.len() == 1 { "" } else { "s" }),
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
        ui,
        &format!("Remove all tags from {} file{}?", list.len(), if list.len() == 1 { "" } else { "s" }),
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
    let win = window(ui, "Tag sanitizer", 620, 0);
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
    let (bbox, b) = button_row(&["Cancel", "Start"]);
    root.append(&bbox);
    win.set_child(Some(&root));
    {
        let w = win.clone();
        b[0].connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        b[1].connect_clicked(move |_| {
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
            batch(&ui, "Sanitizing tags", list.clone(), move |_, t| tags::sanitize(&t.path, &s));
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
