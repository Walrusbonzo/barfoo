//! Tagging > Look up on MusicBrainz: find the selected album's release, preview how its tracks
//! line up with the files, then write the tags (and save the front cover when the folder has no
//! picture).

use super::actions::{batch, taggable};
use super::Ui;
use crate::musicbrainz::{self as mb, Candidate, FileInfo, Mapping, Release};
use crate::tags;
use crate::track::{fmt_time, Track};
use gtk::prelude::*;
use gtk::glib;
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{channel, TryRecvError};
use std::time::Duration;

/// How many of the best-fitting search results are read in full to compare track lengths.
const CHECK: usize = 6;

/// Run `work` on a thread and `done` with its result back on the main loop.
fn background<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(T) + 'static) {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    let mut done = Some(done);
    glib::timeout_add_local(Duration::from_millis(50), move || match rx.try_recv() {
        Ok(v) => {
            if let Some(d) = done.take() {
                d(v);
            }
            glib::ControlFlow::Break
        }
        Err(TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(TryRecvError::Disconnected) => glib::ControlFlow::Break,
    });
}

/// The most common non-empty value.
fn most_common<'a>(values: impl Iterator<Item = &'a str>) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for v in values.filter(|v| !v.trim().is_empty()) {
        *counts.entry(v).or_default() += 1;
    }
    counts.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0))).map(|(v, _)| v.to_string()).unwrap_or_default()
}

fn file_name(t: &Track) -> String {
    if t.subtrack > 0 {
        return format!("{} {}", t.track_no, t.display_title());
    }
    Path::new(&t.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Cut or pad to `w` characters.
fn cell(text: &str, w: usize) -> String {
    let n = text.chars().count();
    if n > w {
        text.chars().take(w - 1).chain(std::iter::once('…')).collect()
    } else {
        format!("{text}{}", " ".repeat(w - n))
    }
}

struct Lookup {
    ui: Rc<Ui>,
    win: gtk::Window,
    tracks: Vec<Track>,
    files: Vec<FileInfo>,
    candidates: RefCell<Vec<Candidate>>,
    labels: RefCell<Vec<gtk::Label>>,
    releases: RefCell<HashMap<String, (Release, Mapping)>>,
    /// The release in the preview.
    shown: RefCell<Option<String>>,
    /// Bumped by each search, so the results of an older one are dropped.
    generation: Cell<u32>,
    /// The user clicked a release: don't move the selection for them.
    picked: Cell<bool>,
    /// Selecting a row from code, not a click.
    selecting: Cell<bool>,
    list: gtk::ListBox,
    status: gtk::Label,
    preview: gtk::TextView,
    cover: gtk::CheckButton,
    cover_text: String,
    write: gtk::Button,
    /// Folders of the selection with no picture of their own.
    bare_dirs: Vec<String>,
}

pub fn open(ui: &Rc<Ui>) {
    let mut tracks = taggable(ui);
    if tracks.is_empty() {
        return gtk::AlertDialog::builder().message("None of the selected files can be tagged.").modal(true).build().show(Some(&ui.win));
    }
    // In disc and track order where every track is numbered, else as the playlist has them.
    if tracks.iter().all(|t| !t.track_no.trim().is_empty()) {
        let key = |t: &Track| {
            let n = |s: &str| s.trim().split('/').next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(0);
            (n(&t.disc), n(&t.track_no))
        };
        tracks.sort_by_key(key);
    }
    let files: Vec<FileInfo> = tracks.iter().map(|t| FileInfo::new(&t.disc, &t.track_no, &t.title, t.duration)).collect();
    let artist = most_common(tracks.iter().map(|t| if t.album_artist.is_empty() { t.artist.as_str() } else { t.album_artist.as_str() }));
    let album = most_common(tracks.iter().map(|t| t.album.as_str()));
    let dirs: BTreeSet<String> = tracks.iter().map(|t| crate::art::folder_of(&t.path)).collect();
    let bare_dirs: Vec<String> = dirs.into_iter().filter(|d| crate::art::default_image(&crate::art::images(d)).is_none()).collect();

    let win = gtk::Window::builder()
        .title(format!("Look up on MusicBrainz ({} track{})", tracks.len(), if tracks.len() == 1 { "" } else { "s" }))
        .transient_for(&ui.win)
        .modal(true)
        .default_width(980)
        .default_height(680)
        .build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&root, 14);
    }
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(12).build();
    let label = |text: &str| {
        let l = gtk::Label::new(Some(text));
        l.set_xalign(0.0);
        l
    };
    let saved_contact = ui.db.borrow().setting(mb::CONTACT_SETTING).unwrap_or_default();
    let contact_e = gtk::Entry::builder()
        .text(&saved_contact)
        .placeholder_text("Your email address: MusicBrainz answers no one without a contact")
        .hexpand(true)
        .build();
    let artist_e = gtk::Entry::builder().text(&artist).hexpand(true).build();
    let album_e = gtk::Entry::builder().text(&album).hexpand(true).build();
    let id_e = gtk::Entry::builder().placeholder_text("https://musicbrainz.org/release/…").hexpand(true).build();
    let search_b = gtk::Button::with_label("Search");
    let id_b = gtk::Button::with_label("Look up");
    grid.attach(&label("Contact"), 0, 0, 1, 1);
    grid.attach(&contact_e, 1, 0, 1, 1);
    grid.attach(&label("Artist"), 0, 1, 1, 1);
    grid.attach(&artist_e, 1, 1, 1, 1);
    grid.attach(&label("Album"), 0, 2, 1, 1);
    grid.attach(&album_e, 1, 2, 1, 1);
    grid.attach(&search_b, 2, 2, 1, 1);
    grid.attach(&label("Release link or ID"), 0, 3, 1, 1);
    grid.attach(&id_e, 1, 3, 1, 1);
    grid.attach(&id_b, 2, 3, 1, 1);
    root.append(&grid);

    let status = label("");
    root.append(&status);
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Single).build();
    let list_scroll = gtk::ScrolledWindow::builder().child(&list).min_content_height(170).vexpand(true).build();
    list_scroll.add_css_class("frame");
    root.append(&list_scroll);
    let preview = gtk::TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(gtk::WrapMode::None).build();
    let prev_scroll = gtk::ScrolledWindow::builder().child(&preview).min_content_height(240).vexpand(true).build();
    prev_scroll.add_css_class("frame");
    root.append(&prev_scroll);

    let cover_text = match bare_dirs.len() {
        0 => "Save the front cover (every folder already has a picture)".to_string(),
        1 => "Save the front cover as folder.jpg (the folder has no picture)".to_string(),
        n => format!("Save the front cover as folder.jpg in the {n} folders with no picture"),
    };
    let cover = gtk::CheckButton::with_label(&cover_text);
    cover.set_active(!bare_dirs.is_empty());
    cover.set_sensitive(false);
    root.append(&cover);
    let bbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bbox.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let write = gtk::Button::with_label("Write tags");
    write.add_css_class("suggested-action");
    write.set_sensitive(false);
    bbox.append(&cancel);
    bbox.append(&write);
    root.append(&bbox);
    win.set_child(Some(&root));

    let lk = Rc::new(Lookup {
        ui: ui.clone(),
        win: win.clone(),
        tracks,
        files,
        candidates: RefCell::default(),
        labels: RefCell::default(),
        releases: RefCell::default(),
        shown: RefCell::default(),
        generation: Cell::new(0),
        picked: Cell::new(false),
        selecting: Cell::new(false),
        list,
        status,
        preview,
        cover,
        cover_text,
        write,
        bare_dirs,
    });
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    // The contact as typed, remembered for next time; false (with a hint) while it is empty.
    let contact_ok = {
        let (lk, e) = (lk.clone(), contact_e.clone());
        Rc::new(move || {
            let c = e.text().trim().to_string();
            mb::set_contact(&c);
            if c.is_empty() {
                lk.status.set_text("Fill in Contact first: MusicBrainz only answers programs that give one.");
                e.grab_focus();
                return false;
            }
            let db = lk.ui.db.borrow();
            if db.setting(mb::CONTACT_SETTING).as_deref() != Some(c.as_str()) {
                db.set_setting(mb::CONTACT_SETTING, &c);
            }
            true
        })
    };
    let do_search = {
        let (lk, a, b, ok) = (lk.clone(), artist_e.clone(), album_e.clone(), contact_ok.clone());
        Rc::new(move || {
            if ok() {
                lk.search(a.text().to_string(), b.text().to_string())
            }
        })
    };
    for e in [&contact_e, &artist_e, &album_e] {
        let s = do_search.clone();
        e.connect_activate(move |_| s());
    }
    {
        let s = do_search.clone();
        search_b.connect_clicked(move |_| s());
    }
    let do_id = {
        let (lk, e, ok) = (lk.clone(), id_e.clone(), contact_ok.clone());
        Rc::new(move || match mb::parse_id(&e.text()) {
            Some(id) => {
                if ok() {
                    lk.lookup_id(id)
                }
            }
            None => lk.status.set_text("That isn't a MusicBrainz release link or ID."),
        })
    };
    {
        let d = do_id.clone();
        id_e.connect_activate(move |_| d());
    }
    id_b.connect_clicked(move |_| do_id());
    {
        let lk2 = lk.clone();
        lk.list.connect_row_selected(move |_, row| {
            let Some(row) = row else { return };
            if !lk2.selecting.get() {
                lk2.picked.set(true);
            }
            lk2.select(row.index() as usize);
        });
    }
    {
        let lk2 = lk.clone();
        lk.write.connect_clicked(move |_| lk2.write_tags());
    }
    win.present();
    if saved_contact.is_empty() {
        lk.status.set_text("Fill in Contact (your email address): MusicBrainz needs one. It is remembered for next time.");
        contact_e.grab_focus();
    } else if !album.is_empty() {
        do_search();
    } else {
        lk.status.set_text("Type the album's title (and artist) and press Search.");
        album_e.grab_focus();
    }
}

impl Lookup {
    fn alive(&self, gen: u32) -> bool {
        self.generation.get() == gen && self.win.is_visible()
    }

    fn row_text(&self, c: &Candidate) -> String {
        let n = self.files.len();
        let tracks: usize = c.media.iter().sum();
        let fit = match self.releases.borrow().get(&c.id) {
            Some((_, m)) => format!("{:>3.0}%", m.score * 100.0),
            None if mb::rank(c, n).0 < 2 => "   ·".into(),
            None => "   –".into(),
        };
        let mut parts = vec![c.date.clone(), c.country.clone(), c.format.clone(), format!("{tracks} tracks")];
        let label = [c.label.as_str(), c.catno.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
        parts.push(label);
        parts.retain(|p| !p.is_empty());
        format!("{fit}   {} — {}   ·   {}", c.title, c.artist, parts.join("  ·  "))
    }

    fn refresh_row(&self, i: usize) {
        let text = self.row_text(&self.candidates.borrow()[i]);
        if let Some(l) = self.labels.borrow().get(i) {
            l.set_text(&text);
        }
    }

    fn fill(&self, list: Vec<Candidate>) {
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        *self.candidates.borrow_mut() = list;
        let labels: Vec<gtk::Label> = self
            .candidates
            .borrow()
            .iter()
            .map(|c| {
                let l = gtk::Label::new(Some(&self.row_text(c)));
                l.set_xalign(0.0);
                l.set_margin_top(3);
                l.set_margin_bottom(3);
                l.set_margin_start(6);
                l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                self.list.append(&l);
                l
            })
            .collect();
        *self.labels.borrow_mut() = labels;
    }

    fn reset(&self) -> u32 {
        let gen = self.generation.get() + 1;
        self.generation.set(gen);
        self.picked.set(false);
        *self.shown.borrow_mut() = None;
        self.preview.buffer().set_text("");
        self.write.set_sensitive(false);
        self.cover.set_sensitive(false);
        gen
    }

    fn search(self: &Rc<Self>, artist: String, album: String) {
        let gen = self.reset();
        self.fill(Vec::new());
        self.status.set_text("Searching MusicBrainz…");
        let lk = self.clone();
        let n = self.files.len();
        background(
            move || mb::search(&artist, &album, n),
            move |r| {
                if !lk.alive(gen) {
                    return;
                }
                match r {
                    Err(e) => lk.status.set_text(&format!("{e:#}")),
                    Ok(list) if list.is_empty() => lk.status.set_text("MusicBrainz found nothing. Try fewer words, or paste the release's link."),
                    Ok(mut list) => {
                        let n = lk.files.len();
                        // Releases with as many tracks first, then editions with more.
                        list.sort_by_key(|c| (mb::rank(c, n), std::cmp::Reverse(c.score)));
                        let check: Vec<String> = list.iter().filter(|c| mb::rank(c, n).0 < 2).take(CHECK).map(|c| c.id.clone()).collect();
                        let found = list.len();
                        lk.fill(list);
                        if check.is_empty() {
                            lk.status.set_text(&format!(
                                "{found} releases found, all with fewer than {n} tracks. Pick one to see how the tracks line up."
                            ));
                        } else {
                            lk.check(gen, check, 0);
                        }
                    }
                }
            },
        );
    }

    /// Read the releases in `ids` one after another, scoring each, then pick the best.
    fn check(self: &Rc<Self>, gen: u32, ids: Vec<String>, i: usize) {
        if i == ids.len() {
            self.status.set_text("Percentages: how well the track lengths match. · Not read yet (pick it to see). – Fewer tracks than selected.");
            if !self.picked.get() {
                let best = self
                    .candidates
                    .borrow()
                    .iter()
                    .enumerate()
                    .filter_map(|(j, c)| self.releases.borrow().get(&c.id).map(|(_, m)| (j, m.score)))
                    .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)));
                if let Some((j, _)) = best {
                    self.select_row(j);
                }
            }
            return;
        }
        self.status.set_text(&format!("Comparing track lengths: release {} of {}…", i + 1, ids.len()));
        let lk = self.clone();
        let id = ids[i].clone();
        self.fetch(gen, id, move |_| lk.check(gen, ids, i + 1));
    }

    /// Read a release (once), score it, update its row, then `then` with whether it worked.
    fn fetch(self: &Rc<Self>, gen: u32, id: String, then: impl FnOnce(bool) + 'static) {
        if self.releases.borrow().contains_key(&id) {
            return then(true);
        }
        let lk = self.clone();
        background(
            move || mb::release(&id),
            move |r| {
                if !lk.alive(gen) {
                    return;
                }
                match r {
                    Ok(rel) => {
                        let m = mb::map(&lk.files, &rel);
                        let id = rel.id.clone();
                        lk.releases.borrow_mut().insert(id.clone(), (rel, m));
                        let idx = lk.candidates.borrow().iter().position(|c| c.id == id);
                        if let Some(i) = idx {
                            lk.refresh_row(i);
                        }
                        then(true);
                    }
                    Err(e) => {
                        lk.status.set_text(&format!("{e:#}"));
                        then(false);
                    }
                }
            },
        );
    }

    fn lookup_id(self: &Rc<Self>, id: String) {
        let gen = self.reset();
        self.fill(Vec::new());
        self.status.set_text("Reading the release…");
        let lk = self.clone();
        self.fetch(gen, id.clone(), move |ok| {
            if !ok {
                return;
            }
            let c = {
                let rel = lk.releases.borrow();
                let r = &rel[&id].0;
                Candidate {
                    id: r.id.clone(),
                    title: r.title.clone(),
                    artist: r.artist.clone(),
                    date: r.date.clone(),
                    country: r.country.clone(),
                    format: r.format(),
                    media: r.media.iter().map(|m| m.tracks.len()).collect(),
                    label: r.label.clone(),
                    catno: r.catno.clone(),
                    score: 100,
                }
            };
            lk.fill(vec![c]);
            lk.status.set_text("");
            lk.select_row(0);
        });
    }

    fn select_row(&self, i: usize) {
        if let Some(row) = self.list.row_at_index(i as i32) {
            self.selecting.set(true);
            self.list.select_row(Some(&row));
            self.selecting.set(false);
        }
    }

    /// A release was selected: show it, reading it first if need be.
    fn select(self: &Rc<Self>, i: usize) {
        let Some(id) = self.candidates.borrow().get(i).map(|c| c.id.clone()) else { return };
        *self.shown.borrow_mut() = Some(id.clone());
        if self.releases.borrow().contains_key(&id) {
            return self.show(&id);
        }
        self.write.set_sensitive(false);
        self.preview.buffer().set_text("Reading the release…");
        let lk = self.clone();
        let gen = self.generation.get();
        self.fetch(gen, id.clone(), move |ok| {
            if ok && lk.shown.borrow().as_deref() == Some(id.as_str()) {
                lk.show(&id);
            }
        });
    }

    fn show(&self, id: &str) {
        let rel = self.releases.borrow();
        let Some((r, m)) = rel.get(id) else { return };
        let mut text = String::new();
        let mut line = |k: &str, v: &str| {
            if !v.is_empty() {
                text.push_str(&format!("{:<14}{v}\n", k));
            }
        };
        line("Album", &r.title);
        line("Album artist", &r.artist);
        let date = match (r.date.get(..4).unwrap_or(&r.date), r.original_date.as_str()) {
            (d, o) if !o.is_empty() && !o.starts_with(d) => format!("{d} (first released {o})"),
            (d, _) => d.to_string(),
        };
        line("Date", &date);
        line("Label", &[r.label.as_str(), r.catno.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("  "));
        line("Media", &format!("{}{}", r.format(), if r.country.is_empty() { String::new() } else { format!(", {}", r.country) }));
        text.push('\n');
        let mut unmatched = 0;
        for (t, p) in self.tracks.iter().zip(&m.pairs) {
            let left = format!("{} {}", cell(&file_name(t), 42), fmt_time(t.duration));
            match p {
                Some((mi, ti)) => {
                    let tr = &r.media[*mi].tracks[*ti];
                    let num = if r.media.len() > 1 { format!("{}.{:02}", r.media[*mi].position, tr.position) } else { format!("{:02}", tr.position) };
                    let len = tr.length.map(fmt_time).unwrap_or_else(|| "?".into());
                    let warn = match tr.length {
                        Some(l) if (l - t.duration).abs() > 5.0 => "  ← length differs",
                        _ => "",
                    };
                    let artist = if tr.artist != r.artist { format!("  [{}]", tr.artist) } else { String::new() };
                    text.push_str(&format!("{left}  →  {num}  {} {len}{artist}{warn}\n", cell(&tr.title, 44)));
                }
                None => {
                    unmatched += 1;
                    text.push_str(&format!("{left}  →  (no match: left as it is)\n"));
                }
            }
        }
        let matched = self.tracks.len() - unmatched;
        if self.tracks.len() != r.track_count() {
            text.push_str(&format!("\nThe release has {} tracks; {} selected.\n", r.track_count(), self.tracks.len()));
        }
        self.preview.buffer().set_text(&text);
        self.write.set_sensitive(matched > 0);
        self.write.set_label(&format!("Write tags to {matched} track{}", if matched == 1 { "" } else { "s" }));
        self.cover.set_sensitive(r.has_front && !self.bare_dirs.is_empty());
        let none = "Save the front cover (the Cover Art Archive has none for this release)";
        self.cover.set_label(Some(if r.has_front { &self.cover_text } else { none }));
    }

    fn write_tags(self: &Rc<Self>) {
        let Some(id) = self.shown.borrow().clone() else { return };
        let Some((r, m)) = self.releases.borrow().get(&id).cloned() else { return };
        let mut todo = Vec::new();
        let mut new_tags = Vec::new();
        for (t, p) in self.tracks.iter().zip(&m.pairs) {
            if let Some((mi, ti)) = p {
                todo.push(t.clone());
                new_tags.push(mb::tags(&r, *mi, *ti));
            }
        }
        let want_cover = self.cover.is_sensitive() && self.cover.is_active();
        self.win.close();
        if want_cover {
            let (ui, dirs, rid) = (self.ui.clone(), self.bare_dirs.clone(), r.id.clone());
            background(
                move || -> anyhow::Result<Vec<String>> {
                    let Some((data, ext)) = mb::front_cover(&rid)? else { return Ok(Vec::new()) };
                    let mut saved = Vec::new();
                    for d in dirs {
                        // Another picture may have appeared meanwhile; never replace one.
                        if crate::art::default_image(&crate::art::images(&d)).is_none() {
                            std::fs::write(Path::new(&d).join(format!("folder.{ext}")), &data)?;
                            saved.push(d);
                        }
                    }
                    Ok(saved)
                },
                move |r| match r {
                    Ok(dirs) => dirs.iter().for_each(|d| ui.art_refresh(d)),
                    Err(e) => gtk::AlertDialog::builder()
                        .message("The front cover could not be saved")
                        .detail(format!("{e:#}"))
                        .modal(true)
                        .build()
                        .show(Some(&ui.win)),
                },
            );
        }
        batch(&self.ui, "Writing MusicBrainz tags", todo, move |i, t| {
            let cur = tags::read_t(t)?;
            let changes = new_tags[i].iter().filter(|(k, v)| cur.get(*k) != Some(*v)).map(|(k, v)| (k.clone(), v.clone())).collect();
            tags::write_t(t, &cur, &changes)
        });
    }
}
